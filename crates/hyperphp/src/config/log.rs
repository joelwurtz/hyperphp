//! Where the server writes its log: stderr by default, or the outputs of the `log` section.

use std::{fs::OpenOptions, path::PathBuf};

use schemars::JsonSchema;
use serde::Deserialize;
use tracing::Subscriber;
use tracing_subscriber::{EnvFilter, Layer, registry::LookupSpan};

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LogOutput {
    #[serde(default)]
    pub output: Output,
    #[serde(default)]
    pub format: Format,
    /// The least severe level written: `trace`, `debug`, `info` (or `debug` with `--debug`),
    /// `warn`, `error`. `RUST_LOG` wins over it.
    pub level: Option<Level>,
    /// The file of `output: file`, opened for appending.
    pub path: Option<PathBuf>,
}

impl Default for LogOutput {
    fn default() -> Self {
        Self {
            output: Output::Stderr,
            format: Format::Text,
            level: None,
            path: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Output {
    #[default]
    Stderr,
    Stdout,
    File,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    #[default]
    Text,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Trace,
    Debug,
    Info,
    #[serde(alias = "warning")]
    Warn,
    Error,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Self::Trace => "trace",
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

pub type BoxLayer<S> = Box<dyn Layer<S> + Send + Sync>;

impl LogOutput {
    /// The layer writing to this output. Fails when its file cannot be opened.
    pub fn layer<S>(&self, debug: bool) -> Result<BoxLayer<S>, String>
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        let filter = filter(self.level, debug);
        let layer = tracing_subscriber::fmt::layer();

        Ok(match (self.output, self.format) {
            (Output::Stderr, Format::Text) => layer.with_writer(std::io::stderr).with_filter(filter).boxed(),
            (Output::Stderr, Format::Json) => layer.json().with_writer(std::io::stderr).with_filter(filter).boxed(),
            (Output::Stdout, Format::Text) => layer.with_writer(std::io::stdout).with_filter(filter).boxed(),
            (Output::Stdout, Format::Json) => layer.json().with_writer(std::io::stdout).with_filter(filter).boxed(),
            (Output::File, format) => {
                let path = self.path.as_ref().ok_or("a log output `file` needs a `path`")?;
                let file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .map_err(|err| format!("cannot open the log file {}: {err}", path.display()))?;
                // Without colors: a file is no terminal.
                let layer = layer.with_ansi(false).with_writer(std::sync::Mutex::new(file));
                match format {
                    Format::Text => layer.with_filter(filter).boxed(),
                    Format::Json => layer.json().with_filter(filter).boxed(),
                }
            }
        })
    }
}

fn filter(level: Option<Level>, debug: bool) -> EnvFilter {
    EnvFilter::try_from_default_env()
        // The exporters log their start in each worker process.
        .unwrap_or_else(|_| {
            let level = level.unwrap_or(if debug { Level::Debug } else { Level::Info });
            let mut directives = level.as_str().to_string();
            if !debug {
                directives.push_str(",opentelemetry=warn");
            }
            EnvFilter::new(directives)
        })
        // Written to stderr as PHP wrote them, not again here.
        .add_directive("php::stderr=off".parse().expect("a valid directive"))
}
