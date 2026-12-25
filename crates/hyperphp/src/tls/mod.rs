//! HTTPS: the certificates of the `tls://` listeners, from files, from ACME (Let's Encrypt), or
//! signed by the server itself for development.

pub mod acme;

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use parking_lot::RwLock;
use rustls::{
    ServerConfig,
    crypto::aws_lc_rs::sign::any_supported_type,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::{
    config::{Config, site::Site, units::OneOrMany},
    listener::ListenAddr,
    router::{ListenerMatch, Name, parse_domain},
};

/// The ALPN protocol of the TLS-ALPN-01 challenge of ACME (RFC 8737).
pub const ACME_TLS_ALPN: &[u8] = b"acme-tls/1";

/// An entry of `certificate.file`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FileCertificate {
    /// The private key, in PEM.
    pub key: PathBuf,
    /// The certificate then its chain, in PEM: in one file or several.
    pub certificates: OneOrMany<PathBuf>,
}

/// The certificates of the server, by name, for the TLS handshakes.
#[derive(Debug, Default)]
pub struct Certificates {
    /// Exact names, and `*.domain` for the wildcards, with whether the certificate came from a
    /// file: those win over the ones of ACME.
    by_name: RwLock<HashMap<String, (Arc<CertifiedKey>, bool)>>,
    /// The certificate of a client that gives no name, or one no certificate has.
    default: RwLock<Option<Arc<CertifiedKey>>>,
    /// The certificates of the pending TLS-ALPN-01 challenges, by name.
    challenges: RwLock<HashMap<String, Arc<CertifiedKey>>>,
}

impl Certificates {
    /// Serves `key` for `names`, unless a certificate of a file has them and this one does not
    /// come from a file. The first certificate added is the default one.
    pub fn add(&self, names: &[String], key: Arc<CertifiedKey>, file: bool) {
        let mut by_name = self.by_name.write();
        for name in names {
            let name = name.to_ascii_lowercase();
            if !file && by_name.get(&name).is_some_and(|(_, from_file)| *from_file) {
                continue;
            }
            by_name.insert(name, (key.clone(), file));
        }
        let mut default = self.default.write();
        if default.is_none() {
            *default = Some(key);
        }
    }

    pub fn set_challenge(&self, name: &str, key: Option<Arc<CertifiedKey>>) {
        let mut challenges = self.challenges.write();
        match key {
            Some(key) => challenges.insert(name.to_ascii_lowercase(), key),
            None => challenges.remove(&name.to_ascii_lowercase()),
        };
    }

    fn find(&self, name: &str) -> Option<Arc<CertifiedKey>> {
        let by_name = self.by_name.read();
        if let Some((key, _)) = by_name.get(name) {
            return Some(key.clone());
        }
        let (_, parent) = name.split_once('.')?;
        by_name.get(&format!("*.{parent}")).map(|(key, _)| key.clone())
    }
}

impl ResolvesServerCert for Certificates {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let name = hello.server_name().map(str::to_ascii_lowercase);
        let challenge = hello
            .alpn()
            .is_some_and(|mut protocols| protocols.any(|protocol| protocol == ACME_TLS_ALPN));
        if challenge {
            return name.and_then(|name| self.challenges.read().get(&name).cloned());
        }
        name.and_then(|name| self.find(&name))
            .or_else(|| self.default.read().clone())
    }
}

/// The TLS of the `tls://` listeners: their certificates, and ALPN for HTTP/2.
pub struct Tls {
    pub config: Arc<ServerConfig>,
    pub certificates: Arc<Certificates>,
    /// The certificates to get from an authority.
    pub acme: Vec<acme::AcmeConfig>,
}

impl Tls {
    /// Loads the certificates of `config`. Without any, nor ACME, a certificate for `localhost` the
    /// server signs itself.
    pub fn new(config: &Config) -> Result<Self, String> {
        let certificates = Arc::new(Certificates::default());
        let sites = || std::iter::once(&config.site).chain(&config.virtual_hosts);

        // Every file before ACME, which only gets what they do not have.
        let mut loaded = Vec::new();
        for file in sites()
            .filter_map(|site| site.certificate.file.clone())
            .flat_map(OneOrMany::into_vec)
        {
            if loaded.contains(&file) {
                continue;
            }
            let (names, key) = load(&file)?;
            tracing::info!("TLS certificate for {}", names.join(", "));
            certificates.add(&names, key, true);
            loaded.push(file);
        }

        let ports = config.listen.iter().filter_map(|address| match address {
            ListenAddr::Tls(address) => Some(address.port()),
            _ => None,
        });
        let (acme, missing) = acme_certificates(sites(), &ports.collect::<Vec<_>>(), &certificates)?;

        let acme_wanted = config.site.certificate.acme.enabled == Some(true);
        if loaded.is_empty() && acme.is_empty() && acme_wanted && config.virtual_hosts.is_empty() {
            return Err("ACME has no domain to get a certificate for: set `certificate.acme.domains`".into());
        }
        if loaded.is_empty() && acme.is_empty() {
            tracing::warn!("no TLS certificate configured: serving one signed by the server for localhost");
            let names = vec!["localhost".to_owned(), "127.0.0.1".to_owned(), "::1".to_owned()];
            certificates.add(&names, self_signed(&names)?, true);
        } else if !missing.is_empty() {
            tracing::warn!("no TLS certificate for {}", missing.join(", "));
        }

        // The hybrid post-quantum key exchange first (X25519MLKEM768), as the exporters.
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut server = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|err| format!("cannot set up TLS: {err}"))?
            .with_no_client_auth()
            .with_cert_resolver(certificates.clone());
        server.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        if !acme.is_empty() {
            server.alpn_protocols.push(ACME_TLS_ALPN.to_vec());
        }

        Ok(Self {
            config: Arc::new(server),
            certificates,
            acme,
        })
    }
}

/// The certificates the sites get from ACME, one per site, and the domains the TLS listeners, on
/// `ports`, serve without a certificate. `certificates` has the ones of the files.
fn acme_certificates<'a>(
    sites: impl Iterator<Item = &'a Site>,
    ports: &[u16],
    certificates: &Certificates,
) -> Result<(Vec<acme::AcmeConfig>, Vec<String>), String> {
    let mut ordered = Vec::new();
    let mut missing = Vec::new();
    // A domain two sites share, on other listeners, is in one certificate.
    let mut seen = HashSet::new();

    for site in sites {
        let acme = &site.certificate.acme;
        let enabled = acme.enabled == Some(true);
        let mut names = Vec::new();

        if let Some(domains) = acme.options.domains.as_ref().filter(|_| enabled) {
            for domain in domains {
                match parse_domain(domain)? {
                    (Name::Exact(name), ListenerMatch { tls: None, port: None }) if provable(&name) => names.push(name),
                    _ => {
                        return Err(format!(
                            "ACME cannot get a certificate for `{domain}`: only for a whole public domain, as \
                             `www.example.com`, TLS-ALPN-01 cannot prove the others"
                        ));
                    }
                }
            }
        }
        for domain in &site.domains {
            let (name, listener) = parse_domain(domain)?;
            let served = listener.tls != Some(false) && listener.port.is_none_or(|port| ports.contains(&port));
            if !served {
                continue;
            }
            let deduced = enabled && acme.options.domains.is_none();
            match name {
                Name::Exact(name) if deduced && provable(&name) => names.push(name),
                Name::Exact(name) => missing.push(name),
                Name::Under(parent) => missing.push(format!("*.{parent}")),
                Name::Any => {}
            }
        }

        names.retain(|name| certificates.find(name).is_none() && seen.insert(name.clone()));
        if !names.is_empty() {
            ordered.push(acme::AcmeConfig::new(names, &acme.options));
        }
    }

    missing.retain(|name| {
        let below = |other: &String| name.strip_prefix('*').is_some_and(|parent| other.ends_with(parent));
        // `acme.domains` has names of a wildcard: the ones the site needs.
        certificates.find(name).is_none() && !seen.contains(name) && !seen.iter().any(below)
    });
    missing.sort();
    missing.dedup();
    Ok((ordered, missing))
}

/// A public authority can check `name`: neither an address nor a local name.
fn provable(name: &str) -> bool {
    name.contains('.') && !name.starts_with('[') && name.parse::<std::net::IpAddr>().is_err()
}

/// The names and the key of a certificate in files.
fn load(file: &FileCertificate) -> Result<(Vec<String>, Arc<CertifiedKey>), String> {
    let mut chain = Vec::new();
    for path in file.certificates.clone().into_vec() {
        let certificates = CertificateDer::pem_file_iter(&path)
            .map_err(|err| format!("cannot read the certificate {}: {err}", path.display()))?;
        for certificate in certificates {
            chain.push(certificate.map_err(|err| format!("invalid certificate in {}: {err}", path.display()))?);
        }
    }
    let first = chain
        .first()
        .ok_or_else(|| format!("no certificate in {}", certificate_paths(file)))?;
    let names = names(first).map_err(|err| format!("invalid certificate in {}: {err}", certificate_paths(file)))?;
    let key = PrivateKeyDer::from_pem_file(&file.key)
        .map_err(|err| format!("cannot read the private key {}: {err}", file.key.display()))?;
    let key = certified_key(chain, &key).map_err(|err| format!("invalid private key {}: {err}", file.key.display()))?;
    Ok((names, key))
}

fn certificate_paths(file: &FileCertificate) -> String {
    let paths = file.certificates.clone().into_vec();
    paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn certified_key(
    chain: Vec<CertificateDer<'static>>,
    key: &PrivateKeyDer<'_>,
) -> Result<Arc<CertifiedKey>, String> {
    let signing = any_supported_type(key).map_err(|err| err.to_string())?;
    let key = CertifiedKey::new(chain, signing);
    key.keys_match()
        .map_err(|err| format!("the key is not the one of the certificate: {err}"))?;
    Ok(Arc::new(key))
}

/// The DNS names (and addresses) a certificate is for.
pub fn names(certificate: &CertificateDer<'_>) -> Result<Vec<String>, String> {
    let (_, parsed) = x509_parser::parse_x509_certificate(certificate).map_err(|err| err.to_string())?;
    let mut names = Vec::new();
    if let Ok(Some(alternatives)) = parsed.subject_alternative_name() {
        for name in &alternatives.value.general_names {
            match name {
                x509_parser::extensions::GeneralName::DNSName(name) => names.push(name.to_string()),
                x509_parser::extensions::GeneralName::IPAddress(bytes) => match bytes.len() {
                    4 => names.push(std::net::Ipv4Addr::from(<[u8; 4]>::try_from(*bytes).unwrap()).to_string()),
                    16 => names.push(std::net::Ipv6Addr::from(<[u8; 16]>::try_from(*bytes).unwrap()).to_string()),
                    _ => {}
                },
                _ => {}
            }
        }
    }
    if names.is_empty()
        && let Some(common) = parsed.subject().iter_common_name().next()
        && let Ok(common) = common.as_str()
    {
        names.push(common.to_owned());
    }
    Ok(names)
}

/// When a certificate stops being valid, in seconds since the epoch.
pub fn not_after(certificate: &CertificateDer<'_>) -> Result<i64, String> {
    let (_, parsed) = x509_parser::parse_x509_certificate(certificate).map_err(|err| err.to_string())?;
    Ok(parsed.validity().not_after.timestamp())
}

/// A certificate for `names` the server signs itself.
fn self_signed(names: &[String]) -> Result<Arc<CertifiedKey>, String> {
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(|err| err.to_string())?;
    let certificate = rcgen::CertificateParams::new(names.to_vec())
        .and_then(|params| params.self_signed(&key))
        .map_err(|err| err.to_string())?;
    let private = PrivateKeyDer::Pkcs8(key.serialize_der().into());
    certified_key(vec![certificate.der().clone()], &private)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_win_over_acme() {
        let certificates = Certificates::default();
        let file = self_signed(&["a.test".into()]).unwrap();
        let acme = self_signed(&["a.test".into(), "b.test".into()]).unwrap();
        let wildcard = self_signed(&["*.c.test".into()]).unwrap();
        certificates.add(&["a.test".into()], file.clone(), true);
        certificates.add(&["a.test".into(), "b.test".into()], acme.clone(), false);
        certificates.add(&["*.c.test".into()], wildcard.clone(), false);

        assert!(Arc::ptr_eq(&certificates.find("a.test").unwrap(), &file));
        assert!(Arc::ptr_eq(&certificates.find("b.test").unwrap(), &acme));
        assert!(Arc::ptr_eq(&certificates.find("www.c.test").unwrap(), &wildcard));
        assert!(certificates.find("c.test").is_none());
        assert!(Arc::ptr_eq(certificates.default.read().as_ref().unwrap(), &file));
    }

    fn site(yaml: &str) -> Site {
        let host = serde_yaml::from_str(yaml).unwrap();
        let parent = Site {
            certificate: serde_yaml::from_str("acme: {contacts: ['mailto:a@a.test']}").unwrap(),
            ..Site::default()
        };
        Site::virtual_host(host, &parent, &|path| path)
    }

    #[test]
    fn acme_gets_the_domains_of_the_virtual_hosts() {
        let certificates = Certificates::default();
        let names = ["file.test".to_owned(), "*.files.test".to_owned()];
        certificates.add(&names, self_signed(&names).unwrap(), true);

        let sites = [
            site("domains: [A.test, 'tls://www.a.test:443', 'tcp://plain.test', 'c.test:80', ':443', file.test]"),
            site("domains: ['tls://a.test', 'x.files.test', '*.files.test']"),
            site("domains: ['*.wild.test', localhost, '127.0.0.1']"),
            site("domains: ['*.list.test']\ncertificate: {acme: {domains: [b.list.test]}}"),
            site("domains: off.test\ncertificate: {acme: false}"),
        ];
        let (acme, missing) = acme_certificates(sites.iter(), &[443], &certificates).unwrap();

        let domains = acme.iter().map(|acme| acme.domains.clone()).collect::<Vec<_>>();
        assert_eq!(domains, [vec!["a.test", "www.a.test"], vec!["b.list.test"]]);
        assert_eq!(acme[0].contacts, ["mailto:a@a.test"]);
        assert_eq!(missing, ["*.wild.test", "127.0.0.1", "localhost", "off.test"]);
    }

    #[test]
    fn acme_refuses_the_names_it_cannot_prove() {
        for domain in ["'*.a.test'", "localhost", "'tls://a.test'"] {
            let site = site(&format!(
                "domains: a.test\ncertificate: {{acme: {{domains: [{domain}]}}}}"
            ));
            assert!(acme_certificates([&site].into_iter(), &[443], &Certificates::default()).is_err());
        }
    }
}
