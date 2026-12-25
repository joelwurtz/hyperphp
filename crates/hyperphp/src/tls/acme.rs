//! Certificates from an ACME authority (RFC 8555), as Let's Encrypt, with the TLS-ALPN-01
//! challenge (RFC 8737): the authority connects to the `tls://` listener on port 443 of each name,
//! which answers with the certificate of the challenge. No other port, no file of the document
//! root.
//!
//! A thread of its own gets the certificates, keeps them in `storage`, and renews each 30 days before
//! it ends. The server serves the ones of the storage at once when it has them.

use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use aws_lc_rs::{
    digest::{SHA256, digest},
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _},
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Certificates;
use crate::config::site::AcmeOptions;

pub const LETS_ENCRYPT: &str = "https://acme-v02.api.letsencrypt.org/directory";

/// Renew this long before the certificate ends.
const RENEW_BEFORE: Duration = Duration::from_secs(30 * 24 * 3600);
/// How often the thread checks the certificate.
const CHECK_EVERY: Duration = Duration::from_secs(12 * 3600);
const FIRST_RETRY: Duration = Duration::from_secs(30);

/// A certificate to get.
#[derive(Debug, Clone)]
pub struct AcmeConfig {
    /// The names of the certificate.
    pub domains: Vec<String>,
    pub contacts: Vec<String>,
    pub directory_url: String,
    pub storage: PathBuf,
    pub ca: Option<PathBuf>,
}

impl AcmeConfig {
    pub fn new(domains: Vec<String>, options: &AcmeOptions) -> Self {
        Self {
            domains,
            contacts: options.contacts.clone().unwrap_or_default(),
            directory_url: options.directory_url.clone().unwrap_or_else(|| LETS_ENCRYPT.into()),
            storage: options
                .storage
                .clone()
                .unwrap_or_else(|| "/var/lib/hyperphp/acme".into()),
            ca: options.ca.clone(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AcmeError {
    #[error("{0}")]
    Http(#[from] reqwest::Error),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Other(String),
}

impl From<String> for AcmeError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<&str> for AcmeError {
    fn from(message: &str) -> Self {
        Self::Other(message.to_owned())
    }
}

/// Serves the stored certificates, if any, and starts the thread that gets and renews them, one
/// after the other: they share an account.
pub fn start(configs: Vec<AcmeConfig>, certificates: &Arc<Certificates>) -> Result<(), String> {
    let mut pending = Vec::with_capacity(configs.len());
    for config in configs {
        std::fs::create_dir_all(&config.storage)
            .map_err(|err| format!("cannot create the ACME storage {}: {err}", config.storage.display()))?;
        let manager = Manager {
            config,
            certificates: certificates.clone(),
        };
        let due = manager.load_stored().map_or(0, renew_at);
        pending.push(Pending {
            manager,
            due,
            retry: FIRST_RETRY,
        });
    }

    std::thread::Builder::new()
        .name("acme".into())
        .spawn(move || {
            loop {
                for certificate in &mut pending {
                    if certificate.due <= now() {
                        certificate.obtain();
                    }
                }
                let next = pending
                    .iter()
                    .map(|certificate| certificate.due)
                    .min()
                    .unwrap_or(i64::MAX);
                let wait = Duration::from_secs(next.saturating_sub(now()).max(0) as u64);
                std::thread::sleep(wait.min(CHECK_EVERY));
            }
        })
        .map_err(|err| format!("cannot start ACME: {err}"))?;
    Ok(())
}

/// Seconds since the epoch.
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn renew_at(not_after: i64) -> i64 {
    not_after - RENEW_BEFORE.as_secs() as i64
}

/// A certificate, and when to get it again.
struct Pending {
    manager: Manager,
    /// In seconds since the epoch.
    due: i64,
    /// The wait after the next failure.
    retry: Duration,
}

impl Pending {
    fn obtain(&mut self) {
        match self.manager.obtain() {
            Ok(not_after) => {
                self.due = renew_at(not_after);
                self.retry = FIRST_RETRY;
            }
            Err(err) => {
                tracing::error!(
                    "cannot get the certificate of {} from {}: {err}, trying again in {:?}",
                    self.manager.config.domains.join(", "),
                    self.manager.config.directory_url,
                    self.retry
                );
                self.due = now() + self.retry.as_secs() as i64;
                self.retry = (self.retry * 2).min(Duration::from_secs(3600));
            }
        }
    }
}

struct Manager {
    config: AcmeConfig,
    certificates: Arc<Certificates>,
}

impl Manager {
    fn certificate_path(&self) -> PathBuf {
        self.config.storage.join(format!("{}.crt", self.name()))
    }

    fn key_path(&self) -> PathBuf {
        self.config.storage.join(format!("{}.key", self.name()))
    }

    /// The certificate files are named after the domains.
    fn name(&self) -> String {
        let domains = self.config.domains.join(",");
        if domains.len() <= 200 {
            return domains;
        }
        // Longer than a file name can be.
        let hash = digest(&SHA256, domains.as_bytes());
        format!(
            "{},{}",
            self.config.domains[0],
            BASE64_URL_SAFE_NO_PAD.encode(&hash.as_ref()[..12])
        )
    }

    /// Serves the certificate of the storage, and returns when it ends.
    fn load_stored(&self) -> Option<i64> {
        let chain = CertificateDer::pem_file_iter(self.certificate_path())
            .ok()?
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        let key = PrivateKeyDer::from_pem_file(self.key_path()).ok()?;
        let not_after = super::not_after(chain.first()?).ok()?;
        let names = super::names(chain.first()?).ok()?;
        if !self.config.domains.iter().all(|domain| names.contains(domain)) {
            return None;
        }
        let key = super::certified_key(chain, &key).ok()?;
        tracing::info!(
            "TLS certificate for {} from {}",
            names.join(", "),
            self.certificate_path().display()
        );
        self.certificates.add(&names, key, false);
        Some(not_after)
    }

    /// Gets a certificate, stores it and serves it. Returns when it ends.
    fn obtain(&self) -> Result<i64, AcmeError> {
        tracing::info!(
            "getting the certificate of {} from {}",
            self.config.domains.join(", "),
            self.config.directory_url
        );
        let mut client = Client::new(&self.config, self.account_key()?)?;
        client.account(&self.config.contacts)?;

        let identifiers = self
            .config
            .domains
            .iter()
            .map(|domain| json!({"type": "dns", "value": domain}))
            .collect::<Vec<_>>();
        let directory = client.directory.clone();
        let (order_url, order) = client.post(&directory.new_order, &json!({"identifiers": identifiers}))?;
        let order_url = order_url.ok_or("no order location")?;
        let order: Order = serde_json::from_value(order)?;

        let mut challenged = Vec::new();
        let result = (|| {
            for authorization in &order.authorizations {
                let (_, authorization) = client.post_as_get(authorization)?;
                let authorization: Authorization = serde_json::from_value(authorization)?;
                if authorization.status == "valid" {
                    continue;
                }
                let challenge = authorization
                    .challenges
                    .iter()
                    .find(|challenge| challenge.kind == "tls-alpn-01")
                    .ok_or("the authority offers no tls-alpn-01 challenge")?;
                let domain = authorization.identifier.value;
                let key = client.challenge_certificate(&domain, &challenge.token)?;
                self.certificates.set_challenge(&domain, Some(key));
                challenged.push(domain);
                client.post(&challenge.url, &json!({}))?;
            }

            let order = client.wait(&order_url, &["ready", "valid"])?;
            let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(|e| e.to_string())?;
            let mut params = rcgen::CertificateParams::new(self.config.domains.clone()).map_err(|e| e.to_string())?;
            params.distinguished_name = rcgen::DistinguishedName::new();
            let csr = params.serialize_request(&key).map_err(|e| e.to_string())?;
            if order.status == "ready" {
                client.post(
                    &order.finalize,
                    &json!({"csr": BASE64_URL_SAFE_NO_PAD.encode(csr.der())}),
                )?;
            }
            let order = client.wait(&order_url, &["valid"])?;
            let url = order.certificate.ok_or("no certificate in the order")?;
            let pem = client.download(&url)?;
            Ok::<_, AcmeError>((pem, key.serialize_pem()))
        })();
        for domain in challenged {
            self.certificates.set_challenge(&domain, None);
        }
        let (pem, key_pem) = result?;

        let chain = CertificateDer::pem_slice_iter(pem.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| format!("invalid certificate from the authority: {err}"))?;
        let first = chain.first().ok_or("no certificate from the authority")?;
        let not_after = super::not_after(first)?;
        let names = super::names(first)?;
        let private = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).map_err(|err| err.to_string())?;
        let key = super::certified_key(chain, &private)?;

        write_private(&self.key_path(), key_pem.as_bytes())?;
        std::fs::write(self.certificate_path(), pem.as_bytes())?;
        self.certificates.add(&names, key, false);
        tracing::info!("got the certificate of {}", names.join(", "));
        Ok(not_after)
    }

    /// The key of the account, created once.
    fn account_key(&self) -> Result<EcdsaKeyPair, AcmeError> {
        let path = self.config.storage.join("account.key");
        let pkcs8 = match std::fs::read(&path) {
            Ok(pkcs8) => pkcs8,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
                    .map_err(|_| "cannot generate the account key")?;
                write_private(&path, pkcs8.as_ref())?;
                pkcs8.as_ref().to_vec()
            }
            Err(err) => return Err(err.into()),
        };
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8)
            .map_err(|err| format!("invalid account key {}: {err}", path.display()).into())
    }
}

/// Writes a file only its owner reads.
fn write_private(path: &std::path::Path, contents: &[u8]) -> std::io::Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let temporary = path.with_extension("tmp");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(contents)?;
    file.sync_all()?;
    std::fs::rename(temporary, path)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Directory {
    new_nonce: String,
    new_account: String,
    new_order: String,
}

#[derive(Debug, Deserialize)]
struct Order {
    status: String,
    #[serde(default)]
    authorizations: Vec<String>,
    finalize: String,
    certificate: Option<String>,
    error: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct Authorization {
    status: String,
    identifier: Identifier,
    challenges: Vec<Challenge>,
}

#[derive(Debug, Deserialize)]
struct Identifier {
    value: String,
}

#[derive(Debug, Deserialize)]
struct Challenge {
    #[serde(rename = "type")]
    kind: String,
    url: String,
    #[serde(default)]
    token: String,
}

/// An ACME client for one account, with JWS signed requests (ES256).
struct Client {
    http: reqwest::blocking::Client,
    directory: Directory,
    key: EcdsaKeyPair,
    kid: Option<String>,
    nonce: Option<String>,
}

impl Client {
    fn new(config: &AcmeConfig, key: EcdsaKeyPair) -> Result<Self, AcmeError> {
        let mut http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("hyperphp/", env!("CARGO_PKG_VERSION")));
        if let Some(ca) = &config.ca {
            let pem = std::fs::read(ca)?;
            http = http.add_root_certificate(reqwest::Certificate::from_pem(&pem)?);
        }
        let http = http.build()?;
        let directory = http.get(&config.directory_url).send()?.error_for_status()?.json()?;
        Ok(Self {
            http,
            directory,
            key,
            kid: None,
            nonce: None,
        })
    }

    fn account(&mut self, contacts: &[String]) -> Result<(), AcmeError> {
        let url = self.directory.new_account.clone();
        let (location, _) = self.post(&url, &json!({"termsOfServiceAgreed": true, "contact": contacts}))?;
        self.kid = Some(location.ok_or("no account location")?);
        Ok(())
    }

    fn nonce(&mut self) -> Result<String, AcmeError> {
        if let Some(nonce) = self.nonce.take() {
            return Ok(nonce);
        }
        let response = self.http.head(&self.directory.new_nonce).send()?;
        replay_nonce(&response).ok_or_else(|| "no nonce from the authority".into())
    }

    fn post(&mut self, url: &str, payload: &Value) -> Result<(Option<String>, Value), AcmeError> {
        let response = self.signed(url, &serde_json::to_string(payload)?)?;
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|l| l.to_str().ok())
            .map(str::to_owned);
        Ok((location, response.json()?))
    }

    fn post_as_get(&mut self, url: &str) -> Result<(Option<String>, Value), AcmeError> {
        let response = self.signed(url, "")?;
        Ok((None, response.json()?))
    }

    fn download(&mut self, url: &str) -> Result<String, AcmeError> {
        Ok(self.signed(url, "")?.text()?)
    }

    /// Posts `payload` signed, again with a new nonce when the authority refuses the one used.
    fn signed(&mut self, url: &str, payload: &str) -> Result<reqwest::blocking::Response, AcmeError> {
        const ATTEMPTS: usize = 5;
        for attempt in 1..=ATTEMPTS {
            let body = self.jws(url, payload)?;
            let response = self
                .http
                .post(url)
                .header(reqwest::header::CONTENT_TYPE, "application/jose+json")
                .body(body)
                .send()?;
            self.nonce = replay_nonce(&response);
            if response.status().is_success() {
                return Ok(response);
            }
            let status = response.status();
            let problem: Value = response.json().unwrap_or(Value::Null);
            if attempt < ATTEMPTS && problem["type"] == "urn:ietf:params:acme:error:badNonce" {
                continue;
            }
            return Err(format!("{url}: {status} {problem}").into());
        }
        unreachable!("returns in the loop")
    }

    fn jws(&mut self, url: &str, payload: &str) -> Result<String, AcmeError> {
        let nonce = self.nonce()?;
        let mut protected = json!({"alg": "ES256", "nonce": nonce, "url": url});
        match &self.kid {
            Some(kid) => protected["kid"] = json!(kid),
            None => protected["jwk"] = serde_json::to_value(self.jwk())?,
        }
        let protected = BASE64_URL_SAFE_NO_PAD.encode(serde_json::to_vec(&protected)?);
        let payload = BASE64_URL_SAFE_NO_PAD.encode(payload);
        let signature = self
            .key
            .sign(&SystemRandom::new(), format!("{protected}.{payload}").as_bytes())
            .map_err(|_| "cannot sign the request")?;
        Ok(serde_json::to_string(&json!({
            "protected": protected,
            "payload": payload,
            "signature": BASE64_URL_SAFE_NO_PAD.encode(signature.as_ref()),
        }))?)
    }

    fn jwk(&self) -> Jwk {
        let (x, y) = self.key.public_key().as_ref()[1..].split_at(32);
        Jwk {
            crv: "P-256",
            kty: "EC",
            x: BASE64_URL_SAFE_NO_PAD.encode(x),
            y: BASE64_URL_SAFE_NO_PAD.encode(y),
        }
    }

    /// The certificate of the TLS-ALPN-01 challenge of `token` for `domain`: it has the digest of
    /// the key authorization in its `acmeIdentifier` extension.
    fn challenge_certificate(&self, domain: &str, token: &str) -> Result<Arc<rustls::sign::CertifiedKey>, AcmeError> {
        // The members of the thumbprint in their lexical order (RFC 7638).
        let thumbprint = BASE64_URL_SAFE_NO_PAD.encode(digest(&SHA256, &serde_json::to_vec(&self.jwk())?));
        let authorization = digest(&SHA256, format!("{token}.{thumbprint}").as_bytes());

        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(|e| e.to_string())?;
        let mut params = rcgen::CertificateParams::new(vec![domain.to_owned()]).map_err(|e| e.to_string())?;
        params.custom_extensions = vec![rcgen::CustomExtension::new_acme_identifier(authorization.as_ref())];
        let certificate = params.self_signed(&key).map_err(|e| e.to_string())?;
        let private = PrivateKeyDer::Pkcs8(key.serialize_der().into());
        // Not checked against its key: the parser refuses the critical `acmeIdentifier`.
        let signing = rustls::crypto::aws_lc_rs::sign::any_supported_type(&private).map_err(|e| e.to_string())?;
        Ok(Arc::new(rustls::sign::CertifiedKey::new(
            vec![certificate.der().clone()],
            signing,
        )))
    }

    /// Polls the order until it reaches one of `statuses`.
    fn wait(&mut self, url: &str, statuses: &[&str]) -> Result<Order, AcmeError> {
        for _ in 0..60 {
            let (_, order) = self.post_as_get(url)?;
            let order: Order = serde_json::from_value(order)?;
            if statuses.contains(&order.status.as_str()) {
                return Ok(order);
            }
            if order.status == "invalid" {
                return Err(format!("the order is invalid: {}", order.error.unwrap_or_default()).into());
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        Err("the order is still pending after a minute".into())
    }
}

/// A public key, its members in the lexical order of the thumbprint.
#[derive(Serialize)]
struct Jwk {
    crv: &'static str,
    kty: &'static str,
    x: String,
    y: String,
}

fn replay_nonce(response: &reqwest::blocking::Response) -> Option<String> {
    response
        .headers()
        .get("replay-nonce")
        .and_then(|n| n.to_str().ok())
        .map(str::to_owned)
}
