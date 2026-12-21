//! HTTPS: the certificates of the `tls://` listeners, from files, from ACME (Let's Encrypt), or
//! signed by the server itself for development.

pub mod acme;

use std::{collections::HashMap, path::PathBuf, sync::Arc};

use parking_lot::RwLock;
use rustls::{
    ServerConfig,
    crypto::aws_lc_rs::sign::any_supported_type,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
};
use serde::Deserialize;

/// The ALPN protocol of the TLS-ALPN-01 challenge of ACME (RFC 8737).
pub const ACME_TLS_ALPN: &[u8] = b"acme-tls/1";

/// The `tls` section.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TlsConfig {
    pub certificate: CertificateConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CertificateConfig {
    /// Certificates in files, one per entry: each serves the names it has.
    pub file: Option<crate::config::units::OneOrMany<FileCertificate>>,
    /// Certificates from an ACME authority, for the names of `domains`.
    pub acme: Option<acme::AcmeConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileCertificate {
    /// The private key, in PEM.
    pub key: PathBuf,
    /// The certificate then its chain, in PEM: in one file or several.
    pub certificates: crate::config::units::OneOrMany<PathBuf>,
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
}

impl Tls {
    /// Loads the certificates of `config`. Without any, nor ACME, a certificate for `localhost` the
    /// server signs itself.
    pub fn new(config: &TlsConfig) -> Result<Self, String> {
        let certificates = Arc::new(Certificates::default());

        for file in config
            .certificate
            .file
            .clone()
            .map(|f| f.into_vec())
            .unwrap_or_default()
        {
            let (names, key) = load(&file)?;
            tracing::info!("TLS certificate for {}", names.join(", "));
            certificates.add(&names, key, true);
        }

        let acme = config.certificate.acme.is_some();
        if config.certificate.file.is_none() && !acme {
            tracing::warn!("no TLS certificate configured: serving one signed by the server for localhost");
            let names = vec!["localhost".to_owned(), "127.0.0.1".to_owned(), "::1".to_owned()];
            certificates.add(&names, self_signed(&names)?, true);
        }

        // The hybrid post-quantum key exchange first (X25519MLKEM768), as the exporters.
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut server = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|err| format!("cannot set up TLS: {err}"))?
            .with_no_client_auth()
            .with_cert_resolver(certificates.clone());
        server.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        if acme {
            server.alpn_protocols.push(ACME_TLS_ALPN.to_vec());
        }

        Ok(Self {
            config: Arc::new(server),
            certificates,
        })
    }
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
}
