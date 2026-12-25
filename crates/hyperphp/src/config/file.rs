//! The configuration file: YAML, JSON or TOML, with `${VARIABLE}` replaced by the environment.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

use schemars::JsonSchema;
use serde::Deserialize;

use super::{
    Mode,
    log::LogOutput,
    site::{CertificateOptions, HttpOptions, PhpOptions, Route, Toggle, VirtualHost, Whole},
    units::{self, ByteSize, OneOrMany},
};
use crate::{access_log::AccessLogConfig, listener::ListenAddr};

/// The names the server looks for, in `./`, `~/.config/hyperphp/` then `/etc/hyperphp/`.
const FILE_NAMES: &[&str] = &["hyperphp.yaml", "hyperphp.yml", "hyperphp.json", "hyperphp.toml"];

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(default)]
#[schemars(deny_unknown_fields)]
pub struct FileConfig {
    /// The schema of the file, for the editors.
    #[serde(rename = "$schema")]
    pub schema: Option<String>,

    // The default site: what the virtual hosts take when they do not set it.
    /// The document root.
    pub root: Option<PathBuf>,
    pub php: Toggle<PhpOptions>,
    pub http: HttpOptions,
    /// Headers set on the responses.
    pub headers: BTreeMap<String, String>,
    /// Where the requests are logged.
    pub access_log: Toggle<Whole<AccessLogConfig>>,
    pub certificate: CertificateOptions,
    /// Options for some paths of the default site.
    pub routes: Vec<Route>,
    /// Sites for some domains. They take from the top of the file what they do not set.
    pub virtual_hosts: Vec<VirtualHost>,

    // The server.
    /// Addresses to listen on: `host:port`, `:port`, `tls://host:port` or `unix:/path`.
    #[serde(deserialize_with = "listen")]
    #[schemars(with = "Option<OneOrMany<String>>")]
    pub listen: Option<Vec<ListenAddr>>,
    pub mode: Option<Mode>,
    /// The PHP workers, by name. A site chooses its pool with `php.pool` when there are several.
    pub pools: BTreeMap<String, Pool>,
    /// Threads serving the HTTP connections: the number of CPUs by default.
    pub io_threads: Option<usize>,
    /// Time a connection has to send the headers of a request.
    #[serde(deserialize_with = "units::duration")]
    #[schemars(with = "Option<units::DurationSchema>")]
    pub header_read_timeout: Option<Duration>,
    pub trusted_proxies: Option<crate::proxy::TrustedProxiesConfig>,
    pub metrics: Option<Metrics>,
    pub telemetry: Telemetry,
    /// Where the server logs: stderr by default.
    pub log: Vec<LogOutput>,
    /// Paths whose changes load the PHP code again, for development.
    pub watch: Option<Watch>,
    /// Time given to the requests in flight on a graceful stop.
    #[serde(deserialize_with = "units::duration")]
    #[schemars(with = "Option<units::DurationSchema>")]
    pub shutdown_timeout: Option<Duration>,
    /// Log the debug messages.
    pub debug: Option<bool>,
}

/// `watch: [src, config]`, or with what to ignore.
#[derive(Debug, Deserialize, JsonSchema)]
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

/// The PHP workers: what they are before they know the request they serve.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(default)]
#[schemars(deny_unknown_fields)]
pub struct Pool {
    /// Twice the number of CPUs by default.
    pub workers: Option<units::WorkerCount>,
    /// The worker script, in worker mode.
    pub worker: Option<PathBuf>,
    /// A php.ini, or `false` for none.
    pub php_ini: Option<PhpIni>,
    /// INI entries, as `-d`.
    pub ini: BTreeMap<String, Scalar>,
    /// With a range of `workers`, a worker idle for longer stops.
    #[serde(deserialize_with = "units::duration")]
    #[schemars(with = "Option<units::DurationSchema>")]
    pub idle_timeout: Option<Duration>,
    /// Requests a worker process serves before it is replaced.
    pub max_requests: Option<u64>,
    /// A worker above this memory after a request is replaced.
    pub max_memory: Option<ByteSize>,
    /// Log the stack of the slow requests.
    pub slowlog: Option<Slowlog>,
    /// The requests waiting for a worker.
    pub queue: Queue,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum PhpIni {
    None(bool),
    Path(PathBuf),
}

/// An INI value: `256M`, `1`, `true`.
#[derive(Debug, Deserialize, JsonSchema)]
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

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Slowlog {
    #[serde(deserialize_with = "units::duration")]
    #[schemars(with = "Option<units::DurationSchema>")]
    pub timeout: Option<Duration>,
    pub max_frames: Option<usize>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(default)]
#[schemars(deny_unknown_fields)]
pub struct Queue {
    pub size: Option<usize>,
    #[serde(deserialize_with = "units::duration")]
    #[schemars(with = "Option<units::DurationSchema>")]
    pub timeout: Option<Duration>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct Metrics {
    /// `host:port` or `unix:/path`.
    #[serde(deserialize_with = "units::from_str")]
    #[schemars(with = "String")]
    pub listen: ListenAddr,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(default)]
#[schemars(deny_unknown_fields)]
pub struct Telemetry {
    pub trace: Option<Trace>,
    pub logs: Option<bool>,
    pub metrics: Option<bool>,
    pub profile: Option<bool>,
}

/// `trace: true`, or its options.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Trace {
    Enabled(bool),
    Options(TraceOptions),
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(default)]
#[schemars(deny_unknown_fields)]
pub struct TraceOptions {
    pub functions: Vec<String>,
    pub default_functions: Option<bool>,
    /// The ratio of the requests to record: `[HOST]/PATH=RATIO`, the first that matches applies.
    #[serde(deserialize_with = "sample_rules")]
    #[schemars(with = "Vec<String>")]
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
                "listen: ':8081'\npools:\n  app:\n    workers: 4\n    ini:\n      memory_limit: 256M\n      display_errors: false\n    queue:\n      timeout: 5s\nvirtual_hosts:\n  - domains: a.test\n    php: false\n    unknown: 1\nunknown: 1\n",
            ),
            (
                "hyperphp.json",
                r#"{"$schema": "config.schema.json", "listen": [":8081"], "pools": {"app": {"workers": 4, "ini": {"memory_limit": "256M", "display_errors": false}, "queue": {"timeout": "5s"}}}, "virtual_hosts": [{"domains": ["a.test"], "php": false, "unknown": 1}], "unknown": 1}"#,
            ),
            (
                "hyperphp.toml",
                "listen = ':8081'\nunknown = 1\n[pools.app]\nworkers = 4\n[pools.app.ini]\nmemory_limit = '256M'\ndisplay_errors = false\n[pools.app.queue]\ntimeout = 5\n[[virtual_hosts]]\ndomains = 'a.test'\nphp = false\nunknown = 1\n",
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
            let pool = &config.pools["app"];
            assert_eq!(pool.workers, Some(units::WorkerCount::Fixed(4)), "{name}");
            assert_eq!(pool.queue.timeout, Some(Duration::from_secs(5)), "{name}");
            assert_eq!(pool.ini["memory_limit"].to_ini(), "256M", "{name}");
            assert_eq!(pool.ini["display_errors"].to_ini(), "0", "{name}");
            assert_eq!(config.virtual_hosts[0].php.enabled, Some(false), "{name}");
            let mut ignored = ignored;
            ignored.sort();
            assert_eq!(ignored, ["unknown", "virtual_hosts.0.unknown"], "{name}");
        }

        std::fs::remove_dir_all(dir).unwrap();
    }
}
