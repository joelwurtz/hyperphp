use std::{
    fmt, io,
    net::{SocketAddr, TcpListener},
    os::unix::net::UnixListener,
    path::PathBuf,
    str::FromStr,
};

#[derive(Debug, Clone)]
pub enum ListenAddr {
    Tcp(SocketAddr),
    /// HTTPS: TLS, then HTTP/2 or HTTP/1.1 as ALPN chooses.
    Tls(SocketAddr),
    Unix(PathBuf),
}

impl FromStr for ListenAddr {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if let Some(path) = value.strip_prefix("unix:") {
            // `unix:///run/a.sock` as well.
            return Ok(Self::Unix(PathBuf::from(path.trim_start_matches("//"))));
        }
        let (tls, value) = match value.strip_prefix("tls://").or_else(|| value.strip_prefix("https://")) {
            Some(address) => (true, address),
            None => (
                false,
                value
                    .strip_prefix("tcp://")
                    .or_else(|| value.strip_prefix("http://"))
                    .unwrap_or(value),
            ),
        };

        let value = value
            .strip_prefix(':')
            .map_or_else(|| value.to_string(), |port| format!("0.0.0.0:{port}"));

        let address = value
            .parse()
            .map_err(|err| format!("invalid listen address `{value}`: {err}"))?;
        Ok(if tls { Self::Tls(address) } else { Self::Tcp(address) })
    }
}

impl fmt::Display for ListenAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tcp(addr) => write!(f, "http://{addr}"),
            Self::Tls(addr) => write!(f, "https://{addr}"),
            Self::Unix(path) => write!(f, "unix:{}", path.display()),
        }
    }
}

/// A bound socket. The workers of `process` mode inherit it through `fork`.
pub enum Listener {
    Tcp(TcpListener),
    Tls(TcpListener),
    Unix(UnixListener),
}

/// What a request knows about the socket it came from.
#[derive(Debug, Clone)]
pub struct LocalInfo {
    pub addr: Option<SocketAddr>,
    pub tls: bool,
}

impl Listener {
    pub fn bind(addr: &ListenAddr) -> io::Result<Self> {
        let addr_is_tls = matches!(addr, ListenAddr::Tls(_));
        match addr {
            ListenAddr::Tcp(addr) | ListenAddr::Tls(addr) => {
                let domain = if addr.is_ipv4() {
                    socket2::Domain::IPV4
                } else {
                    socket2::Domain::IPV6
                };
                let socket = socket2::Socket::new(domain, socket2::Type::STREAM, None)?;
                socket.set_reuse_address(true)?;
                socket.set_tcp_nodelay(true)?;
                socket.set_nonblocking(true)?;
                socket.bind(&(*addr).into())?;
                socket.listen(1024)?;

                Ok(match addr_is_tls {
                    true => Self::Tls(socket.into()),
                    false => Self::Tcp(socket.into()),
                })
            }
            ListenAddr::Unix(path) => {
                match std::fs::remove_file(path) {
                    Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
                    _ => {}
                }
                let listener = UnixListener::bind(path)?;
                listener.set_nonblocking(true)?;

                Ok(Self::Unix(listener))
            }
        }
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(match self {
            Self::Tcp(l) => Self::Tcp(l.try_clone()?),
            Self::Tls(l) => Self::Tls(l.try_clone()?),
            Self::Unix(l) => Self::Unix(l.try_clone()?),
        })
    }

    pub fn local_info(&self) -> LocalInfo {
        LocalInfo {
            addr: match self {
                Self::Tcp(l) | Self::Tls(l) => l.local_addr().ok(),
                Self::Unix(_) => None,
            },
            tls: matches!(self, Self::Tls(_)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse() {
        assert!(matches!("127.0.0.1:80".parse(), Ok(ListenAddr::Tcp(a)) if a.port() == 80));
        assert!(matches!(":8080".parse(), Ok(ListenAddr::Tcp(a)) if a.port() == 8080 && a.ip().is_unspecified()));
        assert!(matches!("[::1]:80".parse(), Ok(ListenAddr::Tcp(a)) if a.is_ipv6()));
        assert!(
            matches!("unix:/tmp/a.sock".parse(), Ok(ListenAddr::Unix(p)) if p == std::path::Path::new("/tmp/a.sock"))
        );
        assert!(matches!("tls://127.0.0.1:443".parse(), Ok(ListenAddr::Tls(a)) if a.port() == 443));
        assert!(matches!("https://:8443".parse(), Ok(ListenAddr::Tls(a)) if a.port() == 8443));
        assert!(matches!("tcp://127.0.0.1:80".parse(), Ok(ListenAddr::Tcp(_))));
        assert!(
            matches!("unix:///tmp/a.sock".parse(), Ok(ListenAddr::Unix(p)) if p == std::path::Path::new("/tmp/a.sock"))
        );
        assert!("nope".parse::<ListenAddr>().is_err());
    }
}
