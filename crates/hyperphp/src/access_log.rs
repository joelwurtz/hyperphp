//! The access log: one line per request, PHP or static file, written by a thread of its own so
//! that a slow output never holds an HTTP thread.

use std::{
    fs::OpenOptions,
    io::{self, Write},
    net::{SocketAddr, UdpSocket},
    os::unix::net::UnixDatagram,
    path::PathBuf,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use http::{Request, Response, header};
use http_body::{Body, Frame, SizeHint};
use http_body_util::BodyExt;
use hyperphp_tower::{BoxError, ResponseBody};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Entries waiting for the thread that writes them. Above, they are dropped.
const QUEUE_SIZE: usize = 64 * 1024;

/// The `access_log` section.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AccessLogConfig {
    pub output: Output,
    #[serde(default)]
    pub format: Format,
    /// The file of `output: file`, opened for appending.
    pub path: Option<PathBuf>,
    /// The server of `output: syslog`: `udp://host:port`, or `unix:///dev/log`.
    pub address: Option<String>,
    /// The application name of the syslog messages: `hyperphp` by default.
    pub tag: Option<String>,
}

impl AccessLogConfig {
    /// `stdout`, `stderr` or the path of a file, in the text format, as `--access-log` gives it.
    pub fn from_option(value: &str) -> Self {
        let (output, path) = match value {
            "stdout" => (Output::Stdout, None),
            "stderr" => (Output::Stderr, None),
            path => (Output::File, Some(PathBuf::from(path))),
        };
        Self {
            output,
            format: Format::Text,
            path,
            address: None,
            tag: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Output {
    Stdout,
    Stderr,
    File,
    Syslog,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    /// The combined log format of Apache and nginx, with the duration in seconds.
    #[default]
    Text,
    Json,
}

/// One request.
#[derive(Debug, Serialize)]
pub struct Entry {
    /// The start of the request, in UTC.
    #[serde(serialize_with = "rfc3339")]
    pub time: SystemTime,
    pub client: Option<String>,
    pub method: String,
    pub host: Option<String>,
    pub path: String,
    pub query: Option<String>,
    pub protocol: &'static str,
    pub status: u16,
    /// The bytes of the body sent, as the client got them (compressed).
    pub body_size: u64,
    /// From the request to the end of its response, in seconds.
    pub duration: f64,
    pub referer: Option<String>,
    pub user_agent: Option<String>,
}

/// Where the entries go.
#[derive(Clone)]
pub struct AccessLog {
    entries: flume::Sender<Entry>,
}

impl AccessLog {
    /// Starts the thread that writes the entries.
    pub fn start(config: &AccessLogConfig) -> Result<Self, String> {
        let mut output = Writer::open(config)?;
        let format = config.format;
        let (entries, received) = flume::bounded::<Entry>(QUEUE_SIZE);

        std::thread::Builder::new()
            .name("access-log".into())
            .spawn(move || {
                let mut line = Vec::with_capacity(512);
                while let Ok(entry) = received.recv() {
                    let mut entry = Some(entry);
                    // Writes what came meanwhile before a flush.
                    while let Some(next) = entry.take().or_else(|| received.try_recv().ok()) {
                        line.clear();
                        match format {
                            Format::Text => text(&next, &mut line),
                            Format::Json => {
                                let _ = serde_json::to_writer(&mut line, &next);
                            }
                        }
                        if let Err(err) = output.write(&line) {
                            tracing::error!("cannot write the access log: {err}");
                        }
                    }
                    let _ = output.flush();
                }
            })
            .map_err(|err| format!("cannot start the access log: {err}"))?;

        Ok(Self { entries })
    }

    /// The entry of `request` from `client`, once its response is sent.
    pub fn start_request<B>(&self, request: &Request<B>, client: Option<SocketAddr>) -> Pending {
        let header = |name| {
            request
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        Pending {
            log: self.clone(),
            started: Instant::now(),
            entry: Some(Entry {
                time: SystemTime::now(),
                client: client.map(|c| c.ip().to_string()),
                method: request.method().to_string(),
                host: header(header::HOST).or_else(|| request.uri().authority().map(|a| a.to_string())),
                path: request.uri().path().to_owned(),
                query: request.uri().query().map(str::to_owned),
                protocol: protocol(request.version()),
                status: 0,
                body_size: 0,
                duration: 0.0,
                referer: header(header::REFERER),
                user_agent: header(header::USER_AGENT),
            }),
        }
    }

    fn send(&self, entry: Entry) {
        if self.entries.try_send(entry).is_err() {
            tracing::warn!("access log entry dropped: the log does not keep up");
        }
    }
}

/// The entry of a request without its response yet: dropped before, the client went away (499).
pub struct Pending {
    log: AccessLog,
    started: Instant,
    entry: Option<Entry>,
}

impl Pending {
    /// Logs the entry once the body of `response` ends, or the client goes away.
    pub fn respond(mut self, response: Response<ResponseBody>) -> Response<ResponseBody> {
        let mut entry = self.entry.take().expect("an entry until the response");
        entry.status = response.status().as_u16();
        let logged = Logged {
            log: self.log.clone(),
            started: self.started,
            entry: Some(entry),
        };
        response.map(|body| LoggedBody { body, logged }.boxed_unsync())
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(mut entry) = self.entry.take() {
            entry.status = 499;
            entry.duration = self.started.elapsed().as_secs_f64();
            self.log.send(entry);
        }
    }
}

struct Logged {
    log: AccessLog,
    started: Instant,
    entry: Option<Entry>,
}

impl Drop for Logged {
    fn drop(&mut self) {
        if let Some(mut entry) = self.entry.take() {
            entry.duration = self.started.elapsed().as_secs_f64();
            self.log.send(entry);
        }
    }
}

struct LoggedBody {
    body: ResponseBody,
    logged: Logged,
}

impl Body for LoggedBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = self.get_mut();
        let frame = Pin::new(&mut this.body).poll_frame(cx);
        if let (Poll::Ready(Some(Ok(frame))), Some(entry)) = (&frame, &mut this.logged.entry)
            && let Some(data) = frame.data_ref()
        {
            entry.body_size += data.len() as u64;
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

enum Writer {
    Stream(io::BufWriter<Box<dyn Write + Send>>),
    Syslog {
        socket: Syslog,
        prefix: String,
        message: Vec<u8>,
    },
}

enum Syslog {
    Udp(UdpSocket),
    Unix(UnixDatagram),
}

impl Writer {
    fn open(config: &AccessLogConfig) -> Result<Self, String> {
        let stream: Box<dyn Write + Send> = match config.output {
            Output::Stdout => Box::new(io::stdout()),
            Output::Stderr => Box::new(io::stderr()),
            Output::File => {
                let path = config.path.as_ref().ok_or("an access log `file` needs a `path`")?;
                Box::new(
                    OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(path)
                        .map_err(|err| format!("cannot open the access log {}: {err}", path.display()))?,
                )
            }
            Output::Syslog => {
                let address = config.address.as_deref().unwrap_or("unix:///dev/log");
                let socket = Syslog::connect(address)
                    .map_err(|err| format!("cannot connect to the syslog server {address}: {err}"))?;
                let host = nix::unistd::gethostname()
                    .ok()
                    .and_then(|h| h.into_string().ok())
                    .unwrap_or_else(|| "-".into());
                let tag = config.tag.as_deref().unwrap_or("hyperphp");
                // RFC 5424, facility local0, severity informational.
                let prefix = format!("<134>1 {{time}} {host} {tag} {} access - ", std::process::id());
                return Ok(Self::Syslog {
                    socket,
                    prefix,
                    message: Vec::new(),
                });
            }
        };
        Ok(Self::Stream(io::BufWriter::with_capacity(64 * 1024, stream)))
    }

    /// Writes one entry, without its end of line.
    fn write(&mut self, line: &[u8]) -> io::Result<()> {
        match self {
            Self::Stream(stream) => {
                stream.write_all(line)?;
                stream.write_all(b"\n")
            }
            Self::Syslog {
                socket,
                prefix,
                message,
            } => {
                message.clear();
                let mut time = String::new();
                rfc3339_to(SystemTime::now(), &mut time);
                message.extend_from_slice(prefix.replace("{time}", &time).as_bytes());
                message.extend_from_slice(line);
                match socket {
                    Syslog::Udp(socket) => socket.send(message).map(drop),
                    Syslog::Unix(socket) => socket.send(message).map(drop),
                }
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Stream(stream) => stream.flush(),
            Self::Syslog { .. } => Ok(()),
        }
    }
}

impl Syslog {
    fn connect(address: &str) -> io::Result<Self> {
        if let Some(path) = address.strip_prefix("unix://") {
            let socket = UnixDatagram::unbound()?;
            socket.connect(path)?;
            return Ok(Self::Unix(socket));
        }
        let address = address.strip_prefix("udp://").unwrap_or(address);
        let socket = UdpSocket::bind(if address.starts_with('[') {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        })?;
        socket.connect(address)?;
        Ok(Self::Udp(socket))
    }
}

fn protocol(version: http::Version) -> &'static str {
    match version {
        http::Version::HTTP_09 => "HTTP/0.9",
        http::Version::HTTP_10 => "HTTP/1.0",
        http::Version::HTTP_2 => "HTTP/2.0",
        http::Version::HTTP_3 => "HTTP/3.0",
        _ => "HTTP/1.1",
    }
}

/// `203.0.113.7 - - [21/Dec/2026:21:29:32 +0000] "GET /a?b=1 HTTP/1.1" 200 1234 "referer" "agent" 0.012`
fn text(entry: &Entry, out: &mut Vec<u8>) {
    let (year, month, day, hour, minute, second, _) = civil(entry.time);
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let quoted = |value: &Option<String>| match value {
        Some(value) => format!("\"{}\"", escape(value)),
        None => "\"-\"".to_owned(),
    };
    let _ = write!(
        out,
        "{} - - [{day:02}/{}/{year}:{hour:02}:{minute:02}:{second:02} +0000] \"{} {}{}{} {}\" {} {} {} {} {:.3}",
        entry.client.as_deref().unwrap_or("-"),
        MONTHS[month as usize - 1],
        escape(&entry.method),
        escape(&entry.path),
        if entry.query.is_some() { "?" } else { "" },
        escape(entry.query.as_deref().unwrap_or("")),
        entry.protocol,
        entry.status,
        entry.body_size,
        quoted(&entry.referer),
        quoted(&entry.user_agent),
        entry.duration,
    );
}

/// Escapes the quotes, backslashes and control bytes, as nginx does: `\x22`.
fn escape(value: &str) -> std::borrow::Cow<'_, str> {
    if !value.bytes().any(|b| b == b'"' || b == b'\\' || b < 0x20 || b == 0x7f) {
        return value.into();
    }
    let mut escaped = String::with_capacity(value.len() + 8);
    for c in value.chars() {
        match c {
            '"' | '\\' | '\0'..='\x1f' | '\x7f' => escaped.push_str(&format!("\\x{:02X}", c as u32)),
            c => escaped.push(c),
        }
    }
    escaped.into()
}

/// The UTC date and time of `time`: year, month, day, hour, minute, second, microsecond.
fn civil(time: SystemTime) -> (i64, u32, u32, u32, u32, u32, u32) {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    let seconds = since.as_secs() as i64;
    let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400) as u32);

    // Howard Hinnant's `civil_from_days`.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);

    (
        year,
        month,
        day,
        rest / 3600,
        rest / 60 % 60,
        rest % 60,
        since.subsec_micros(),
    )
}

fn rfc3339_to(time: SystemTime, out: &mut String) {
    use std::fmt::Write as _;
    let (year, month, day, hour, minute, second, micros) = civil(time);
    let _ = write!(
        out,
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{micros:06}Z"
    );
}

fn rfc3339<S: serde::Serializer>(time: &SystemTime, serializer: S) -> Result<S::Ok, S::Error> {
    let mut out = String::with_capacity(27);
    rfc3339_to(*time, &mut out);
    serializer.serialize_str(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> Entry {
        Entry {
            // 2026-12-21T21:29:32.035000Z
            time: UNIX_EPOCH + Duration::from_micros(1_797_888_572_035_000),
            client: Some("203.0.113.7".into()),
            method: "GET".into(),
            host: Some("example.com".into()),
            path: "/a".into(),
            query: Some("b=1".into()),
            protocol: "HTTP/1.1",
            status: 200,
            body_size: 1234,
            duration: 0.0123,
            referer: None,
            user_agent: Some("curl \"8\"".into()),
        }
    }

    #[test]
    fn dates() {
        let mut out = String::new();
        rfc3339_to(UNIX_EPOCH, &mut out);
        assert_eq!(out, "1970-01-01T00:00:00.000000Z");
        out.clear();
        rfc3339_to(entry().time, &mut out);
        assert_eq!(out, "2026-12-21T21:29:32.035000Z");
        out.clear();
        // A leap day.
        rfc3339_to(UNIX_EPOCH + Duration::from_secs(951_782_400), &mut out);
        assert_eq!(out, "2000-02-29T00:00:00.000000Z");
    }

    #[test]
    fn text_format() {
        let mut out = Vec::new();
        text(&entry(), &mut out);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            r#"203.0.113.7 - - [21/Dec/2026:21:29:32 +0000] "GET /a?b=1 HTTP/1.1" 200 1234 "-" "curl \x228\x22" 0.012"#
        );
    }

    #[test]
    fn json_format() {
        let json: serde_json::Value = serde_json::to_value(entry()).unwrap();
        assert_eq!(json["time"], "2026-12-21T21:29:32.035000Z");
        assert_eq!(json["status"], 200);
        assert_eq!(json["client"], "203.0.113.7");
        assert_eq!(json["referer"], serde_json::Value::Null);
    }
}
