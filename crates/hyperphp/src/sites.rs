//! The sites of the server, from the configuration: the default one, the virtual hosts, and the
//! routes of each.

use std::path::{Path, PathBuf};

use http::{HeaderName, HeaderValue};
use tower::Layer;

use crate::{
    access_log::{AccessLog, AccessLogConfig},
    compress,
    config::{
        Config,
        site::{self, SiteOptions},
    },
    files::StaticFiles,
    pools::PhpPool,
    resolve::Routes,
    router::{Host, Router},
    sendfile::{Sendfile, SendfileConfig},
    server::App,
};

/// What serves the requests of a site, or of a route of it.
pub struct Site {
    /// `None` without a document root: every request gets a 404.
    pub app: Option<App>,
    pub access_log: Option<AccessLog>,
    /// Compress the responses, at these levels.
    pub compress: Option<compress::Levels>,
    pub sendfile: Option<Sendfile>,
    /// Set on the responses.
    pub headers: Vec<(HeaderName, HeaderValue)>,
}

pub type Sites = Router<Site>;

/// The sites of `config`. The PHP requests of each go to its pool, one of `pools`.
pub fn build(config: &Config, pools: &[PhpPool]) -> Result<Sites, String> {
    let mut builder = Builder {
        pools,
        access_logs: Vec::new(),
    };
    let mut sites = Router::new(builder.host(&config.site)?);
    if config.site.routes.iter().any(|(_, options)| options.root.is_none()) {
        return Err("no document root for a route: set `root`".into());
    }
    for host in &config.virtual_hosts {
        let site = builder.host(host).and_then(|site| {
            if host.all_options().any(|options| options.root.is_none()) {
                return Err("no document root: set `root`".into());
            }
            sites.virtual_host(&host.domains, site)
        });
        site.map_err(|err| match host.domains.first() {
            Some(domain) => format!("in the virtual host {domain}: {err}"),
            None => err,
        })?;
    }
    Ok(sites)
}

/// The document root `root`, canonical.
pub fn document_root(root: &Path) -> Result<PathBuf, String> {
    match root.canonicalize() {
        Ok(root) if root.is_dir() => Ok(root),
        Ok(root) => Err(format!("the document root {} is not a directory", root.display())),
        Err(err) => Err(format!("cannot open the document root {}: {err}", root.display())),
    }
}

struct Builder<'a> {
    pools: &'a [PhpPool],
    /// The ones started: the sites with the same configuration share one, with its thread.
    access_logs: Vec<(AccessLogConfig, AccessLog)>,
}

impl Builder<'_> {
    fn host(&mut self, site: &site::Site) -> Result<Host<Site>, String> {
        let mut host = Host::new(self.site(&site.options)?);
        for (path, options) in &site.routes {
            host.route(path, self.site(options)?)?;
        }
        Ok(host)
    }

    fn site(&mut self, options: &SiteOptions) -> Result<Site, String> {
        let root = options.root.as_deref().map(document_root).transpose()?;
        let http = &options.http;
        let compress = (http.compress.enabled == Some(true)).then(|| http.compress.options.0.unwrap_or_default());

        let access_log = match options.access_log.enabled {
            Some(true) => Some(self.access_log(options.access_log.options.0.as_ref())?),
            _ => None,
        };
        let sendfile = match (&root, http.sendfile.enabled) {
            (Some(root), Some(true)) => {
                let mut config = SendfileConfig::default();
                if let Some(header) = &http.sendfile.options.header {
                    config.header.clone_from(header);
                }
                if let Some(roots) = &http.sendfile.options.roots {
                    config.roots.clone_from(roots);
                }
                Some(Sendfile::new(&config, root)?)
            }
            _ => None,
        };
        let headers = options
            .headers
            .iter()
            .map(|(name, value)| {
                let header = HeaderName::try_from(name).map_err(|_| format!("invalid header name `{name}`"))?;
                let value =
                    HeaderValue::try_from(value).map_err(|_| format!("invalid value of the header `{name}`"))?;
                Ok((header, value))
            })
            .collect::<Result<_, String>>()?;

        Ok(Site {
            app: root
                .map(|root| self.app(root, options, compress.is_some()))
                .transpose()?,
            access_log,
            compress,
            sendfile,
            headers,
        })
    }

    fn app(&self, root: PathBuf, options: &SiteOptions, precompressed: bool) -> Result<App, String> {
        let php = options.php.enabled != Some(false);
        let files = StaticFiles::new(&root, precompressed, php);
        // A site without PHP may name no pool: its layer hands every request to the files.
        let name = options.php.options.pool.as_ref();
        let pool = self
            .pools
            .iter()
            .find(|pool| name.is_none_or(|name| pool.name == *name))
            .ok_or("no pool of PHP workers")?;
        let routes = match php {
            true => Routes::new(
                root.clone(),
                options.php.options.index.clone().unwrap_or_default(),
                options.php.options.fallback.clone(),
                pool.worker
                    .as_ref()
                    .map(|worker| (worker.clone(), script_name(worker, &root))),
            ),
            false => Routes::static_files(root),
        };
        let mut layer = pool.layer.with_resolver(routes);
        if let Some(size) = options.http.body_buffer_size {
            layer = layer.body_buffer_size(usize::try_from(size.0).unwrap_or(usize::MAX));
        }
        Ok(layer.layer(files))
    }

    fn access_log(&mut self, config: Option<&AccessLogConfig>) -> Result<AccessLog, String> {
        let config = config
            .cloned()
            .unwrap_or_else(|| AccessLogConfig::from_option("stdout"));
        if let Some((_, log)) = self.access_logs.iter().find(|(c, _)| *c == config) {
            return Ok(log.clone());
        }
        let log = AccessLog::start(&config)?;
        self.access_logs.push((config, log.clone()));
        Ok(log)
    }
}

/// The URL path of the worker script: the one it has in `root`, its name when it is elsewhere.
fn script_name(script: &Path, root: &Path) -> String {
    let relative = script
        .strip_prefix(root)
        .ok()
        .or_else(|| script.file_name().map(Path::new))
        .unwrap_or(script);
    format!("/{}", relative.display())
}
