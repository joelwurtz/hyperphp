use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
};

use http::request::Parts;

/// The PHP script that serves a request, and what `$_SERVER` says about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhpScript {
    /// The file PHP runs (`SCRIPT_FILENAME`).
    pub filename: PathBuf,
    /// The URL path of the script (`SCRIPT_NAME`), as `/index.php`.
    pub name: String,
    /// What follows the script in the URL path (`PATH_INFO`): for `/index.php/a/b`, `/a/b`.
    pub path_info: String,
    /// `DOCUMENT_ROOT`.
    pub document_root: PathBuf,
    /// The address of the client (`REMOTE_ADDR`, and `REMOTE_PORT` unless it is 0: unknown).
    pub remote_addr: Option<SocketAddr>,
    /// The address the request came to (`SERVER_ADDR`, `SERVER_PORT`).
    pub local_addr: Option<SocketAddr>,
    /// The request came over TLS (`HTTPS`, `REQUEST_SCHEME`).
    pub https: bool,
    /// More `$_SERVER` entries, after the others: they win over them.
    pub server_vars: Vec<(String, String)>,
}

impl PhpScript {
    /// `filename`, at the URL path `name`, in `document_root`.
    pub fn new(document_root: impl Into<PathBuf>, filename: impl Into<PathBuf>, name: impl Into<String>) -> Self {
        Self {
            filename: filename.into(),
            name: name.into(),
            path_info: String::new(),
            document_root: document_root.into(),
            remote_addr: None,
            local_addr: None,
            https: false,
            server_vars: Vec::new(),
        }
    }

    pub fn with_path_info(mut self, path_info: impl Into<String>) -> Self {
        self.path_info = path_info.into();
        self
    }

    pub fn with_remote_addr(mut self, addr: SocketAddr) -> Self {
        self.remote_addr = Some(addr);
        self
    }

    pub fn with_local_addr(mut self, addr: SocketAddr) -> Self {
        self.local_addr = Some(addr);
        self
    }

    pub fn with_https(mut self, https: bool) -> Self {
        self.https = https;
        self
    }

    /// Adds a `$_SERVER` entry.
    pub fn with_server_var(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.server_vars.push((name.into(), value.into()));
        self
    }
}

/// Chooses the PHP script of a request: `None` when PHP does not serve it, and the request goes to
/// the next service.
///
/// Called for every request, on the task that serves it: keep it quick. A closure
/// `Fn(&Parts) -> Option<PhpScript>` is one.
pub trait ResolveScript {
    fn resolve(&self, request: &Parts) -> Option<PhpScript>;
}

impl<F> ResolveScript for F
where
    F: Fn(&Parts) -> Option<PhpScript>,
{
    fn resolve(&self, request: &Parts) -> Option<PhpScript> {
        self(request)
    }
}

/// Every request goes to one script, as with the front controller of Symfony or Laravel.
///
/// With [`with_static_files`](Self::with_static_files), the files of the document root go to the
/// next service instead, as nginx's `try_files $uri /index.php`.
#[derive(Debug, Clone)]
pub struct FrontController {
    script: PhpScript,
    static_files: bool,
}

impl FrontController {
    /// `script` in `document_root`, as `index.php`.
    pub fn new(document_root: impl Into<PathBuf>, script: impl AsRef<Path>) -> Self {
        let document_root = document_root.into();
        let filename = document_root.join(script.as_ref());
        let name = format!("/{}", script.as_ref().display()).replace("//", "/");

        Self {
            script: PhpScript::new(document_root, filename, name),
            static_files: false,
        }
    }

    /// A request for a file of the document root, other than a PHP script, goes to the next
    /// service: the static files.
    pub fn with_static_files(mut self) -> Self {
        self.static_files = true;
        self
    }

    fn is_static_file(&self, path: &str) -> bool {
        let Ok(path) = percent_encoding::percent_decode_str(path).decode_utf8() else {
            return false;
        };
        let mut file = self.script.document_root.clone();
        for segment in path.split('/') {
            match segment {
                "" | "." => {}
                // Outside of the document root: not a file of it.
                ".." => return false,
                s if s.contains('\0') || s.contains('\\') => return false,
                s => file.push(s),
            }
        }
        file.extension().is_none_or(|extension| extension != "php") && file.is_file()
    }

    /// The script every request gets: add the server variables there.
    pub fn script_mut(&mut self) -> &mut PhpScript {
        &mut self.script
    }
}

impl ResolveScript for FrontController {
    fn resolve(&self, request: &Parts) -> Option<PhpScript> {
        if self.static_files && self.is_static_file(request.uri.path()) {
            return None;
        }
        Some(self.script.clone())
    }
}
