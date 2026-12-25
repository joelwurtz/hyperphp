//! Compresses the responses, as the client accepts it: brotli or gzip.

use std::{
    io::{self, Write},
    pin::Pin,
    task::{Context, Poll, ready},
};

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, Response, StatusCode, Version, header};
use http_body::{Body, Frame, SizeHint};
use http_body_util::BodyExt;
use hyperphp_tower::{BoxError, ResponseBody};
use mime::Mime;

/// The levels of the encoders: the fastest by default. Brotli 1 is still smaller than gzip 6 on
/// JSON; each level above costs requests per second for a few percent of bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Levels {
    /// 0 to 11.
    pub brotli: u32,
    /// 1 to 9.
    pub gzip: u32,
}

impl Default for Levels {
    fn default() -> Self {
        Self { brotli: 1, gzip: 1 }
    }
}

/// Smaller bodies are sent as they are: the headers of the encoding would weigh more.
const MIN_SIZE: u64 = 64;

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum Encoding {
    Br,
    Gzip,
    #[default]
    Identity,
}

impl Encoding {
    /// The encoding the client prefers among the ones of the server, by quality value: brotli
    /// over gzip when they are equal.
    pub fn accepted(method: &Method, headers: &HeaderMap) -> Self {
        if method == Method::HEAD {
            return Self::Identity;
        }
        let mut preferred = (Self::Identity, 0u16);

        for (encoding, quality) in headers
            .get_all(header::ACCEPT_ENCODING)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .filter_map(|value| {
                let mut parts = value.splitn(2, ';');
                let encoding = match parts.next()?.trim() {
                    e if e.eq_ignore_ascii_case("br") => Self::Br,
                    e if e.eq_ignore_ascii_case("gzip") => Self::Gzip,
                    _ => return None,
                };
                let quality = parts.next().map_or(Some(1000), |q| parse_quality(q.trim()))?;
                Some((encoding, quality))
            })
        {
            if quality > preferred.1 || (quality == preferred.1 && quality > 0 && encoding == Self::Br) {
                preferred = (encoding, quality);
            }
        }

        preferred.0
    }

    fn header_value(self) -> HeaderValue {
        HeaderValue::from_static(match self {
            Self::Br => "br",
            Self::Gzip => "gzip",
            Self::Identity => "identity",
        })
    }
}

/// `response`, encoded with `encoding` when its body is worth it.
pub fn encode(response: Response<ResponseBody>, encoding: Encoding, levels: Levels) -> Response<ResponseBody> {
    if encoding == Encoding::Identity || !worth_it(&response) {
        return response;
    }

    let (mut parts, body) = response.into_parts();
    let encoder = match encoding {
        Encoding::Gzip => Encoder::Gzip(Box::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::new(levels.gzip.clamp(1, 9)),
        ))),
        Encoding::Br => Encoder::Br(Box::new(brotli::CompressorWriter::new(
            Vec::new(),
            4096,
            levels.brotli.min(11),
            22,
        ))),
        Encoding::Identity => unreachable!("returned above"),
    };

    parts.headers.insert(header::CONTENT_ENCODING, encoding.header_value());
    parts.headers.remove(header::CONTENT_LENGTH);
    // The ranges of the representation do not apply to the encoded stream.
    parts.headers.remove(header::ACCEPT_RANGES);
    if parts.version >= Version::HTTP_2 {
        parts.headers.remove(header::TRANSFER_ENCODING);
    }
    vary(&mut parts.headers);
    // A strong validator is the one of the representation, the encoded one differs: weaken it.
    if let Some(etag) = parts.headers.get(header::ETAG)
        && let Ok(etag) = etag.to_str()
        && !etag.starts_with("W/")
        && let Ok(weak) = HeaderValue::from_str(&format!("W/{etag}"))
    {
        parts.headers.insert(header::ETAG, weak);
    }

    let body = EncodedBody {
        body,
        encoder: Some(encoder),
        trailers: None,
        done: false,
    };
    Response::from_parts(parts, body.boxed_unsync())
}

/// The response could be encoded: `Vary` says it depends on `Accept-Encoding`, for the caches.
pub fn vary(headers: &mut HeaderMap) {
    let listed = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|v| v.trim().eq_ignore_ascii_case("accept-encoding") || v.trim() == "*");
    if !listed {
        headers.append(header::VARY, HeaderValue::from_static("accept-encoding"));
    }
}

fn worth_it(response: &Response<ResponseBody>) -> bool {
    let status = response.status();
    if status == StatusCode::PARTIAL_CONTENT
        || status == StatusCode::NOT_MODIFIED
        || status == StatusCode::NO_CONTENT
        || status.is_informational()
    {
        return false;
    }
    let headers = response.headers();
    // Already encoded, as a precompressed file or by the application.
    if headers.contains_key(header::CONTENT_ENCODING) {
        return false;
    }
    if response.body().size_hint().exact().is_some_and(|size| size < MIN_SIZE) {
        return false;
    }
    // `Cache-Control: no-transform` forbids it (RFC 9111).
    if headers
        .get_all(header::CACHE_CONTROL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.to_ascii_lowercase().contains("no-transform"))
    {
        return false;
    }
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<Mime>().ok())
        .is_some_and(|mime| compressible(&mime))
}

/// Whether a body of this type is worth compressing: not the media, archives and other formats
/// that already are, whose `Content-Length` and ranges let a player seek.
fn compressible(mime: &Mime) -> bool {
    if let Some(suffix) = mime.suffix() {
        return matches!(suffix.as_str(), "json" | "xml");
    }

    match (mime.type_().as_str(), mime.subtype().as_str()) {
        // Server-sent events reach the client as they come.
        ("text", "event-stream") => false,
        ("text", _) => true,
        // woff and woff2 are compressed already.
        ("font", "woff" | "woff2") => false,
        ("font", _) => true,
        ("image", "svg" | "x-icon" | "vnd.microsoft.icon" | "bmp") => true,
        ("application", subtype) => matches!(
            subtype,
            "json"
                | "xml"
                | "javascript"
                | "x-javascript"
                | "ecmascript"
                | "wasm"
                | "manifest+json"
                | "x-ndjson"
                | "graphql-response+json"
                | "vnd.ms-fontobject"
                | "x-font-ttf"
                | "x-font-truetype"
                | "x-font-opentype"
                | "x-httpd-php"
                | "xhtml"
                | "rtf"
        ),
        _ => false,
    }
}

/// A quality value, in thousandths.
fn parse_quality(value: &str) -> Option<u16> {
    let value = value.strip_prefix("q=").or_else(|| value.strip_prefix("Q="))?;
    let mut chars = value.chars();
    let mut quality = match chars.next()? {
        '0' => 0,
        '1' => 1000,
        _ => return None,
    };

    match chars.next() {
        None => return Some(quality),
        Some('.') => {}
        Some(_) => return None,
    }

    let mut factor = 100;
    for c in chars {
        let digit = c.to_digit(10)? as u16;
        if factor < 1 {
            return None;
        }
        quality += factor * digit;
        factor /= 10;
    }

    (quality <= 1000).then_some(quality)
}

enum Encoder {
    Gzip(Box<flate2::write::GzEncoder<Vec<u8>>>),
    Br(Box<brotli::CompressorWriter<Vec<u8>>>),
}

impl Encoder {
    /// Compresses a chunk and flushes it: what PHP flushed reaches the client.
    fn encode(&mut self, data: &[u8]) -> io::Result<Vec<u8>> {
        match self {
            Self::Gzip(e) => {
                e.write_all(data)?;
                e.flush()?;
                Ok(std::mem::take(e.get_mut()))
            }
            Self::Br(e) => {
                e.write_all(data)?;
                e.flush()?;
                Ok(std::mem::take(e.get_mut()))
            }
        }
    }

    fn finish(self) -> io::Result<Vec<u8>> {
        match self {
            Self::Gzip(e) => (*e).finish(),
            Self::Br(mut e) => {
                e.flush()?;
                Ok(e.into_inner())
            }
        }
    }
}

struct EncodedBody {
    body: ResponseBody,
    encoder: Option<Encoder>,
    trailers: Option<HeaderMap>,
    done: bool,
}

impl Body for EncodedBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = self.get_mut();

        let Some(encoder) = &mut this.encoder else {
            return Poll::Ready(this.trailers.take().map(|t| Ok(Frame::trailers(t))));
        };

        // A whole body (PHP's below 64 KiB) is one chunk: one call, the end of the stream after.
        while let Some(frame) = ready!(Pin::new(&mut this.body).poll_frame(cx)) {
            match frame?.into_data() {
                Ok(data) => {
                    let encoded = encoder.encode(&data)?;
                    if !encoded.is_empty() {
                        return Poll::Ready(Some(Ok(Frame::data(Bytes::from(encoded)))));
                    }
                }
                Err(frame) => {
                    if let Ok(trailers) = frame.into_trailers() {
                        this.trailers = Some(trailers);
                    }
                    break;
                }
            }
        }

        let last = this.encoder.take().expect("an encoder until the end").finish()?;
        this.done = true;

        if last.is_empty() {
            return Poll::Ready(this.trailers.take().map(|t| Ok(Frame::trailers(t))));
        }
        Poll::Ready(Some(Ok(Frame::data(Bytes::from(last)))))
    }

    fn is_end_stream(&self) -> bool {
        self.done && self.trailers.is_none()
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accepted(value: &str) -> Encoding {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT_ENCODING, value.parse().unwrap());
        Encoding::accepted(&Method::GET, &headers)
    }

    #[test]
    fn negotiation() {
        assert_eq!(accepted("gzip, deflate, br, zstd"), Encoding::Br);
        assert_eq!(accepted("gzip"), Encoding::Gzip);
        assert_eq!(accepted("br;q=0.5, gzip"), Encoding::Gzip);
        assert_eq!(accepted("br;q=0, gzip;q=0"), Encoding::Identity);
        assert_eq!(accepted("deflate, zstd"), Encoding::Identity);
        assert_eq!(accepted("identity"), Encoding::Identity);
        assert_eq!(Encoding::accepted(&Method::GET, &HeaderMap::new()), Encoding::Identity);
    }

    #[test]
    fn types() {
        let compressible = |mime: &str| compressible(&mime.parse().unwrap());
        assert!(compressible("text/html; charset=utf-8"));
        assert!(compressible("application/json"));
        assert!(compressible("application/vnd.api+json"));
        assert!(compressible("image/svg+xml"));
        assert!(!compressible("text/event-stream"));
        assert!(!compressible("image/png"));
        assert!(!compressible("video/mp4"));
        assert!(!compressible("application/zip"));
        assert!(!compressible("font/woff2"));
    }

    fn response(body: &'static str, content_type: &str) -> Response<ResponseBody> {
        let mut response = Response::new(
            http_body_util::Full::new(Bytes::from_static(body.as_bytes()))
                .map_err(|never| match never {})
                .boxed_unsync(),
        );
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, content_type.parse().unwrap());
        response
    }

    #[test]
    fn encodes_and_decodes() {
        let text = "hello world, hello world, hello world, hello world, hello world, hello world";
        for encoding in [Encoding::Br, Encoding::Gzip] {
            let encoded = encode(response(text, "text/plain"), encoding, Levels::default());
            assert_eq!(encoded.headers()[header::VARY], "accept-encoding");
            let body = futures_block(encoded.into_body());
            let decoded = match encoding {
                Encoding::Gzip => {
                    let mut out = String::new();
                    io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&body[..]), &mut out).unwrap();
                    out
                }
                _ => {
                    let mut out = String::new();
                    io::Read::read_to_string(&mut brotli::Decompressor::new(&body[..], 4096), &mut out).unwrap();
                    out
                }
            };
            assert_eq!(decoded, text);
        }

        let small = encode(response("tiny", "text/plain"), Encoding::Gzip, Levels::default());
        assert!(!small.headers().contains_key(header::CONTENT_ENCODING));
        let png = encode(response(text, "image/png"), Encoding::Gzip, Levels::default());
        assert!(!png.headers().contains_key(header::CONTENT_ENCODING));
    }

    fn futures_block(body: ResponseBody) -> Bytes {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async { body.collect().await.unwrap().to_bytes() })
    }
}
