//! Frames between the master and a worker process, over a unix socket: `[tag: u8][len: u32][len
//! bytes]`.
//!
//! The master only answers the worker: the worker asks for the body as PHP reads it, and sends the
//! response as PHP writes it. Neither side writes while the other one
//! waits to write, so a full socket buffer cannot block both.

use std::{
    ffi::CString,
    io::{self, BufReader, Read, Write},
    os::unix::net::UnixStream,
    time::Duration,
};

use bytes::Bytes;
use http::{HeaderName, HeaderValue, StatusCode};

use hyperphp_sapi::{
    EngineConfig, TraceConfig,
    request::{RequestInfo, ResponseHead, ServerVars, TraceParent},
    worker::{WorkerOptions, WorkerScript},
};

/// A request, its buffered body and whether more body follows.
pub const REQUEST: u8 = 1;
/// Master to worker: the next chunk of the body, empty at its end.
pub const BODY: u8 = 2;
/// Master to worker: the body ended before its end.
pub const BODY_INCOMPLETE: u8 = 3;
/// Worker to master: PHP reads the body.
pub const READ_BODY: u8 = 10;
/// Worker to master: the whole response.
pub const FULL: u8 = 11;
/// Worker to master: the head and the first bytes of a streamed response.
pub const START: u8 = 12;
/// Worker to master: the next bytes of a streamed response.
pub const CHUNK: u8 = 13;
/// Worker to master: the end of a streamed response.
pub const END: u8 = 14;

pub struct Conn {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    frame: Vec<u8>,
}

impl Conn {
    pub fn new(stream: UnixStream) -> io::Result<Self> {
        Ok(Self {
            reader: BufReader::with_capacity(64 * 1024, stream.try_clone()?),
            writer: stream,
            frame: Vec::new(),
        })
    }

    pub fn send(&mut self, tag: u8, parts: &[&[u8]]) -> io::Result<()> {
        let len: usize = parts.iter().map(|p| p.len()).sum();
        let len = u32::try_from(len).map_err(|_| io::Error::other("frame too large"))?;

        self.frame.clear();
        self.frame.push(tag);
        self.frame.extend_from_slice(&len.to_le_bytes());
        for part in parts {
            self.frame.extend_from_slice(part);
        }

        self.writer.write_all(&self.frame)
    }

    /// The next frame. An end of file is an error: the other side is gone.
    pub fn recv(&mut self) -> io::Result<(u8, Vec<u8>)> {
        let mut header = [0; 5];
        self.reader.read_exact(&mut header)?;
        let len = u32::from_le_bytes([header[1], header[2], header[3], header[4]]) as usize;
        let mut payload = vec![0; len];
        self.reader.read_exact(&mut payload)?;

        Ok((header[0], payload))
    }
}

#[derive(Default)]
pub struct Encoder(pub Vec<u8>);

impl Encoder {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }

    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    fn i64(&mut self, v: i64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    fn f64(&mut self, v: f64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    fn bytes(&mut self, v: &[u8]) {
        self.u32(v.len() as u32);
        self.0.extend_from_slice(v);
    }

    fn optional(&mut self, v: Option<&[u8]>) {
        match v {
            Some(v) => {
                self.u8(1);
                self.bytes(v);
            }
            None => self.u8(0),
        }
    }
}

pub struct Decoder<'a>(&'a [u8]);

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid frame")
}

impl<'a> Decoder<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self(data)
    }

    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if self.0.len() < n {
            return Err(invalid());
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        self.take(N)?.try_into().map_err(|_| invalid())
    }

    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn i64(&mut self) -> io::Result<i64> {
        Ok(i64::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn f64(&mut self) -> io::Result<f64> {
        Ok(f64::from_le_bytes(self.array()?))
    }

    fn bytes(&mut self) -> io::Result<&'a [u8]> {
        let len = self.u32()? as usize;
        self.take(len)
    }

    fn cstring(&mut self) -> io::Result<CString> {
        CString::new(self.bytes()?).map_err(|_| invalid())
    }

    fn optional_cstring(&mut self) -> io::Result<Option<CString>> {
        match self.u8()? {
            0 => Ok(None),
            _ => self.cstring().map(Some),
        }
    }

    /// What follows.
    fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.0)
    }
}

/// Writes a whole frame of `tag` with `payload` into `out`.
pub fn frame(out: &mut Vec<u8>, tag: u8, payload: &[u8]) {
    out.clear();
    out.push(tag);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
}

/// The next frame of `io`, from `buf`, which keeps what follows it.
pub async fn read_frame<R: tokio::io::AsyncRead + Unpin>(
    io: &mut R,
    buf: &mut bytes::BytesMut,
) -> io::Result<(u8, Bytes)> {
    use bytes::Buf;
    use tokio::io::AsyncReadExt;

    loop {
        if buf.len() >= 5 {
            let len = u32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
            if buf.len() >= 5 + len {
                let tag = buf[0];
                buf.advance(5);
                return Ok((tag, buf.split_to(len).freeze()));
            }
            buf.reserve(5 + len - buf.len());
        } else {
            buf.reserve(16 * 1024);
        }

        if io.read_buf(buf).await? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
}

pub fn encode_request(e: &mut Encoder, info: &RequestInfo, vars: &ServerVars, body: &[u8], more_body: bool) {
    let (vars_buf, vars_entries) = vars.raw();
    e.0.reserve(512 + vars_buf.len() + body.len());

    e.bytes(info.method.as_bytes());
    e.bytes(info.request_uri.as_bytes());
    e.bytes(info.query_string.as_bytes());
    e.bytes(info.script_filename.as_bytes());
    e.optional(info.content_type.as_ref().map(|c| c.as_bytes()));
    e.i64(info.content_length);
    e.optional(info.cookie.as_ref().map(|c| c.as_bytes()));
    e.optional(info.authorization.as_ref().map(|c| c.as_bytes()));
    e.u32(info.proto_num as u32);
    e.f64(info.request_time);
    e.u8(u8::from(info.head_only));
    e.u64(info.queued_at);
    match &info.trace {
        Some(trace) => {
            e.u8(1);
            e.0.extend_from_slice(&trace.trace_id);
            e.0.extend_from_slice(&trace.span_id);
        }
        None => e.u8(0),
    }

    e.bytes(vars_buf);
    e.u32(vars_entries.len() as u32);
    for &(name, value, len) in vars_entries {
        e.u32(name);
        e.u32(value);
        e.u32(len);
    }

    e.u8(u8::from(more_body));
    e.0.extend_from_slice(body);
}

/// The request, its server variables, the buffered body and whether more body follows.
pub fn decode_request(data: &[u8]) -> io::Result<(RequestInfo, ServerVars, Bytes, bool)> {
    let mut d = Decoder::new(data);

    let info = RequestInfo {
        method: d.cstring()?,
        request_uri: d.cstring()?,
        query_string: d.cstring()?,
        script_filename: d.cstring()?,
        content_type: d.optional_cstring()?,
        content_length: d.i64()?,
        cookie: d.optional_cstring()?,
        authorization: d.optional_cstring()?,
        proto_num: d.u32()? as i32,
        request_time: d.f64()?,
        head_only: d.u8()? != 0,
        queued_at: d.u64()?,
        trace: match d.u8()? {
            0 => None,
            _ => Some(TraceParent {
                trace_id: d.array()?,
                span_id: d.array()?,
            }),
        },
    };

    let vars_buf = d.bytes()?.to_vec();
    let count = d.u32()? as usize;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let entry = (d.u32()?, d.u32()?, d.u32()?);
        let (name, value, len) = (entry.0 as usize, entry.1 as usize, entry.2 as usize);
        if name >= value || value + len > vars_buf.len() || vars_buf[value - 1] != 0 {
            return Err(invalid());
        }
        entries.push(entry);
    }
    let vars = ServerVars::from_raw(vars_buf, entries);

    let more_body = d.u8()? != 0;
    let body = Bytes::copy_from_slice(d.rest());

    Ok((info, vars, body, more_body))
}

/// A head without a queue time.
const NO_QUEUE_TIME: u64 = u64::MAX;

pub fn encode_head(head: &ResponseHead, e: &mut Encoder) {
    e.u16(head.status.as_u16());
    e.u64(head.queue_time.map_or(NO_QUEUE_TIME, |t| {
        u64::try_from(t.as_nanos()).unwrap_or(NO_QUEUE_TIME - 1)
    }));
    e.optional(head.reason.as_deref());
    e.optional(head.route.as_ref().map(String::as_bytes));
    e.u32(head.headers.len() as u32);
    for (name, value) in &head.headers {
        e.bytes(name.as_str().as_bytes());
        e.bytes(value.as_bytes());
    }
}

/// The head, and where the body bytes that follow it start.
pub fn decode_head(data: &[u8]) -> io::Result<(ResponseHead, usize)> {
    let mut d = Decoder::new(data);
    let status = StatusCode::from_u16(d.u16()?).map_err(|_| invalid())?;
    let queue_time = match d.u64()? {
        NO_QUEUE_TIME => None,
        nanos => Some(Duration::from_nanos(nanos)),
    };
    let reason = match d.u8()? {
        0 => None,
        _ => Some(Bytes::copy_from_slice(d.bytes()?)),
    };
    let route = match d.u8()? {
        0 => None,
        _ => Some(String::from_utf8(d.bytes()?.to_vec()).map_err(|_| invalid())?),
    };
    let count = d.u32()? as usize;
    let mut headers = Vec::with_capacity(count.min(256));

    for _ in 0..count {
        let name = HeaderName::from_bytes(d.bytes()?).map_err(|_| invalid())?;
        let value = HeaderValue::from_bytes(d.bytes()?).map_err(|_| invalid())?;
        headers.push((name, value));
    }

    let offset = data.len() - d.rest().len();
    Ok((
        ResponseHead {
            status,
            reason,
            headers,
            queue_time,
            route,
        },
        offset,
    ))
}

/// What the zygote needs from the master: how to start PHP, and what its workers run.
pub struct ZygoteConfig {
    pub engine: EngineConfig,
    pub options: WorkerOptions,
    pub max_requests: u64,
    pub export_logs: bool,
    pub autoscale: Option<hyperphp_sapi::worker::Autoscale>,
}

pub fn encode_zygote_config(config: &ZygoteConfig) -> Vec<u8> {
    let mut e = Encoder::default();
    e.optional(config.engine.php_ini.as_ref().map(|p| p.as_os_str().as_encoded_bytes()));
    e.u8(u8::from(config.engine.no_php_ini));
    e.u32(config.engine.defines.len() as u32);
    for define in &config.engine.defines {
        e.bytes(define.as_bytes());
    }
    match &config.engine.trace {
        Some(trace) => {
            e.u8(1);
            e.u32(trace.functions.len() as u32);
            for function in &trace.functions {
                e.bytes(function.as_bytes());
            }
        }
        None => e.u8(0),
    }
    e.u8(u8::from(config.engine.profile));
    e.u8(u8::from(config.engine.routes));
    match &config.engine.slowlog {
        Some(slowlog) => {
            e.u8(1);
            e.0.extend_from_slice(
                &u64::try_from(slowlog.timeout.as_micros())
                    .unwrap_or(u64::MAX)
                    .to_le_bytes(),
            );
            e.u32(slowlog.max_frames as u32);
        }
        None => e.u8(0),
    }
    match &config.options.script {
        Some(script) => {
            e.u8(1);
            e.bytes(script.path.as_os_str().as_encoded_bytes());
            e.bytes(script.name.as_bytes());
            e.bytes(script.document_root.as_bytes());
        }
        None => e.u8(0),
    }
    e.0.extend_from_slice(&config.max_requests.to_le_bytes());
    e.0.extend_from_slice(&config.options.max_memory.unwrap_or(0).to_le_bytes());
    e.u8(u8::from(config.export_logs));
    match config.autoscale {
        Some(scale) => {
            e.u8(1);
            e.0.extend_from_slice(&(scale.min as u64).to_le_bytes());
            e.0.extend_from_slice(&(scale.max as u64).to_le_bytes());
            e.0.extend_from_slice(&u64::try_from(scale.idle.as_millis()).unwrap_or(u64::MAX).to_le_bytes());
        }
        None => e.u8(0),
    }
    e.0
}

pub fn decode_zygote_config(data: &[u8]) -> io::Result<ZygoteConfig> {
    let path =
        |bytes: &[u8]| std::path::PathBuf::from(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(bytes));
    let string = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).map_err(|_| invalid());
    let mut d = Decoder::new(data);

    let php_ini = match d.u8()? {
        0 => None,
        _ => Some(path(d.bytes()?)),
    };
    let no_php_ini = d.u8()? != 0;
    let defines = (0..d.u32()?)
        .map(|_| string(d.bytes()?))
        .collect::<io::Result<Vec<_>>>()?;
    let trace = match d.u8()? {
        0 => None,
        _ => Some(TraceConfig {
            functions: (0..d.u32()?)
                .map(|_| string(d.bytes()?))
                .collect::<io::Result<Vec<_>>>()?,
        }),
    };
    let profile = d.u8()? != 0;
    let routes = d.u8()? != 0;
    let slowlog = match d.u8()? {
        0 => None,
        _ => Some(hyperphp_sapi::slowlog::SlowlogConfig {
            timeout: std::time::Duration::from_micros(u64::from_le_bytes(d.array()?)),
            max_frames: d.u32()? as usize,
        }),
    };
    let script = match d.u8()? {
        0 => None,
        _ => {
            let path = path(d.bytes()?);
            let name = string(d.bytes()?)?;
            let document_root = string(d.bytes()?)?;
            Some(WorkerScript {
                filename: CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| invalid())?,
                path,
                name,
                document_root,
            })
        }
    };
    let max_requests = u64::from_le_bytes(d.array()?);
    let max_memory = Some(u64::from_le_bytes(d.array()?)).filter(|&max| max > 0);
    let export_logs = d.u8()? != 0;
    let autoscale = match d.u8()? {
        0 => None,
        _ => Some(hyperphp_sapi::worker::Autoscale {
            min: u64::from_le_bytes(d.array()?) as usize,
            max: u64::from_le_bytes(d.array()?) as usize,
            idle: std::time::Duration::from_millis(u64::from_le_bytes(d.array()?)),
        }),
    };

    Ok(ZygoteConfig {
        engine: EngineConfig {
            php_ini,
            no_php_ini,
            defines,
            trace,
            profile,
            routes,
            slowlog,
        },
        options: WorkerOptions { script, max_memory },
        max_requests,
        export_logs,
        autoscale,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests() {
        let info = RequestInfo {
            method: c"POST".to_owned(),
            request_uri: c"/a?b=1".to_owned(),
            query_string: c"b=1".to_owned(),
            script_filename: c"/srv/index.php".to_owned(),
            content_type: Some(c"text/plain".to_owned()),
            content_length: 5,
            cookie: None,
            authorization: Some(c"Basic eDp5".to_owned()),
            proto_num: 1100,
            request_time: 12.5,
            head_only: false,
            queued_at: 42,
            trace: Some(TraceParent {
                trace_id: [1; 16],
                span_id: [2; 8],
            }),
        };
        let mut vars = ServerVars::default();
        vars.push(b"REQUEST_METHOD", b"POST");
        vars.push_header("x-a", b"");

        let mut encoder = Encoder::default();
        encode_request(&mut encoder, &info, &vars, b"hello", true);
        let data = &encoder.0;
        let (decoded, decoded_vars, body, more) = decode_request(data).unwrap();

        assert_eq!(decoded.method, info.method);
        assert_eq!(decoded.request_uri, info.request_uri);
        assert_eq!(decoded.query_string, info.query_string);
        assert_eq!(decoded.script_filename, info.script_filename);
        assert_eq!(decoded.content_type, info.content_type);
        assert_eq!(decoded.content_length, 5);
        assert_eq!(decoded.cookie, None);
        assert_eq!(decoded.authorization, info.authorization);
        assert_eq!(decoded.proto_num, 1100);
        assert_eq!(decoded.request_time, 12.5);
        assert!(!decoded.head_only);
        assert_eq!(decoded.queued_at, 42);
        assert_eq!(decoded.trace, info.trace);
        assert_eq!(decoded_vars.iter().collect::<Vec<_>>(), vars.iter().collect::<Vec<_>>());
        assert_eq!(body, "hello");
        assert!(more);

        assert!(decode_request(&data[..data.len() / 2]).is_err());
    }

    #[test]
    fn heads() {
        let head = ResponseHead {
            status: StatusCode::NOT_FOUND,
            reason: Some(Bytes::from_static(b"Gone Fishing")),
            headers: vec![
                (HeaderName::from_static("x-a"), HeaderValue::from_static("1")),
                (HeaderName::from_static("x-a"), HeaderValue::from_static("2")),
            ],
            queue_time: Some(Duration::from_micros(1500)),
            route: Some("app_products".into()),
        };
        let mut e = Encoder::default();
        encode_head(&head, &mut e);
        e.0.extend_from_slice(b"body");

        let (decoded, offset) = decode_head(&e.0).unwrap();
        assert_eq!(decoded.status, StatusCode::NOT_FOUND);
        assert_eq!(decoded.reason, head.reason);
        assert_eq!(decoded.headers, head.headers);
        assert_eq!(decoded.queue_time, head.queue_time);
        assert_eq!(decoded.route, head.route);
        assert_eq!(&e.0[offset..], b"body");

        let mut e = Encoder::default();
        encode_head(&ResponseHead::status(StatusCode::OK), &mut e);
        assert_eq!(decode_head(&e.0).unwrap().0.queue_time, None);
    }

    #[tokio::test]
    async fn async_frames() {
        let (a, b) = UnixStream::pair().unwrap();
        let mut a = Conn::new(a).unwrap();
        b.set_nonblocking(true).unwrap();
        let mut b = tokio::net::UnixStream::from_std(b).unwrap();
        let mut buf = bytes::BytesMut::new();

        let large = vec![7; 100_000];
        a.send(CHUNK, &[&large]).unwrap();
        a.send(END, &[]).unwrap();

        let (tag, payload) = read_frame(&mut b, &mut buf).await.unwrap();
        assert_eq!((tag, payload.len()), (CHUNK, 100_000));
        assert_eq!(read_frame(&mut b, &mut buf).await.unwrap(), (END, Bytes::new()));

        drop(a);
        assert_eq!(
            read_frame(&mut b, &mut buf).await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn frames() {
        let (a, b) = UnixStream::pair().unwrap();
        let (mut a, mut b) = (Conn::new(a).unwrap(), Conn::new(b).unwrap());

        a.send(CHUNK, &[b"ab", b"cd"]).unwrap();
        a.send(END, &[]).unwrap();

        assert_eq!(b.recv().unwrap(), (CHUNK, b"abcd".to_vec()));
        assert_eq!(b.recv().unwrap(), (END, Vec::new()));

        drop(a);
        assert_eq!(b.recv().unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }
}
