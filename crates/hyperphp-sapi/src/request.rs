//! What crosses between the server and a PHP worker: the request, given to PHP whole, and the
//! response, given back as one message when it is small and as a stream otherwise.
//!
//! When the worker is in another process, the body and the response go through a [`Link`]
//! instead of channels.

use std::{
    ffi::CString,
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use http::{HeaderName, HeaderValue, StatusCode};
use parking_lot::Mutex;

/// The way from a PHP worker to a server in another process: one request at a time.
pub trait Link: Send {
    /// Sends the head and the first bytes of the response: all of it when `full`, the start of a
    /// stream otherwise.
    fn send_head(&mut self, full: bool, head: &ResponseHead, body: &[u8]) -> std::io::Result<()>;
    /// Sends the next bytes of a streamed response.
    fn send_chunk(&mut self, data: &[u8]) -> std::io::Result<()>;
    /// Ends a streamed response.
    fn send_end(&mut self) -> std::io::Result<()>;
    /// The next chunk of the body, empty at its end.
    fn read_body(&mut self) -> Result<Bytes, BodyIncomplete>;
    /// The response ended: the server no longer serves the body.
    fn end(&mut self);
    /// The client went away.
    fn cancelled(&self) -> bool {
        false
    }
}

pub type SharedLink = Arc<Mutex<dyn Link>>;

/// Output kept before the response starts: a response this small goes out in one piece, with a
/// `content-length`.
const STREAM_THRESHOLD: usize = 64 * 1024;

/// Chunks of a streamed response waiting to be written to the client. Above, PHP waits.
pub const STREAM_CHANNEL_SIZE: usize = 16;

/// Where a PHP worker sends the start of a response.
pub type Respond = flume::Sender<ResponseStart>;

/// The channel of the start of a response: the worker sends on the first end, the server waits
/// on the second.
pub fn respond_channel() -> (Respond, flume::Receiver<ResponseStart>) {
    flume::bounded(1)
}

/// Sends a response with `status` and no body.
pub fn respond_status(respond: &Respond, status: StatusCode) {
    let _ = respond.send(ResponseStart::Full {
        head: ResponseHead::status(status),
        body: Bytes::new(),
    });
}

/// A request for a PHP worker.
pub struct Job {
    pub info: RequestInfo,
    pub server_vars: ServerVars,
    pub body: RequestBody,
    pub respond: Respond,
    /// After it, a request that no worker took yet gets a 503.
    pub deadline: Instant,
}

/// The fields of `SG(request_info)`. The strings live until the request ends: PHP keeps pointers
/// to them.
pub struct RequestInfo {
    pub method: CString,
    pub request_uri: CString,
    pub query_string: CString,
    pub script_filename: CString,
    pub content_type: Option<CString>,
    pub content_length: i64,
    pub cookie: Option<CString>,
    pub authorization: Option<CString>,
    /// 1000 for HTTP/1.0, 1100 for HTTP/1.1, 2000 for HTTP/2.
    pub proto_num: i32,
    /// Seconds since the epoch.
    pub request_time: f64,
    pub head_only: bool,
    /// When the request was queued for a worker, [`monotonic_ns`]: 0 when unknown.
    pub queued_at: u64,
    /// The span of the server for this request, when its trace is recorded: the worker records
    /// its spans under it (`otel` feature).
    pub trace: Option<TraceParent>,
}

/// A span of a recorded trace, as W3C trace context identifies it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceParent {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
}

/// `CLOCK_MONOTONIC` in nanoseconds: the same clock in every process of the machine, so a worker
/// process can tell how long a request waited for it.
pub fn monotonic_ns() -> u64 {
    nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC).map_or(0, |now| {
        u64::try_from(now.tv_sec()).unwrap_or(0) * 1_000_000_000 + u64::try_from(now.tv_nsec()).unwrap_or(0)
    })
}

/// The `$_SERVER` entries, built on the HTTP thread so the PHP worker only copies them.
///
/// Names are NUL terminated, as `php_register_variable_safe` wants them.
#[derive(Default)]
pub struct ServerVars {
    buf: Vec<u8>,
    /// `(name, value, value length)` offsets in `buf`.
    entries: Vec<(u32, u32, u32)>,
}

impl ServerVars {
    pub fn with_capacity(entries: usize) -> Self {
        Self {
            buf: Vec::with_capacity(entries * 32),
            entries: Vec::with_capacity(entries),
        }
    }

    /// `entries` must point into `buf`, each name followed by its NUL (checked by the caller).
    pub fn from_raw(buf: Vec<u8>, entries: Vec<(u32, u32, u32)>) -> Self {
        Self { buf, entries }
    }

    pub fn raw(&self) -> (&[u8], &[(u32, u32, u32)]) {
        (&self.buf, &self.entries)
    }

    pub fn push(&mut self, name: &[u8], value: &[u8]) {
        self.push_with(name.len(), |buf| buf.extend_from_slice(name), value);
    }

    /// Adds `HTTP_<NAME>` for a request header: upper case, `-` turned into `_`.
    pub fn push_header(&mut self, name: &str, value: &[u8]) {
        self.push_with(
            name.len() + 5,
            |buf| {
                buf.extend_from_slice(b"HTTP_");
                buf.extend(name.bytes().map(|b| match b {
                    b'-' => b'_',
                    b => b.to_ascii_uppercase(),
                }));
            },
            value,
        );
    }

    fn push_with(&mut self, name_len: usize, write_name: impl FnOnce(&mut Vec<u8>), value: &[u8]) {
        let name_start = self.buf.len();
        write_name(&mut self.buf);
        debug_assert_eq!(self.buf.len() - name_start, name_len);
        self.buf.push(0);
        let value_start = self.buf.len();
        self.buf.extend_from_slice(value);

        self.entries
            .push((name_start as u32, value_start as u32, value.len() as u32));
    }

    /// `(name with its NUL, value)` pairs.
    pub fn iter(&self) -> impl Iterator<Item = (&[u8], &[u8])> {
        self.entries.iter().map(|&(name, value, len)| {
            let (name, value, len) = (name as usize, value as usize, len as usize);
            (&self.buf[name..value], &self.buf[value..value + len])
        })
    }
}

/// The request body ended before its end: the client went away, or sent less than its
/// `content-length`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BodyIncomplete;

/// A chunk of a streamed request body.
pub type BodyChunk = Result<Bytes, BodyIncomplete>;

/// The request body, read by PHP through `read_post`.
pub enum RequestBody {
    Empty,
    /// Read whole before PHP started.
    Buffered(Bytes),
    /// What was read before PHP started, then the rest as it comes.
    Streaming {
        buffered: Bytes,
        rest: flume::Receiver<BodyChunk>,
    },
    /// In a worker process: what came with the request, then the rest asked to the master.
    Remote {
        buffered: Bytes,
        conn: SharedLink,
        more: bool,
    },
    /// The body ended early: what PHP read of it is not the whole.
    Incomplete,
}

impl RequestBody {
    /// Fills `out` with the next bytes of the body, waiting for them if needed. Returns less than
    /// `out.len()` only at the end of the body: PHP takes a short read for the end
    /// (`sapi_read_standard_form_data`).
    pub fn read(&mut self, out: &mut [u8]) -> usize {
        let mut read = 0;

        while read < out.len() {
            match self {
                Self::Empty | Self::Incomplete => break,
                Self::Buffered(buffered) | Self::Streaming { buffered, .. } | Self::Remote { buffered, .. }
                    if !buffered.is_empty() =>
                {
                    let n = (out.len() - read).min(buffered.len());
                    out[read..read + n].copy_from_slice(&buffered.split_to(n));
                    read += n;
                }
                Self::Buffered(_) | Self::Remote { more: false, .. } => *self = Self::Empty,
                Self::Streaming { buffered, rest } => match rest.recv() {
                    Ok(Ok(chunk)) => *buffered = chunk,
                    Ok(Err(BodyIncomplete)) => *self = Self::Incomplete,
                    Err(_) => *self = Self::Empty,
                },
                Self::Remote { buffered, conn, more } => {
                    let next = conn.lock().read_body();
                    match next {
                        Ok(chunk) if !chunk.is_empty() => *buffered = chunk,
                        Ok(_) => *more = false,
                        Err(BodyIncomplete) => *self = Self::Incomplete,
                    }
                }
            }
        }

        read
    }

    /// The body ended before its end.
    pub fn is_incomplete(&self) -> bool {
        matches!(self, Self::Incomplete)
    }
}

#[derive(Debug, Clone)]
pub struct ResponseHead {
    pub status: StatusCode,
    /// The reason phrase PHP set with the status line (`header("HTTP/1.1 399 Custom")`), sent
    /// instead of the one of the code.
    pub reason: Option<Bytes>,
    pub headers: Vec<(HeaderName, HeaderValue)>,
    /// How long the request waited in the queue before a worker took it: `None` for a response no
    /// worker made.
    pub queue_time: Option<Duration>,
    /// The route of the application that handled the request (`hyperphp_set_route()`), for the
    /// traces.
    pub route: Option<String>,
}

impl ResponseHead {
    pub fn status(status: StatusCode) -> Self {
        Self {
            status,
            reason: None,
            headers: Vec::new(),
            queue_time: None,
            route: None,
        }
    }
}

/// The start of a response, sent once per request by the PHP worker.
pub enum ResponseStart {
    /// The whole response: PHP finished before it wrote [`STREAM_THRESHOLD`] bytes or flushed.
    Full { head: ResponseHead, body: Bytes },
    /// The head and the first bytes, the rest comes through `rest`.
    Stream {
        head: ResponseHead,
        first: Bytes,
        rest: flume::Receiver<Bytes>,
    },
}

/// Where the output of PHP goes.
enum Sink {
    /// To an HTTP thread of this process. `respond` until the response started, `stream` after.
    Local {
        respond: Option<Respond>,
        stream: Option<flume::Sender<Bytes>>,
    },
    /// To the master, from a worker process.
    Remote {
        conn: SharedLink,
        started: bool,
        ended: bool,
    },
    /// To the log: output that belongs to no request.
    Log,
}

/// Collects the output of PHP and hands it to the HTTP thread.
pub struct ResponseWriter {
    sink: Sink,
    head: Option<ResponseHead>,
    buf: BytesMut,
    head_only: bool,
    aborted: bool,
    /// The response ended early (`fastcgi_finish_request()`): the output of the rest of the script
    /// goes nowhere.
    discard: bool,
    /// Given to the head, whichever sets it.
    queue_time: Option<Duration>,
    route: Option<String>,
}

impl ResponseWriter {
    fn with_sink(sink: Sink, head_only: bool) -> Self {
        Self {
            sink,
            head: None,
            buf: BytesMut::new(),
            head_only,
            aborted: false,
            discard: false,
            queue_time: None,
            route: None,
        }
    }

    pub fn new(respond: Respond, head_only: bool) -> Self {
        Self::with_sink(
            Sink::Local {
                respond: Some(respond),
                stream: None,
            },
            head_only,
        )
    }

    pub fn remote(conn: SharedLink, head_only: bool) -> Self {
        Self::with_sink(
            Sink::Remote {
                conn,
                started: false,
                ended: false,
            },
            head_only,
        )
    }

    /// Output that belongs to no request (a worker script between two requests): logged.
    pub fn log() -> Self {
        Self::with_sink(Sink::Log, false)
    }

    fn is_open(&self) -> bool {
        match &self.sink {
            Sink::Local { respond, stream } => respond.is_some() || stream.is_some(),
            Sink::Remote { ended, .. } => !ended,
            Sink::Log => false,
        }
    }

    fn is_started(&self) -> bool {
        match &self.sink {
            Sink::Local { respond, .. } => respond.is_none(),
            Sink::Remote { started, .. } => *started,
            Sink::Log => true,
        }
    }

    pub fn has_head(&self) -> bool {
        self.head.is_some()
    }

    /// A worker took the request after it waited `queue_time`.
    pub fn set_queue_time(&mut self, queue_time: Duration) {
        self.queue_time = Some(queue_time);
    }

    /// The route of the application that handles the request, given with the head: ignored once
    /// the response started.
    pub fn set_route(&mut self, route: String) {
        self.route = Some(route);
    }

    pub fn set_head(&mut self, head: ResponseHead) {
        if !self.is_started() {
            self.head = Some(head);
        }
    }

    /// The response was sent: what the script writes now is not part of it.
    pub fn is_finished(&self) -> bool {
        !self.is_open()
    }

    /// The client went away: the output goes nowhere.
    pub fn is_aborted(&self) -> bool {
        self.aborted
    }

    pub fn write(&mut self, data: &[u8]) {
        if self.aborted || self.head_only || self.discard {
            return;
        }

        if !self.is_open() {
            let _ = std::io::Write::write_all(&mut std::io::stderr(), data);
            return;
        }

        self.buf.extend_from_slice(data);

        if self.buf.len() >= STREAM_THRESHOLD {
            self.flush();
        }
    }

    /// Sends the head, if not done yet, and the output written so far.
    pub fn flush(&mut self) {
        if self.aborted || !self.is_open() {
            return;
        }

        if let Sink::Remote { conn, .. } = &self.sink
            && conn.lock().cancelled()
        {
            self.aborted = true;
            return;
        }

        if !self.is_started() {
            let mut head = self.head.take().unwrap_or_else(|| ResponseHead::status(StatusCode::OK));
            head.queue_time = self.queue_time;
            head.route = self.route.take();
            let first = self.buf.split().freeze();

            self.aborted = !match &mut self.sink {
                Sink::Local { respond, stream } => {
                    let (sender, rest) = flume::bounded(STREAM_CHANNEL_SIZE);
                    let sent = respond
                        .take()
                        .is_some_and(|r| r.send(ResponseStart::Stream { head, first, rest }).is_ok());
                    *stream = Some(sender);
                    sent
                }
                Sink::Remote { conn, started, .. } => {
                    *started = true;
                    conn.lock().send_head(false, &head, &first).is_ok()
                }
                Sink::Log => true,
            };

            return;
        }

        if self.buf.is_empty() {
            return;
        }

        let chunk = self.buf.split().freeze();
        self.aborted = !match &self.sink {
            Sink::Local { stream, .. } => stream.as_ref().is_some_and(|s| s.send(chunk).is_ok()),
            Sink::Remote { conn, .. } => conn.lock().send_chunk(&chunk).is_ok(),
            Sink::Log => true,
        };
    }

    /// Ends the response while the script goes on, as `fastcgi_finish_request()`: its output is
    /// dropped.
    pub fn finish_request(&mut self) {
        self.finish();
        self.discard = true;
    }

    /// Ends the response: sends it whole if it did not start yet. The output written afterwards is
    /// logged.
    pub fn finish(&mut self) {
        if !self.is_open() {
            return;
        }

        if !self.is_started() {
            let mut head = self
                .head
                .take()
                .unwrap_or_else(|| ResponseHead::status(StatusCode::INTERNAL_SERVER_ERROR));
            head.queue_time = self.queue_time;
            head.route = self.route.take();
            let body = self.buf.split().freeze();

            match &mut self.sink {
                Sink::Local { respond, .. } => {
                    if let Some(respond) = respond.take() {
                        let _ = respond.send(ResponseStart::Full { head, body });
                    }
                }
                Sink::Remote { conn, ended, .. } => {
                    let mut conn = conn.lock();
                    let _ = conn.send_head(true, &head, &body);
                    conn.end();
                    *ended = true;
                }
                Sink::Log => {}
            }

            return;
        }

        self.flush();

        match &mut self.sink {
            Sink::Local { stream, .. } => *stream = None,
            Sink::Remote { conn, ended, .. } => {
                let mut conn = conn.lock();
                let _ = conn.send_end();
                conn.end();
                *ended = true;
            }
            Sink::Log => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_vars() {
        let mut vars = ServerVars::default();
        vars.push(b"REQUEST_METHOD", b"GET");
        vars.push_header("x-forwarded-for", b"1.2.3.4");
        vars.push(b"EMPTY", b"");

        let vars = vars.iter().collect::<Vec<_>>();

        assert_eq!(
            vars,
            [
                (&b"REQUEST_METHOD\0"[..], &b"GET"[..]),
                (&b"HTTP_X_FORWARDED_FOR\0"[..], &b"1.2.3.4"[..]),
                (&b"EMPTY\0"[..], &b""[..]),
            ]
        );
    }

    #[test]
    fn body_streams_after_the_buffered_part() {
        let (sender, rest) = flume::bounded(4);
        let mut body = RequestBody::Streaming {
            buffered: Bytes::from_static(b"abc"),
            rest,
        };
        sender.send(Ok(Bytes::from_static(b"defg"))).unwrap();
        drop(sender);

        // Only the last read is short, across the end of the buffered part and of every chunk.
        let mut out = [0; 2];
        let reads = std::iter::from_fn(|| {
            let n = body.read(&mut out);
            (n > 0).then(|| out[..n].to_vec())
        })
        .collect::<Vec<_>>();

        assert_eq!(reads, [&b"ab"[..], b"cd", b"ef", b"g"]);
        assert_eq!(body.read(&mut out), 0);
        assert!(!body.is_incomplete());
    }

    #[test]
    fn body_ending_early_is_incomplete() {
        let (sender, rest) = flume::bounded(4);
        let mut body = RequestBody::Streaming {
            buffered: Bytes::from_static(b"abc"),
            rest,
        };
        sender.send(Err(BodyIncomplete)).unwrap();

        let mut out = [0; 8];
        assert_eq!(body.read(&mut out), 3);
        assert!(body.is_incomplete());
        assert_eq!(body.read(&mut out), 0);
    }

    #[test]
    fn small_response_is_sent_whole() {
        let (respond, receive) = respond_channel();
        let mut writer = ResponseWriter::new(respond, false);
        assert!(writer.is_open());
        writer.set_head(ResponseHead::status(StatusCode::CREATED));
        writer.write(b"hello ");
        writer.write(b"world");
        writer.finish();
        // A worker script writing between two requests.
        assert!(!writer.is_open());
        writer.write(b"logged");
        assert!(writer.buf.is_empty());

        match receive.recv().unwrap() {
            ResponseStart::Full { head, body } => {
                assert_eq!(head.status, StatusCode::CREATED);
                assert_eq!(body, "hello world");
            }
            ResponseStart::Stream { .. } => panic!("expected a full response"),
        }
    }

    #[test]
    fn large_response_is_streamed() {
        let (respond, receive) = respond_channel();
        let mut writer = ResponseWriter::new(respond, false);
        writer.set_head(ResponseHead::status(StatusCode::OK));
        let chunk = vec![b'a'; STREAM_THRESHOLD];

        let reader = std::thread::spawn(move || match receive.recv().unwrap() {
            ResponseStart::Stream { first, rest, .. } => {
                let mut total = first.len();
                while let Ok(chunk) = rest.recv() {
                    total += chunk.len();
                }
                total
            }
            ResponseStart::Full { .. } => panic!("expected a stream"),
        });

        writer.write(&chunk);
        writer.write(b"tail");
        writer.finish();

        assert_eq!(reader.join().unwrap(), STREAM_THRESHOLD + 4);
    }

    #[test]
    fn head_request_has_no_body() {
        let (respond, receive) = respond_channel();
        let mut writer = ResponseWriter::new(respond, true);
        writer.set_head(ResponseHead::status(StatusCode::OK));
        writer.write(b"ignored");
        writer.finish();

        assert!(matches!(receive.recv().unwrap(), ResponseStart::Full { body, .. } if body.is_empty()));
    }

    #[test]
    fn gone_client_aborts() {
        let (respond, receive) = respond_channel();
        drop(receive);
        let mut writer = ResponseWriter::new(respond, false);
        writer.write(b"x");
        writer.flush();

        assert!(writer.aborted);
    }
}
