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
    Unix(PathBuf),
}

impl FromStr for ListenAddr {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if let Some(path) = value.strip_prefix("unix:") {
            return Ok(Self::Unix(PathBuf::from(path)));
        }

        let value = value
            .strip_prefix(':')
            .map_or_else(|| value.to_string(), |port| format!("0.0.0.0:{port}"));

        value
            .parse()
            .map(Self::Tcp)
            .map_err(|err| format!("invalid listen address `{value}`: {err}"))
    }
}

impl fmt::Display for ListenAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tcp(addr) => write!(f, "http://{addr}"),
            Self::Unix(path) => write!(f, "unix:{}", path.display()),
        }
    }
}

/// A bound socket. The workers of `process` mode inherit it through `fork`.
pub enum Listener {
    Tcp(TcpListener),
    Unix(UnixListener),
}

/// What a request knows about the socket it came from.
#[derive(Debug, Clone)]
pub struct LocalInfo {
    pub addr: Option<SocketAddr>,
}

impl Listener {
    pub fn bind(addr: &ListenAddr) -> io::Result<Self> {
        match addr {
            ListenAddr::Tcp(addr) => {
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

                Ok(Self::Tcp(socket.into()))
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
            Self::Unix(l) => Self::Unix(l.try_clone()?),
        })
    }

    pub fn local_info(&self) -> LocalInfo {
        LocalInfo {
            addr: match self {
                Self::Tcp(l) => l.local_addr().ok(),
                Self::Unix(_) => None,
            },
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
        assert!("nope".parse::<ListenAddr>().is_err());
    }
}
