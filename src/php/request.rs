//! What crosses between the HTTP threads and a PHP worker: the request, given to PHP whole, and
//! the response, given back as one message when it is small and as a stream otherwise.

use std::ffi::CString;

use bytes::{Bytes, BytesMut};
use http::{HeaderName, HeaderValue, StatusCode};
use tokio::sync::{mpsc, oneshot};

/// Output kept before the response starts: a response this small goes out in one piece, with a
/// `content-length`.
const STREAM_THRESHOLD: usize = 64 * 1024;

/// Chunks of a streamed response waiting to be written to the client. Above, PHP waits.
const STREAM_CHANNEL_SIZE: usize = 16;

/// A request for a PHP worker.
pub struct Job {
    pub info: RequestInfo,
    pub server_vars: ServerVars,
    pub body: RequestBody,
    pub respond: oneshot::Sender<ResponseStart>,
    /// Frees the slot of the request, in `process` mode, once dropped.
    pub permit: Option<crate::server::gate::Permit>,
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
}

/// The `$_SERVER` entries, built on the HTTP thread so the PHP worker only copies them.
///
/// Names are NUL terminated, as `php_register_variable_safe` wants them.
#[derive(Default)]
pub struct ServerVars {
    buf: Vec<u8>,
    entries: Vec<(u32, u32, u32)>,
}

impl ServerVars {
    pub fn with_capacity(entries: usize) -> Self {
        Self {
            buf: Vec::with_capacity(entries * 32),
            entries: Vec::with_capacity(entries),
        }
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

/// The request body, read by PHP through `read_post`.
pub enum RequestBody {
    Empty,
    /// Read whole before PHP started.
    Buffered(Bytes),
    /// What was read before PHP started, then the rest as it comes.
    Streaming {
        buffered: Bytes,
        rest: mpsc::Receiver<Bytes>,
    },
}

impl RequestBody {
    /// Fills `out` with the next bytes of the body, waiting for them if needed. Returns less than
    /// `out.len()` only at the end of the body: PHP takes a short read for the end
    /// (`sapi_read_standard_form_data`).
    pub fn read(&mut self, out: &mut [u8]) -> usize {
        let mut read = 0;

        while read < out.len() {
            match self {
                Self::Empty => break,
                Self::Buffered(buffered) | Self::Streaming { buffered, .. } if !buffered.is_empty() => {
                    let n = (out.len() - read).min(buffered.len());
                    out[read..read + n].copy_from_slice(&buffered.split_to(n));
                    read += n;
                }
                Self::Buffered(_) => *self = Self::Empty,
                Self::Streaming { buffered, rest } => match rest.blocking_recv() {
                    Some(chunk) => *buffered = chunk,
                    None => *self = Self::Empty,
                },
            }
        }

        read
    }
}

#[derive(Debug, Clone)]
pub struct ResponseHead {
    pub status: StatusCode,
    pub headers: Vec<(HeaderName, HeaderValue)>,
}

impl ResponseHead {
    pub fn status(status: StatusCode) -> Self {
        Self {
            status,
            headers: Vec::new(),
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
        rest: mpsc::Receiver<Bytes>,
    },
}

/// Collects the output of PHP and hands it to the HTTP thread.
pub struct ResponseWriter {
    respond: Option<oneshot::Sender<ResponseStart>>,
    stream: Option<mpsc::Sender<Bytes>>,
    head: Option<ResponseHead>,
    buf: BytesMut,
    head_only: bool,
    aborted: bool,
}

impl ResponseWriter {
    pub fn new(respond: oneshot::Sender<ResponseStart>, head_only: bool) -> Self {
        Self {
            respond: Some(respond),
            stream: None,
            head: None,
            buf: BytesMut::new(),
            head_only,
            aborted: false,
        }
    }

    /// Output that belongs to no request (a worker script between two requests): logged.
    pub fn log() -> Self {
        Self {
            respond: None,
            stream: None,
            head: None,
            buf: BytesMut::new(),
            head_only: false,
            aborted: false,
        }
    }

    fn is_open(&self) -> bool {
        self.respond.is_some() || self.stream.is_some()
    }

    pub fn has_head(&self) -> bool {
        self.head.is_some()
    }

    pub fn set_head(&mut self, head: ResponseHead) {
        if self.respond.is_some() {
            self.head = Some(head);
        }
    }

    pub fn write(&mut self, data: &[u8]) {
        if self.aborted || self.head_only {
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
        if self.aborted {
            return;
        }

        if let Some(respond) = self.respond.take() {
            let head = self.head.take().unwrap_or_else(|| ResponseHead::status(StatusCode::OK));
            let (sender, rest) = mpsc::channel(STREAM_CHANNEL_SIZE);
            let first = self.buf.split().freeze();

            match respond.send(ResponseStart::Stream { head, first, rest }) {
                Ok(()) => self.stream = Some(sender),
                Err(_) => self.aborted = true,
            }

            return;
        }

        if self.buf.is_empty() {
            return;
        }

        if let Some(stream) = &self.stream {
            let chunk = self.buf.split().freeze();

            if stream.blocking_send(chunk).is_err() {
                self.aborted = true;
            }
        }
    }

    /// Ends the response: sends it whole if it did not start yet. The output written afterwards is
    /// logged.
    pub fn finish(&mut self) {
        match self.respond.take() {
            Some(respond) => {
                let head = self
                    .head
                    .take()
                    .unwrap_or_else(|| ResponseHead::status(StatusCode::INTERNAL_SERVER_ERROR));
                let _ = respond.send(ResponseStart::Full {
                    head,
                    body: self.buf.split().freeze(),
                });
            }
            None => {
                self.flush();
                self.stream = None;
            }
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
        let (sender, rest) = mpsc::channel(4);
        let mut body = RequestBody::Streaming {
            buffered: Bytes::from_static(b"abc"),
            rest,
        };
        sender.try_send(Bytes::from_static(b"defg")).unwrap();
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
    }

    #[test]
    fn small_response_is_sent_whole() {
        let (respond, receive) = oneshot::channel();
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

        match receive.blocking_recv().unwrap() {
            ResponseStart::Full { head, body } => {
                assert_eq!(head.status, StatusCode::CREATED);
                assert_eq!(body, "hello world");
            }
            ResponseStart::Stream { .. } => panic!("expected a full response"),
        }
    }

    #[test]
    fn large_response_is_streamed() {
        let (respond, receive) = oneshot::channel();
        let mut writer = ResponseWriter::new(respond, false);
        writer.set_head(ResponseHead::status(StatusCode::OK));
        let chunk = vec![b'a'; STREAM_THRESHOLD];

        let reader = std::thread::spawn(move || match receive.blocking_recv().unwrap() {
            ResponseStart::Stream { first, mut rest, .. } => {
                let mut total = first.len();
                while let Some(chunk) = rest.blocking_recv() {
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
        let (respond, receive) = oneshot::channel();
        let mut writer = ResponseWriter::new(respond, true);
        writer.set_head(ResponseHead::status(StatusCode::OK));
        writer.write(b"ignored");
        writer.finish();

        assert!(matches!(receive.blocking_recv().unwrap(), ResponseStart::Full { body, .. } if body.is_empty()));
    }

    #[test]
    fn gone_client_aborts() {
        let (respond, receive) = oneshot::channel();
        drop(receive);
        let mut writer = ResponseWriter::new(respond, false);
        writer.write(b"x");
        writer.flush();

        assert!(writer.aborted);
    }
}
