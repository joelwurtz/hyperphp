//! The configuration file: YAML, JSON or TOML, with `${VARIABLE}` replaced by the environment.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Deserialize;

use super::{
    Mode,
    log::LogOutput,
    units::{self, ByteSize, OneOrMany},
};
use crate::listener::ListenAddr;

/// The names the server looks for, in `./`, `~/.config/hyperphp/` then `/etc/hyperphp/`.
const FILE_NAMES: &[&str] = &["hyperphp.yaml", "hyperphp.yml", "hyperphp.json", "hyperphp.toml"];

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct FileConfig {
    pub root: Option<PathBuf>,
    #[serde(deserialize_with = "listen")]
    pub listen: Option<Vec<ListenAddr>>,
    pub php: Php,
    pub workers: Workers,
    pub queue: Queue,
    pub http: Http,
    pub metrics: Option<Metrics>,
    pub access_log: Option<crate::access_log::AccessLogConfig>,
    pub telemetry: Telemetry,
    pub log: Vec<LogOutput>,
    pub watch: Option<Watch>,
    pub tls: Option<crate::tls::TlsConfig>,
    #[serde(deserialize_with = "units::duration")]
    pub shutdown_timeout: Option<Duration>,
    pub debug: Option<bool>,
}

/// `compress: true`, or with the levels: `compress: {brotli: 4, gzip: 6}`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Compress {
    Enabled(bool),
    Levels(crate::compress::Levels),
}

/// `watch: [src, config]`, or with what to ignore.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Watch {
    Paths(OneOrMany<PathBuf>),
    Config(crate::watch::WatchConfig),
}

impl Watch {
    pub fn into_config(self) -> crate::watch::WatchConfig {
        match self {
            Self::Paths(paths) => crate::watch::WatchConfig {
                paths: paths.into_vec(),
                ignore: None,
            },
            Self::Config(config) => config,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Php {
    pub mode: Option<Mode>,
    /// A php.ini, or `false` for none.
    pub ini: Option<PhpIni>,
    /// INI entries, as `-d`.
    pub define: BTreeMap<String, Scalar>,
    pub worker: Option<PathBuf>,
    pub index: Option<String>,
    pub fallback: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum PhpIni {
    None(bool),
    Path(PathBuf),
}

/// An INI value: `256M`, `1`, `true`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Scalar {
    Bool(bool),
    Integer(i64),
    Float(f64),
    String(String),
}

impl Scalar {
    pub fn to_ini(&self) -> String {
        match self {
            Self::Bool(true) => "1".into(),
            Self::Bool(false) => "0".into(),
            Self::Integer(value) => value.to_string(),
            Self::Float(value) => value.to_string(),
            Self::String(value) => value.clone(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Workers {
    pub count: Option<units::WorkerCount>,
    #[serde(deserialize_with = "units::duration")]
    pub idle_timeout: Option<Duration>,
    pub max_requests: Option<u64>,
    pub max_memory: Option<ByteSize>,
    pub slowlog: Option<Slowlog>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Slowlog {
    #[serde(deserialize_with = "units::duration")]
    pub timeout: Option<Duration>,
    pub max_frames: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Queue {
    pub size: Option<usize>,
    #[serde(deserialize_with = "units::duration")]
    pub timeout: Option<Duration>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Http {
    pub threads: Option<usize>,
    pub body_buffer_size: Option<ByteSize>,
    #[serde(deserialize_with = "units::duration")]
    pub header_read_timeout: Option<Duration>,
    pub trusted_proxies: Option<crate::proxy::TrustedProxiesConfig>,
    pub compress: Option<Compress>,
    pub sendfile: Option<crate::sendfile::SendfileConfig>,
}

#[derive(Debug, Deserialize)]
pub struct Metrics {
    #[serde(deserialize_with = "units::from_str")]
    pub listen: ListenAddr,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Telemetry {
    pub trace: Option<Trace>,
    pub logs: Option<bool>,
    pub metrics: Option<bool>,
    pub profile: Option<bool>,
}

/// `trace: true`, or its options.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Trace {
    Enabled(bool),
    Options(TraceOptions),
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct TraceOptions {
    pub functions: Vec<String>,
    pub default_functions: Option<bool>,
    #[serde(deserialize_with = "sample_rules")]
    pub sample: Vec<hyperphp_tower::otel::SampleRule>,
    pub redact_query: Vec<String>,
}

fn listen<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Vec<ListenAddr>>, D::Error> {
    let addresses = OneOrMany::<String>::deserialize(deserializer)?.into_vec();
    addresses
        .iter()
        .map(|address| address.parse().map_err(serde::de::Error::custom))
        .collect::<Result<_, _>>()
        .map(Some)
}

fn sample_rules<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<hyperphp_tower::otel::SampleRule>, D::Error> {
    Vec::<String>::deserialize(deserializer)?
        .iter()
        .map(|rule| rule.parse().map_err(serde::de::Error::custom))
        .collect()
}

/// The configuration file to read: `explicit`, or the first one found.
pub fn find(explicit: Option<&Path>) -> Result<Option<PathBuf>, String> {
    if let Some(path) = explicit {
        if !path.is_file() {
            return Err(format!("the configuration file {} does not exist", path.display()));
        }
        return Ok(Some(path.to_path_buf()));
    }

    let mut directories = vec![PathBuf::from(".")];
    if let Some(home) = std::env::var_os("XDG_CONFIG_HOME") {
        directories.push(PathBuf::from(home).join("hyperphp"));
    } else if let Some(home) = std::env::var_os("HOME") {
        directories.push(PathBuf::from(home).join(".config/hyperphp"));
    }
    directories.push(PathBuf::from("/etc/hyperphp"));

    Ok(directories
        .iter()
        .flat_map(|directory| FILE_NAMES.iter().map(move |name| directory.join(name)))
        .find(|path| path.is_file()))
}

/// Reads `path`, and the keys it has that the server does not know.
pub fn read(path: &Path) -> Result<(FileConfig, Vec<String>), String> {
    let contents = std::fs::read_to_string(path)
        .map_err(|err| format!("cannot read the configuration {}: {err}", path.display()))?;
    let contents = substitute(&contents, |name| std::env::var(name).ok())
        .map_err(|err| format!("in the configuration {}: {err}", path.display()))?;
    let mut ignored = Vec::new();
    let on_ignored = |key: serde_ignored::Path<'_>| ignored.push(key.to_string());

    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or("yaml");
    let config = match extension.to_ascii_lowercase().as_str() {
        "json" => serde_ignored::deserialize(&mut serde_json::Deserializer::from_str(&contents), on_ignored)
            .map_err(|err| err.to_string()),
        "toml" => serde_ignored::deserialize(
            toml::Deserializer::parse(&contents).map_err(|e| e.to_string())?,
            on_ignored,
        )
        .map_err(|err| err.to_string()),
        _ => serde_ignored::deserialize(serde_yaml::Deserializer::from_str(&contents), on_ignored)
            .map_err(|err| err.to_string()),
    }
    .map_err(|err| format!("invalid configuration {}: {err}", path.display()))?;

    Ok((config, ignored))
}

/// Replaces `${NAME}` with the variable `NAME`, `${NAME:-default}` with `default` when it is not
/// set or empty. `$$` is a `$`. A variable that is not set without a default is an error.
fn substitute(contents: &str, var: impl Fn(&str) -> Option<String>) -> Result<String, String> {
    let mut out = String::with_capacity(contents.len());
    let mut rest = contents;

    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];

        if let Some(after) = rest.strip_prefix('$') {
            out.push('$');
            rest = after;
            continue;
        }
        let Some(inner) = rest.strip_prefix('{') else {
            out.push('$');
            continue;
        };
        let end = inner.find('}').ok_or("a `${` is not closed")?;
        let expression = &inner[..end];
        rest = &inner[end + 1..];

        let (name, default) = match expression.split_once(":-") {
            Some((name, default)) => (name, Some(default)),
            None => (expression, None),
        };
        match (
            var(name).filter(|value| !value.is_empty() || default.is_none()),
            default,
        ) {
            (Some(value), _) => out.push_str(&value),
            (None, Some(default)) => out.push_str(default),
            (None, None) => return Err(format!("the variable `{name}` is not set")),
        }
    }
    out.push_str(rest);

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(name: &str) -> Option<String> {
        match name {
            "PORT" => Some("8080".into()),
            "EMPTY" => Some(String::new()),
            _ => None,
        }
    }

    #[test]
    fn substitutes_variables() {
        assert_eq!(substitute("a ${PORT} b", vars).unwrap(), "a 8080 b");
        assert_eq!(substitute("${MISSING:-80}", vars).unwrap(), "80");
        assert_eq!(substitute("${EMPTY:-80}", vars).unwrap(), "80");
        assert_eq!(substitute("${EMPTY}", vars).unwrap(), "");
        assert_eq!(substitute("$$PORT $PORT", vars).unwrap(), "$PORT $PORT");
        assert!(substitute("${MISSING}", vars).is_err());
        assert!(substitute("${PORT", vars).is_err());
    }

    #[test]
    fn reads_every_format() {
        let dir = std::env::temp_dir().join(format!("hyperphp-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let files = [
            (
                "hyperphp.yaml",
                "listen: ':8081'\nphp:\n  define:\n    memory_limit: 256M\n    display_errors: false\nworkers:\n  count: 4\nqueue:\n  timeout: 5s\nunknown: 1\n",
            ),
            (
                "hyperphp.json",
                r#"{"listen": [":8081"], "php": {"define": {"memory_limit": "256M", "display_errors": false}}, "workers": {"count": 4}, "queue": {"timeout": "5s"}, "unknown": 1}"#,
            ),
            (
                "hyperphp.toml",
                "listen = ':8081'\nunknown = 1\n[php.define]\nmemory_limit = '256M'\ndisplay_errors = false\n[workers]\ncount = 4\n[queue]\ntimeout = 5\n",
            ),
        ];

        for (name, contents) in files {
            let path = dir.join(name);
            std::fs::write(&path, contents).unwrap();
            let (config, ignored) = read(&path).unwrap_or_else(|err| panic!("{name}: {err}"));

            assert!(
                matches!(config.listen.as_deref(), Some([ListenAddr::Tcp(a)]) if a.port() == 8081),
                "{name}"
            );
            assert_eq!(config.workers.count, Some(units::WorkerCount::Fixed(4)), "{name}");
            assert_eq!(config.queue.timeout, Some(Duration::from_secs(5)), "{name}");
            assert_eq!(config.php.define["memory_limit"].to_ini(), "256M", "{name}");
            assert_eq!(config.php.define["display_errors"].to_ini(), "0", "{name}");
            assert_eq!(ignored, ["unknown"], "{name}");
        }

        std::fs::remove_dir_all(dir).unwrap();
    }
}
