use std::path::Path;

use http::{HeaderValue, Method, Request, Response, StatusCode, header};

use super::body::ResponseBody;

pub async fn serve<B>(request: &Request<B>, path: &Path) -> Response<ResponseBody> {
    if request.method() != Method::GET && request.method() != Method::HEAD {
        let mut response = super::status(StatusCode::METHOD_NOT_ALLOWED);
        response
            .headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
        return response;
    }

    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return super::status(StatusCode::NOT_FOUND),
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            return super::status(StatusCode::FORBIDDEN);
        }
        Err(err) => {
            tracing::error!("cannot open {}: {err}", path.display());
            return super::status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };

    let metadata = match file.metadata().await {
        Ok(metadata) => metadata,
        Err(err) => {
            tracing::error!("cannot read the metadata of {}: {err}", path.display());
            return super::status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };

    let modified = metadata.modified().ok();

    if let (Some(modified), Some(since)) = (
        modified,
        request
            .headers()
            .get(header::IF_MODIFIED_SINCE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| httpdate::parse_http_date(v).ok()),
    ) && httpdate::HttpDate::from(modified) <= httpdate::HttpDate::from(since)
    {
        return super::status(StatusCode::NOT_MODIFIED);
    }

    let mut response = Response::new(if request.method() == Method::HEAD {
        ResponseBody::empty()
    } else {
        ResponseBody::file(file, metadata.len())
    });
    let headers = response.headers_mut();

    let mime = mime_guess::from_path(path).first_or_octet_stream();
    if let Ok(value) = HeaderValue::from_str(mime.as_ref()) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    if request.method() == Method::HEAD {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(metadata.len()));
    }
    if let Some(modified) = modified
        && let Ok(value) = HeaderValue::from_str(&httpdate::fmt_http_date(modified))
    {
        headers.insert(header::LAST_MODIFIED, value);
    }

    response
}
