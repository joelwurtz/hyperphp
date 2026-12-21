//! `X-Sendfile`: PHP answers with the path of a file in a header, the server sends the file, from
//! an HTTP thread, with the ranges and the conditional requests. The PHP worker is free as soon as
//! it answered.

use std::path::{Path, PathBuf};

use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Empty};
use hyperphp_tower::ResponseBody;
use percent_encoding::percent_decode_str;
use serde::Deserialize;
use tower::ServiceExt;
use tower_http::services::ServeFile;

/// The `http.sendfile` section.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SendfileConfig {
    /// The header of the responses with a file: `X-Sendfile` or `X-Accel-Redirect`. PHP gets it in
    /// `X-Sendfile-Type` (`$_SERVER['HTTP_X_SENDFILE_TYPE']`), as Symfony and Laravel read it.
    pub header: String,
    /// The directories the files may come from. Empty: the document root.
    pub roots: Vec<PathBuf>,
}

impl Default for SendfileConfig {
    fn default() -> Self {
        Self {
            header: "X-Sendfile".into(),
            roots: Vec::new(),
        }
    }
}

pub struct Sendfile {
    header: HeaderName,
    value: HeaderValue,
    /// Canonical.
    roots: Vec<PathBuf>,
    document_root: PathBuf,
}

/// What the file needs of the request: the conditional and range headers.
pub struct FileRequest {
    method: Method,
    headers: HeaderMap,
}

impl Sendfile {
    /// `document_root` must be canonical.
    pub fn new(config: &SendfileConfig, document_root: &Path) -> Result<Self, String> {
        let header = HeaderName::try_from(config.header.as_str())
            .map_err(|_| format!("invalid sendfile header `{}`", config.header))?;
        let value = HeaderValue::try_from(config.header.as_str()).expect("a valid header name is a valid value");
        let roots = if config.roots.is_empty() {
            vec![document_root.to_path_buf()]
        } else {
            config
                .roots
                .iter()
                .map(|root| {
                    root.canonicalize()
                        .map_err(|err| format!("cannot open the sendfile root {}: {err}", root.display()))
                })
                .collect::<Result<_, _>>()?
        };
        Ok(Self {
            header,
            value,
            roots,
            document_root: document_root.to_path_buf(),
        })
    }

    /// Tells PHP the server sends the files, and keeps what the file needs of `request`.
    pub fn prepare<B>(&self, request: &mut Request<B>) -> FileRequest {
        request
            .headers_mut()
            .insert(HeaderName::from_static("x-sendfile-type"), self.value.clone());
        let mut headers = HeaderMap::new();
        for name in [
            header::RANGE,
            header::IF_RANGE,
            header::IF_MATCH,
            header::IF_NONE_MATCH,
            header::IF_MODIFIED_SINCE,
            header::IF_UNMODIFIED_SINCE,
        ] {
            for value in request.headers().get_all(&name) {
                headers.append(name.clone(), value.clone());
            }
        }
        FileRequest {
            method: request.method().clone(),
            headers,
        }
    }

    /// The file `response` names, with the headers PHP gave, or `response` when it names none.
    pub async fn respond(&self, mut response: Response<ResponseBody>, request: FileRequest) -> Response<ResponseBody> {
        let Some(value) = response.headers_mut().remove(&self.header) else {
            return response;
        };
        let path = match self.resolve(&value) {
            Ok(path) => path,
            Err(status) => return status_response(status),
        };

        let mut file = Request::new(Empty::<bytes::Bytes>::new());
        *file.method_mut() = if request.method == Method::HEAD {
            Method::HEAD
        } else {
            Method::GET
        };
        *file.headers_mut() = request.headers;
        let served = match ServeFile::new(&path).oneshot(file).await {
            Ok(served) => served,
            Err(never) => match never {},
        };
        if served.status() == StatusCode::NOT_FOUND {
            tracing::warn!("the file {} of {} does not exist", path.display(), self.header);
        }

        let (mut parts, body) = served.into_parts();
        // The headers of PHP, with the ones of the file over them: its length, range, date. The
        // type PHP gave wins.
        let mut headers = std::mem::take(response.headers_mut());
        for name in [header::CONTENT_LENGTH, header::CONTENT_RANGE, header::TRANSFER_ENCODING] {
            headers.remove(name);
        }
        let typed = headers.contains_key(header::CONTENT_TYPE);
        for (name, value) in &parts.headers {
            if !(typed && name == header::CONTENT_TYPE) {
                headers.insert(name, value.clone());
            }
        }
        parts.headers = headers;
        Response::from_parts(parts, body.map_err(Into::into).boxed_unsync())
    }

    /// The file of the header, inside one of the roots.
    fn resolve(&self, value: &HeaderValue) -> Result<PathBuf, StatusCode> {
        let value = value.to_str().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        // `X-Accel-Redirect` is a URI: encoded.
        let decoded = percent_decode_str(value)
            .decode_utf8()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let path = Path::new(decoded.as_ref());
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.document_root.join(path)
        };
        let canonical = match path.canonicalize() {
            Ok(canonical) => canonical,
            Err(_) => {
                tracing::warn!("the file {} of {} does not exist", path.display(), self.header);
                return Err(StatusCode::NOT_FOUND);
            }
        };
        if !self.roots.iter().any(|root| canonical.starts_with(root)) {
            tracing::error!(
                "the file {} of {} is outside of the sendfile roots",
                canonical.display(),
                self.header
            );
            return Err(StatusCode::FORBIDDEN);
        }
        if !canonical.is_file() {
            return Err(StatusCode::NOT_FOUND);
        }
        Ok(canonical)
    }
}

fn status_response(status: StatusCode) -> Response<ResponseBody> {
    let mut response = Response::new(Empty::new().map_err(|never| match never {}).boxed_unsync());
    *response.status_mut() = status;
    response
}
