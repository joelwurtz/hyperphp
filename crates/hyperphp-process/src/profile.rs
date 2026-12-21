//! The export of the samples of the profiler (`otel` feature) to Sentry, as its continuous
//! profiling: "sample format v2" chunks, one per envelope, to the project of `SENTRY_DSN`, with
//! `SENTRY_RELEASE` and `SENTRY_ENVIRONMENT`.
//!
//! Each process exports its own, from a thread: a worker process installs it after the fork.

use std::{fmt, io::Read, str::FromStr, thread::JoinHandle, time::Duration};

use hyperphp_sapi::profile::{self, Chunk};
use serde_json::{Map, Value, json};

/// Chunks waiting for the export, above which a new one is dropped: PHP never waits for it.
const QUEUE: usize = 10;

/// Where the chunks of a project go, from its DSN:
/// `{scheme}://{public_key}[:{secret_key}]@{host}[/{path}]/{project_id}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dsn {
    /// The envelope endpoint of the project.
    endpoint: String,
    public_key: String,
    secret_key: Option<String>,
}

/// A [`Dsn`] that does not parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidDsn;

impl fmt::Display for InvalidDsn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid Sentry DSN: expected `https://<key>@<host>/<project id>`")
    }
}

impl std::error::Error for InvalidDsn {}

impl FromStr for Dsn {
    type Err = InvalidDsn;

    fn from_str(dsn: &str) -> Result<Self, Self::Err> {
        let (scheme, rest) = dsn.trim().split_once("://").ok_or(InvalidDsn)?;
        if scheme != "https" && scheme != "http" {
            return Err(InvalidDsn);
        }
        let (keys, rest) = rest.split_once('@').ok_or(InvalidDsn)?;
        let (public_key, secret_key) = match keys.split_once(':') {
            Some((public, secret)) => (public, Some(secret.to_owned())),
            None => (keys, None),
        };
        let (host_path, project_id) = rest.trim_end_matches('/').rsplit_once('/').ok_or(InvalidDsn)?;
        if public_key.is_empty() || host_path.is_empty() || project_id.is_empty() {
            return Err(InvalidDsn);
        }
        Ok(Self {
            endpoint: format!("{scheme}://{host_path}/api/{project_id}/envelope/"),
            public_key: public_key.to_owned(),
            secret_key,
        })
    }
}

impl Dsn {
    /// The DSN of `SENTRY_DSN`.
    pub fn from_env() -> Result<Self, InvalidDsn> {
        std::env::var("SENTRY_DSN").map_err(|_| InvalidDsn)?.parse()
    }

    fn auth(&self) -> String {
        let mut auth = format!(
            "Sentry sentry_version=7, sentry_client={}, sentry_key={}",
            client(),
            self.public_key
        );
        if let Some(secret) = &self.secret_key {
            auth.push_str(", sentry_secret=");
            auth.push_str(secret);
        }
        auth
    }
}

/// The export of the chunks of this process: [`ProfileExporter::shutdown`] sends the last ones.
pub struct ProfileExporter {
    /// `None` ends the export: the sink of the profiler keeps a sender for the life of the
    /// process.
    sender: flume::Sender<Option<Chunk>>,
    thread: JoinHandle<()>,
}

impl ProfileExporter {
    /// Sends the chunks not sent yet, then stops.
    pub fn shutdown(self) {
        if self.sender.send(None).is_ok() {
            let _ = self.thread.join();
        }
    }
}

/// Exports the samples of the profiler of this process to the project of `SENTRY_DSN`.
pub fn install() -> Result<ProfileExporter, std::io::Error> {
    let dsn = Dsn::from_env().map_err(std::io::Error::other)?;
    let release = std::env::var("SENTRY_RELEASE").ok();
    let environment = std::env::var("SENTRY_ENVIRONMENT").unwrap_or_else(|_| "production".to_owned());
    let profiler_id = random_id()?;

    let (sender, chunks) = flume::bounded::<Option<Chunk>>(QUEUE);
    let thread = std::thread::Builder::new()
        .name("hyperphp-profile-export".into())
        .spawn({
            let profiler_id = profiler_id.clone();
            move || {
                let client = match reqwest::blocking::Client::builder()
                    .timeout(Duration::from_secs(10))
                    .user_agent(client())
                    .build()
                {
                    Ok(client) => client,
                    Err(err) => {
                        tracing::error!("cannot export the profiles: {err}");
                        return;
                    }
                };
                let auth = dsn.auth();
                while let Ok(Some(chunk)) = chunks.recv() {
                    let Ok(chunk_id) = random_id() else {
                        continue;
                    };
                    let body = envelope(&chunk_body(
                        &chunk,
                        &profiler_id,
                        &chunk_id,
                        release.as_deref(),
                        &environment,
                    ));
                    let sent = client
                        .post(&dsn.endpoint)
                        .header("X-Sentry-Auth", &auth)
                        .header("Content-Type", "application/x-sentry-envelope")
                        .body(body)
                        .send()
                        .and_then(reqwest::blocking::Response::error_for_status);
                    if let Err(err) = sent {
                        tracing::warn!("cannot send a profile: {err}");
                    }
                }
            }
        })?;

    let queue = sender.clone();
    profile::start(
        profiler_id,
        Box::new(move |chunk| {
            if queue.try_send(Some(chunk)).is_err() {
                tracing::debug!("profile export behind: a chunk is dropped");
            }
        }),
    );

    Ok(ProfileExporter { sender, thread })
}

fn client() -> String {
    concat!("hyperphp/", env!("CARGO_PKG_VERSION")).to_owned()
}

/// 16 random bytes in hexadecimal, as Sentry takes a UUID without its dashes.
fn random_id() -> std::io::Result<String> {
    let mut bytes = [0; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// An envelope of one `profile_chunk` item.
fn envelope(chunk: &Value) -> Vec<u8> {
    let payload = chunk.to_string();
    let header = json!({"sdk": {"name": "hyperphp", "version": env!("CARGO_PKG_VERSION")}});
    let item = json!({
        "type": "profile_chunk",
        "platform": "php",
        "content_type": "application/json",
        "length": payload.len(),
    });
    format!("{header}\n{item}\n{payload}\n").into_bytes()
}

/// A chunk as Sentry reads it ("sample format v2").
fn chunk_body(chunk: &Chunk, profiler_id: &str, chunk_id: &str, release: Option<&str>, environment: &str) -> Value {
    let thread_id = chunk.thread_id.to_string();
    let frames = chunk
        .frames
        .iter()
        .map(|frame| {
            let mut out = Map::new();
            out.insert("function".into(), frame.function.clone().into());
            if let Some(module) = &frame.module {
                out.insert("module".into(), module.clone().into());
            }
            if let Some(path) = &frame.abs_path {
                out.insert("abs_path".into(), path.clone().into());
                out.insert("filename".into(), path.clone().into());
                // As Sentry decides for PHP: the code of the application, not of its dependencies.
                out.insert("in_app".into(), (!path.contains("/vendor/")).into());
            }
            if let Some(line) = frame.lineno {
                out.insert("lineno".into(), line.into());
            }
            Value::Object(out)
        })
        .collect::<Vec<_>>();
    let samples = chunk
        .samples
        .iter()
        .map(|sample| json!({"timestamp": sample.timestamp, "stack_id": sample.stack_id, "thread_id": thread_id}))
        .collect::<Vec<_>>();

    json!({
        "version": "2",
        "profiler_id": profiler_id,
        "chunk_id": chunk_id,
        "platform": "php",
        "release": release,
        "environment": environment,
        "client_sdk": {"name": "hyperphp", "version": env!("CARGO_PKG_VERSION")},
        "profile": {
            "frames": frames,
            "stacks": chunk.stacks,
            "samples": samples,
            "thread_metadata": {thread_id: {"name": "php"}},
        },
    })
}

#[cfg(test)]
mod tests {
    use hyperphp_sapi::profile::{Frame, Sample};

    use super::*;

    #[test]
    fn a_dsn_gives_the_envelope_endpoint_and_the_keys() {
        let dsn: Dsn = "https://abc@o1.ingest.sentry.io/42".parse().unwrap();
        assert_eq!(dsn.endpoint, "https://o1.ingest.sentry.io/api/42/envelope/");
        assert_eq!(
            dsn.auth(),
            format!("Sentry sentry_version=7, sentry_client={}, sentry_key=abc", client())
        );

        let dsn: Dsn = "http://abc:def@localhost:9000/sentry/7".parse().unwrap();
        assert_eq!(dsn.endpoint, "http://localhost:9000/sentry/api/7/envelope/");
        assert!(dsn.auth().ends_with(", sentry_key=abc, sentry_secret=def"));

        for invalid in [
            "",
            "abc@host/1",
            "ftp://abc@host/1",
            "https://host/1",
            "https://abc@host",
        ] {
            assert!(invalid.parse::<Dsn>().is_err(), "{invalid}");
        }
    }

    #[test]
    fn a_chunk_is_an_envelope_of_one_item_of_its_length() {
        let chunk = Chunk {
            thread_id: 1234,
            frames: vec![
                Frame {
                    function: "App\\Home::index".into(),
                    module: Some("App\\Home".into()),
                    abs_path: Some("/app/src/Home.php".into()),
                    lineno: Some(42),
                },
                Frame {
                    function: "Symfony\\Component\\HttpKernel\\HttpKernel::handle".into(),
                    module: Some("Symfony\\Component\\HttpKernel\\HttpKernel".into()),
                    abs_path: Some("/app/vendor/symfony/http-kernel/HttpKernel.php".into()),
                    lineno: Some(70),
                },
                Frame {
                    function: "usleep".into(),
                    module: None,
                    abs_path: None,
                    lineno: None,
                },
            ],
            stacks: vec![vec![2, 0, 1], vec![0, 1]],
            samples: vec![
                Sample {
                    timestamp: 1_766_224_800.010_1,
                    stack_id: 0,
                },
                Sample {
                    timestamp: 1_766_224_800.02,
                    stack_id: 1,
                },
            ],
        };
        let body = chunk_body(
            &chunk,
            "71bba98d90b545c39f2ae73f702d7ef4",
            "3e11",
            Some("app@1"),
            "prod",
        );
        let envelope = String::from_utf8(envelope(&body)).unwrap();
        let lines = envelope.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 3);
        let item: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(item["type"], "profile_chunk");
        assert_eq!(item["platform"], "php");
        assert_eq!(item["length"], lines[2].len());

        let payload: Value = serde_json::from_str(lines[2]).unwrap();
        assert_eq!(payload["version"], "2");
        assert_eq!(payload["platform"], item["platform"]);
        assert_eq!(payload["release"], "app@1");
        let profile = &payload["profile"];
        assert_eq!(
            profile["samples"][1],
            json!({"timestamp": 1_766_224_800.02, "stack_id": 1, "thread_id": "1234"})
        );
        assert_eq!(profile["stacks"], json!([[2, 0, 1], [0, 1]]));
        assert_eq!(profile["frames"][0]["in_app"], true);
        assert_eq!(profile["frames"][1]["in_app"], false);
        assert_eq!(profile["frames"][2], json!({"function": "usleep"}));
        assert_eq!(profile["thread_metadata"]["1234"]["name"], "php");
    }
}
