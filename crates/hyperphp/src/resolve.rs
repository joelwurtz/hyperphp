//! Maps the path of a request to a PHP script or a static file of the document root, as nginx
//! does in front of php-fpm.

use std::path::PathBuf;

use http::request::Parts;
use hyperphp_tower::{PhpScript, ResolveScript};
use percent_encoding::percent_decode_str;

use crate::server::ConnInfo;

/// The PHP script of a request: the one of its path, or the worker script.
pub struct Routes {
    /// `None`: PHP serves nothing.
    resolver: Option<Resolver>,
    root: PathBuf,
    /// The worker script, filename and URL path, in worker mode: every request that is not a
    /// static file goes to it.
    worker: Option<(PathBuf, String)>,
}

impl Routes {
    /// `root` must be canonical.
    pub fn new(root: PathBuf, index: String, fallback: Option<String>, worker: Option<(PathBuf, String)>) -> Self {
        Self {
            resolver: Some(Resolver::new(root.clone(), index, fallback)),
            root,
            worker,
        }
    }

    /// No PHP: every request goes to the static files.
    pub fn static_files(root: PathBuf) -> Self {
        Self {
            resolver: None,
            root,
            worker: None,
        }
    }
}

impl ResolveScript for Routes {
    fn resolve(&self, request: &Parts) -> Option<PhpScript> {
        let target = self.resolver.as_ref()?.resolve(request.uri.path());

        let script = match (target, &self.worker) {
            (Target::Php(_) | Target::NotFound, Some((filename, name))) => Script {
                filename: filename.clone(),
                name: name.clone(),
                path_info: String::new(),
            },
            (Target::Php(script), None) => script,
            _ => return None,
        };

        let mut php = PhpScript::new(self.root.clone(), script.filename, script.name).with_path_info(script.path_info);
        if let Some(conn) = request.extensions.get::<ConnInfo>() {
            php.remote_addr = conn.client();
            php.local_addr = conn.local;
            php.https = conn.https();
            if let Some(forwarded) = &conn.forwarded {
                // The port the client came to, as the scheme or the host of the proxy gives it.
                let port = forwarded.port.or(match forwarded.https {
                    Some(true) => Some(443),
                    Some(false) => Some(80),
                    None => None,
                });
                if let Some(port) = port {
                    php = php.with_server_var("SERVER_PORT", port.to_string());
                }
                if let Some(host) = &forwarded.host {
                    let name = host.rsplit_once(':').filter(|(_, p)| p.parse::<u16>().is_ok());
                    php = php
                        .with_server_var("SERVER_NAME", name.map_or(host.as_str(), |(name, _)| name))
                        .with_server_var("HTTP_HOST", host.clone());
                }
            }
        }
        Some(php)
    }
}

/// The path leaves the document root, or has a byte no file name has.
pub fn is_forbidden(path: &str) -> bool {
    percent_decode_str(path).decode_utf8().is_ok_and(|decoded| {
        decoded
            .split('/')
            .any(|segment| segment == ".." || segment.contains('\0') || segment.contains('\\'))
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum Target {
    Php(Script),
    Static(PathBuf),
    NotFound,
    Forbidden,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Script {
    pub filename: PathBuf,
    /// URL path of the script.
    pub name: String,
    /// What follows the script in the URL path, for `/index.php/a/b`: `/a/b`.
    pub path_info: String,
}

pub struct Resolver {
    root: PathBuf,
    index: String,
    fallback: Option<String>,
}

impl Resolver {
    /// `root` must be canonical.
    pub fn new(root: PathBuf, index: String, fallback: Option<String>) -> Self {
        Self {
            root,
            index,
            fallback: fallback
                .filter(|f| !f.is_empty())
                .map(|f| f.trim_start_matches('/').to_string()),
        }
    }

    pub fn resolve(&self, path: &str) -> Target {
        let Ok(decoded) = percent_decode_str(path).decode_utf8() else {
            return Target::NotFound;
        };

        let mut segments = Vec::new();
        for segment in decoded.split('/') {
            match segment {
                "" | "." => {}
                ".." => return Target::Forbidden,
                s if s.contains('\0') || s.contains('\\') => return Target::Forbidden,
                s => segments.push(s),
            }
        }

        let mut filename = self.root.clone();
        let mut name = String::with_capacity(decoded.len());

        for (index, segment) in segments.iter().enumerate() {
            filename.push(segment);
            name.push('/');
            name.push_str(segment);

            // `/index.php/a/b` runs `index.php` with `/a/b` as path info.
            if segment.ends_with(".php") && filename.is_file() {
                let path_info = if index + 1 < segments.len() {
                    let mut path_info = String::new();
                    for segment in &segments[index + 1..] {
                        path_info.push('/');
                        path_info.push_str(segment);
                    }
                    if decoded.ends_with('/') {
                        path_info.push('/');
                    }
                    path_info
                } else {
                    String::new()
                };

                return Target::Php(Script {
                    filename,
                    name,
                    path_info,
                });
            }
        }

        if filename.is_dir() {
            let index = filename.join(&self.index);

            if index.is_file() {
                name.push('/');
                name.push_str(&self.index);

                return Target::Php(Script {
                    filename: index,
                    name,
                    path_info: String::new(),
                });
            }
        } else if filename.is_file() {
            return Target::Static(filename);
        }

        match &self.fallback {
            Some(fallback) => {
                let filename = self.root.join(fallback);

                if filename.is_file() {
                    Target::Php(Script {
                        filename,
                        name: format!("/{fallback}"),
                        path_info: String::new(),
                    })
                } else {
                    Target::NotFound
                }
            }
            None => Target::NotFound,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/root")
            .canonicalize()
            .unwrap()
    }

    fn resolver(fallback: Option<&str>) -> Resolver {
        Resolver::new(root(), "index.php".into(), fallback.map(String::from))
    }

    fn php(file: &str, name: &str, path_info: &str) -> Target {
        Target::Php(Script {
            filename: root().join(file),
            name: name.into(),
            path_info: path_info.into(),
        })
    }

    #[test]
    fn scripts() {
        let resolver = resolver(Some("index.php"));

        assert_eq!(resolver.resolve("/"), php("index.php", "/index.php", ""));
        assert_eq!(resolver.resolve("/info.php"), php("info.php", "/info.php", ""));
        assert_eq!(resolver.resolve("/info.php/a/b"), php("info.php", "/info.php", "/a/b"));
        assert_eq!(resolver.resolve("/info.php/a/"), php("info.php", "/info.php", "/a/"));
        assert_eq!(resolver.resolve("/sub/"), php("sub/index.php", "/sub/index.php", ""));
        assert_eq!(resolver.resolve("/sub"), php("sub/index.php", "/sub/index.php", ""));
        assert_eq!(resolver.resolve("/%69nfo.php"), php("info.php", "/info.php", ""));
    }

    #[test]
    fn static_files() {
        let resolver = resolver(Some("index.php"));

        assert_eq!(
            resolver.resolve("/static.txt"),
            Target::Static(root().join("static.txt"))
        );
        assert_eq!(
            resolver.resolve("//static.txt"),
            Target::Static(root().join("static.txt"))
        );
    }

    #[test]
    fn fallback() {
        assert_eq!(
            resolver(Some("index.php")).resolve("/no/such/page"),
            php("index.php", "/index.php", "")
        );
        assert_eq!(
            resolver(Some("/index.php")).resolve("/missing.php"),
            php("index.php", "/index.php", "")
        );
        assert_eq!(resolver(None).resolve("/no/such/page"), Target::NotFound);
        assert_eq!(resolver(Some("")).resolve("/no/such/page"), Target::NotFound);
        assert_eq!(resolver(Some("missing.php")).resolve("/no/such/page"), Target::NotFound);
    }

    #[test]
    fn escapes_are_forbidden() {
        let resolver = resolver(Some("index.php"));

        assert_eq!(resolver.resolve("/../etc/passwd"), Target::Forbidden);
        assert_eq!(resolver.resolve("/sub/%2e%2e/%2e%2e/etc/passwd"), Target::Forbidden);
        assert_eq!(resolver.resolve("/a%00.php"), Target::Forbidden);
        assert_eq!(resolver.resolve("/sub%5c..%5cinfo.php"), Target::Forbidden);
    }
}
