//! Chooses what serves a request: a virtual host by the domain and the listener, then a route of it
//! by the path. The most specific wins, whatever the order of the configuration.

use std::{borrow::Cow, collections::HashMap};

use percent_encoding::percent_decode_str;

/// The listener a request came to.
#[derive(Debug, Clone, Copy)]
pub struct Local {
    /// `None` for a unix socket.
    pub port: Option<u16>,
    pub tls: bool,
}

/// The listeners of a domain: `tls://example.com:443` only the TLS ones on port 443.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListenerMatch {
    pub tls: Option<bool>,
    pub port: Option<u16>,
}

impl ListenerMatch {
    fn matches(self, local: Local) -> bool {
        // A unix socket is neither `tcp://` nor `tls://`.
        self.tls.is_none_or(|tls| local.port.is_some() && tls == local.tls)
            && self.port.is_none_or(|port| local.port == Some(port))
    }

    fn specificity(self) -> (bool, bool) {
        (self.port.is_some(), self.tls.is_some())
    }
}

/// The names of a domain, in ASCII and lower case.
#[derive(Debug, PartialEq, Eq)]
pub enum Name {
    Exact(String),
    /// The domains under this one, at any depth: `*.example.com`.
    Under(String),
    Any,
}

pub fn parse_domain(value: &str) -> Result<(Name, ListenerMatch), String> {
    let invalid = |reason: &str| format!("invalid domain `{value}`: {reason}");
    let (tls, rest) = if let Some(rest) = value.strip_prefix("tls://") {
        (Some(true), rest)
    } else if let Some(rest) = value.strip_prefix("tcp://") {
        (Some(false), rest)
    } else {
        (None, value)
    };
    let (name, port) = split_port(rest);
    let port = match port {
        Some(port) => Some(port.parse().map_err(|_| invalid("the port is not a number"))?),
        None => None,
    };
    if name.contains(['/', ' ', '@']) {
        return Err(invalid("a host, as `example.com` or `tls://example.com:443`"));
    }

    let ascii = |name: &str| idna::domain_to_ascii(name).map_err(|_| invalid("not a domain name"));
    let name = match name {
        "" if port.is_some() => Name::Any,
        "" => return Err(invalid("it is empty")),
        "*" => Name::Any,
        name if name.starts_with('[') => Name::Exact(name.to_ascii_lowercase()),
        name => match name.strip_prefix("*.") {
            Some(parent) => Name::Under(ascii(parent)?),
            None => Name::Exact(ascii(name)?),
        },
    };
    if matches!(&name, Name::Exact(name) | Name::Under(name) if name.contains('*')) {
        return Err(invalid("a wildcard is the whole first label, as `*.example.com`"));
    }
    Ok((name, ListenerMatch { tls, port }))
}

/// `host` and the port after it. An IPv6 address keeps its brackets.
fn split_port(host: &str) -> (&str, Option<&str>) {
    match host.rsplit_once(':') {
        Some((name, port)) if !port.ends_with(']') => (name, Some(port)),
        _ => (host, None),
    }
}

/// A virtual host: what serves it, and its routes.
#[derive(Debug)]
pub struct Host<S> {
    site: S,
    exact: HashMap<String, S>,
    /// Without their last `/`, the longest first.
    prefixes: Vec<(String, S)>,
}

impl<S> Host<S> {
    pub fn new(site: S) -> Self {
        Self {
            site,
            exact: HashMap::new(),
            prefixes: Vec::new(),
        }
    }

    /// Serves the paths of `path` with `site`.
    pub fn route(&mut self, path: &crate::config::site::PathMatch, site: S) -> Result<(), String> {
        let (path, exact) = match (&path.exact, &path.prefix) {
            (Some(path), None) => (path, true),
            (None, Some(path)) => (path, false),
            _ => return Err("a route has a `path`, with either `exact` or `prefix`".into()),
        };
        if !path.starts_with('/') {
            return Err(format!("the path `{path}` of a route does not start with `/`"));
        }
        let duplicate = if exact {
            self.exact.insert(path.clone(), site).is_some()
        } else {
            let prefix = path.trim_end_matches('/');
            let duplicate = self.prefixes.iter().any(|(p, _)| p == prefix);
            self.prefixes.push((prefix.to_owned(), site));
            self.prefixes.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
            duplicate
        };
        match duplicate {
            true => Err(format!("two routes of the same host have the path `{path}`")),
            false => Ok(()),
        }
    }

    fn find(&self, path: &str) -> &S {
        if self.exact.is_empty() && self.prefixes.is_empty() {
            return &self.site;
        }
        let path = normalize(path);
        if let Some(site) = self.exact.get(path.as_ref()) {
            return site;
        }
        self.prefixes
            .iter()
            .find(|(prefix, _)| {
                path.strip_prefix(prefix.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
            .map_or(&self.site, |(_, site)| site)
    }
}

/// `path` as the files are looked for: decoded, without empty nor `.` segments. Otherwise
/// `//admin` or `/%61dmin` would skip the route of `/admin`.
fn normalize(path: &str) -> Cow<'_, str> {
    if !path.contains('%') && !path.contains("//") && !path.contains("/.") {
        return Cow::Borrowed(path);
    }
    let decoded = percent_decode_str(path).decode_utf8_lossy();
    let mut normalized = String::with_capacity(decoded.len());
    for segment in decoded.split('/').filter(|s| !s.is_empty() && *s != ".") {
        normalized.push('/');
        normalized.push_str(segment);
    }
    if normalized.is_empty() || decoded.ends_with('/') {
        normalized.push('/');
    }
    Cow::Owned(normalized)
}

/// The hosts of some name, the ones of the most specific listener first.
type Listeners = Vec<(ListenerMatch, usize)>;

#[derive(Debug)]
pub struct Router<S> {
    default: Host<S>,
    hosts: Vec<Host<S>>,
    exact: HashMap<String, Listeners>,
    under: HashMap<String, Listeners>,
    any: Listeners,
}

impl<S> Router<S> {
    /// `default` serves the requests no virtual host takes.
    pub fn new(default: Host<S>) -> Self {
        Self {
            default,
            hosts: Vec::new(),
            exact: HashMap::new(),
            under: HashMap::new(),
            any: Vec::new(),
        }
    }

    pub fn virtual_host(&mut self, domains: &[String], host: Host<S>) -> Result<(), String> {
        if domains.is_empty() {
            return Err("a virtual host needs `domains`".into());
        }
        let index = self.hosts.len();
        self.hosts.push(host);
        for domain in domains {
            let (name, listener) = parse_domain(domain)?;
            let listeners = match name {
                Name::Exact(name) => self.exact.entry(name).or_default(),
                Name::Under(name) => self.under.entry(name).or_default(),
                Name::Any => &mut self.any,
            };
            if listeners.iter().any(|(l, _)| *l == listener) {
                return Err(format!("two virtual hosts have the domain `{domain}`"));
            }
            listeners.push((listener, index));
            listeners.sort_by_key(|(l, _)| std::cmp::Reverse(l.specificity()));
        }
        Ok(())
    }

    /// What serves `path` for `host`, as the client gives it, with its port.
    pub fn find(&self, host: Option<&str>, local: Local, path: &str) -> &S {
        self.host(host, local).find(path)
    }

    fn host(&self, host: Option<&str>, local: Local) -> &Host<S> {
        if self.hosts.is_empty() {
            return &self.default;
        }
        let pick = |listeners: &Listeners| {
            let (_, index) = listeners.iter().find(|(l, _)| l.matches(local))?;
            Some(&self.hosts[*index])
        };
        let named = host.and_then(|host| {
            let name = split_port(host).0.trim_end_matches('.').to_ascii_lowercase();
            if let Some(host) = self.exact.get(&name).and_then(pick) {
                return Some(host);
            }
            let mut rest = name.as_str();
            while let Some((_, parent)) = rest.split_once('.') {
                if let Some(host) = self.under.get(parent).and_then(pick) {
                    return Some(host);
                }
                rest = parent;
            }
            None
        });
        named.or_else(|| pick(&self.any)).unwrap_or(&self.default)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::site::PathMatch;

    const HTTP: Local = Local {
        port: Some(80),
        tls: false,
    };
    const HTTPS: Local = Local {
        port: Some(443),
        tls: true,
    };
    const UNIX: Local = Local { port: None, tls: false };

    fn router(hosts: &[(&'static str, &[&str])]) -> Router<&'static str> {
        let mut router = Router::new(Host::new("default"));
        for (name, domains) in hosts {
            let domains = domains.iter().map(|d| d.to_string()).collect::<Vec<_>>();
            router.virtual_host(&domains, Host::new(name)).unwrap();
        }
        router
    }

    #[test]
    fn the_most_specific_domain_wins() {
        let router = router(&[
            ("wildcard", &["*.example.com"]),
            ("deeper", &["*.b.example.com"]),
            ("exact", &["www.example.com", "bücher.test"]),
        ]);
        let find = |host| *router.find(Some(host), HTTP, "/");

        assert_eq!(find("www.example.com"), "exact");
        assert_eq!(find("WWW.Example.com:8080"), "exact");
        assert_eq!(find("www.example.com."), "exact");
        assert_eq!(find("xn--bcher-kva.test"), "exact");
        assert_eq!(find("a.example.com"), "wildcard");
        assert_eq!(find("a.c.example.com"), "wildcard");
        assert_eq!(find("a.b.example.com"), "deeper");
        assert_eq!(find("example.com"), "default");
        assert_eq!(find("notexample.com"), "default");
        assert_eq!(*router.find(None, HTTP, "/"), "default");
    }

    #[test]
    fn a_domain_can_be_the_one_of_a_listener() {
        let router = router(&[
            ("any", &["a.test"]),
            ("tls", &["tls://a.test"]),
            ("port", &["a.test:8081", ":9000"]),
            ("v6", &["[::1]:80"]),
        ]);
        let port = |port| Local {
            port: Some(port),
            tls: false,
        };

        assert_eq!(*router.find(Some("a.test"), HTTP, "/"), "any");
        assert_eq!(*router.find(Some("a.test"), UNIX, "/"), "any");
        assert_eq!(*router.find(Some("a.test"), HTTPS, "/"), "tls");
        assert_eq!(*router.find(Some("a.test"), port(8081), "/"), "port");
        assert_eq!(*router.find(Some("other.test"), port(9000), "/"), "port");
        assert_eq!(*router.find(None, port(9000), "/"), "port");
        assert_eq!(*router.find(Some("[::1]:80"), HTTP, "/"), "v6");
        assert_eq!(*router.find(Some("other.test"), HTTP, "/"), "default");
    }

    #[test]
    fn refuses_wrong_domains() {
        for domain in ["", "a.*.test", "https://a.test", "a.test/b", "a.test:http"] {
            assert!(parse_domain(domain).is_err(), "{domain}");
        }
        let mut router = router(&[("a", &["a.test"])]);
        assert!(router.virtual_host(&["A.test".into()], Host::new("b")).is_err());
        assert!(router.virtual_host(&[], Host::new("b")).is_err());
    }

    fn exact(path: &str) -> PathMatch {
        PathMatch {
            exact: Some(path.into()),
            prefix: None,
        }
    }

    fn prefix(path: &str) -> PathMatch {
        PathMatch {
            exact: None,
            prefix: Some(path.into()),
        }
    }

    #[test]
    fn the_most_specific_path_wins() {
        let mut host = Host::new("site");
        host.route(&prefix("/api"), "api").unwrap();
        host.route(&prefix("/api/v2/"), "v2").unwrap();
        host.route(&exact("/api/v2/health"), "health").unwrap();

        assert_eq!(*host.find("/"), "site");
        assert_eq!(*host.find("/api"), "api");
        assert_eq!(*host.find("/api/users"), "api");
        assert_eq!(*host.find("/apiary"), "site");
        assert_eq!(*host.find("/api/v2"), "v2");
        assert_eq!(*host.find("/api/v2/health"), "health");
        assert_eq!(*host.find("/api/v2/health/"), "v2");

        assert!(host.route(&prefix("/api/"), "again").is_err());
        assert!(host.route(&prefix("api"), "relative").is_err());
        assert!(host.route(&PathMatch::default(), "none").is_err());
    }

    #[test]
    fn another_spelling_of_a_path_has_the_same_route() {
        let mut host = Host::new("site");
        host.route(&prefix("/admin"), "admin").unwrap();

        for path in ["//admin", "/./admin/x", "/%61dmin", "/admin%2Fx", "/admin//x"] {
            assert_eq!(*host.find(path), "admin", "{path}");
        }
    }
}
