//! The client behind a trusted proxy: its address, scheme and host, from `Forwarded` or the
//! `X-Forwarded-*` headers the proxy adds.

use std::net::IpAddr;

use schemars::JsonSchema;
use serde::Deserialize;

/// The `trusted_proxies` section.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct TrustedProxiesConfig {
    /// Addresses or networks of the proxies, as `10.0.0.0/8`. Empty: the loopback and private
    /// networks.
    pub ips: Vec<String>,
    pub forwarded: bool,
    pub x_forwarded_for: bool,
    pub x_forwarded_proto: bool,
    pub x_forwarded_host: bool,
}

impl Default for TrustedProxiesConfig {
    fn default() -> Self {
        Self {
            ips: Vec::new(),
            forwarded: true,
            x_forwarded_for: true,
            x_forwarded_proto: true,
            x_forwarded_host: false,
        }
    }
}

/// What a trusted proxy says about the client of a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forwarded {
    pub ip: IpAddr,
    /// The scheme the client used, when the proxy gives it.
    pub https: Option<bool>,
    /// The host the client asked for, with its port, when the proxy gives it and it is trusted.
    pub host: Option<String>,
    pub port: Option<u16>,
}

/// The proxies trusted when the configuration lists none: the loopback and private networks.
const LOCAL_NETWORKS: &[&str] = &[
    "127.0.0.0/8",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "::1/128",
    "fd00::/8",
];

#[derive(Debug, Clone)]
pub struct TrustedProxies(trusted_proxies::Config);

impl TrustedProxies {
    pub fn new(config: &TrustedProxiesConfig) -> Result<Self, String> {
        let mut trusted = trusted_proxies::Config::new();
        let ips = if config.ips.is_empty() {
            LOCAL_NETWORKS.iter().map(|&ip| ip.to_owned()).collect()
        } else {
            config.ips.clone()
        };
        for ip in &ips {
            trusted
                .add_trusted_ip(ip)
                .map_err(|err| format!("invalid trusted proxy `{ip}`: {err}"))?;
        }
        if config.forwarded {
            trusted.trust_forwarded();
        }
        if config.x_forwarded_for {
            trusted.trust_x_forwarded_for();
        }
        if config.x_forwarded_proto {
            trusted.trust_x_forwarded_proto();
        }
        if config.x_forwarded_host {
            trusted.trust_x_forwarded_host();
        }
        Ok(Self(trusted))
    }

    /// The client of a request that came from `peer`, when `peer` is a trusted proxy.
    pub fn forwarded<B>(&self, peer: IpAddr, request: &http::Request<B>) -> Option<Forwarded> {
        if !self.0.is_ip_trusted(&peer) {
            return None;
        }
        let trusted = trusted_proxies::Trusted::from(peer, request, &self.0);
        let host = trusted.host_with_port().filter(|&host| Some(host) != own_host(request));

        Some(Forwarded {
            ip: trusted.ip(),
            https: trusted.scheme().map(|scheme| scheme.eq_ignore_ascii_case("https")),
            port: host.and_then(|_| trusted.port()),
            host: host.map(str::to_owned),
        })
    }
}

/// The host of the request itself: `Host`, or the authority of HTTP/2.
pub fn own_host<B>(request: &http::Request<B>) -> Option<&str> {
    request
        .headers()
        .get(http::header::HOST)
        .and_then(|host| host.to_str().ok())
        .or_else(|| request.uri().authority().map(|a| a.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(headers: &[(&str, &str)]) -> http::Request<()> {
        let mut request = http::Request::builder().uri("/").header("host", "internal:8080");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        request.body(()).unwrap()
    }

    fn proxies(ips: &[&str], host: bool) -> TrustedProxies {
        TrustedProxies::new(&TrustedProxiesConfig {
            ips: ips.iter().map(|ip| ip.to_string()).collect(),
            x_forwarded_host: host,
            ..TrustedProxiesConfig::default()
        })
        .unwrap()
    }

    #[test]
    fn trusts_only_the_proxies() {
        let proxies = proxies(&["192.0.2.10"], false);
        let request = parts(&[("x-forwarded-for", "203.0.113.7"), ("x-forwarded-proto", "https")]);

        assert_eq!(proxies.forwarded("198.51.100.1".parse().unwrap(), &request), None);

        let forwarded = proxies.forwarded("192.0.2.10".parse().unwrap(), &request).unwrap();
        assert_eq!(forwarded.ip, "203.0.113.7".parse::<IpAddr>().unwrap());
        assert_eq!(forwarded.https, Some(true));
        assert_eq!(forwarded.host, None, "X-Forwarded-Host is not trusted by default");
    }

    #[test]
    fn skips_the_trusted_hops() {
        let proxies = proxies(&[], false);
        let request = parts(&[("x-forwarded-for", "203.0.113.7, 10.1.2.3")]);

        let forwarded = proxies.forwarded("127.0.0.1".parse().unwrap(), &request).unwrap();
        assert_eq!(forwarded.ip, "203.0.113.7".parse::<IpAddr>().unwrap());
        assert_eq!(forwarded.https, None);
    }

    #[test]
    fn reads_forwarded_and_the_host() {
        let proxies = proxies(&["127.0.0.1"], true);
        let request = parts(&[("forwarded", "for=203.0.113.7;proto=https;host=example.com:8443")]);

        let forwarded = proxies.forwarded("127.0.0.1".parse().unwrap(), &request).unwrap();
        assert_eq!(forwarded.ip, "203.0.113.7".parse::<IpAddr>().unwrap());
        assert_eq!(forwarded.https, Some(true));
        assert_eq!(forwarded.host.as_deref(), Some("example.com:8443"));
        assert_eq!(forwarded.port, Some(8443));
    }
}
