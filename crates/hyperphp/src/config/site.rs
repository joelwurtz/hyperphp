//! What a site can set: the top of the configuration file, a virtual host and a route have the
//! same sections, and each takes from the level above what it does not set.

use std::{borrow::Cow, collections::BTreeMap, fmt, marker::PhantomData, path::PathBuf};

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, Visitor, value::MapAccessDeserializer},
};

use super::units::{ByteSize, OneOrMany};
use crate::{access_log::AccessLogConfig, compress::Levels, tls::FileCertificate};

/// Options over the ones of the level above.
pub trait Merge {
    /// `self`, with what it does not set taken from `parent`.
    fn over(self, parent: &Self) -> Self;
}

impl<T: Clone> Merge for Option<T> {
    fn over(self, parent: &Self) -> Self {
        self.or_else(|| parent.clone())
    }
}

impl<K: Clone + Ord, V: Clone> Merge for BTreeMap<K, V> {
    fn over(self, parent: &Self) -> Self {
        let mut merged = parent.clone();
        merged.extend(self);
        merged
    }
}

macro_rules! merge {
    ($type:ident { $($field:ident),+ $(,)? }) => {
        impl Merge for $type {
            fn over(self, parent: &Self) -> Self {
                Self { $($field: Merge::over(self.$field, &parent.$field)),+ }
            }
        }
    };
}

/// A section that is also a switch: `false`, `true`, or its options, which turn it on. A level that
/// turns it on again finds the options of the levels above.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Toggle<T> {
    pub enabled: Option<bool>,
    pub options: T,
}

impl<T: Merge> Merge for Toggle<T> {
    fn over(self, parent: &Self) -> Self {
        Self {
            enabled: self.enabled.or(parent.enabled),
            options: self.options.over(&parent.options),
        }
    }
}

impl<'de, T: Deserialize<'de> + Default> Deserialize<'de> for Toggle<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ToggleVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de> + Default> Visitor<'de> for ToggleVisitor<T> {
            type Value = Toggle<T>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("true, false or the options of the section")
            }

            fn visit_bool<E>(self, enabled: bool) -> Result<Toggle<T>, E> {
                Ok(Toggle {
                    enabled: Some(enabled),
                    options: T::default(),
                })
            }

            fn visit_unit<E>(self) -> Result<Toggle<T>, E> {
                Ok(Toggle::default())
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Toggle<T>, A::Error> {
                Ok(Toggle {
                    enabled: Some(true),
                    options: T::deserialize(MapAccessDeserializer::new(map))?,
                })
            }
        }

        deserializer.deserialize_any(ToggleVisitor(PhantomData))
    }
}

impl<T: JsonSchema> JsonSchema for Toggle<T> {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        format!("Toggle_{}", T::schema_name()).into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        json_schema!({ "anyOf": [{ "type": ["boolean", "null"] }, generator.subschema_for::<T>()] })
    }
}

/// Options taken as a whole: a level that sets some replaces the ones above.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Whole<T>(pub Option<T>);

impl<T> Default for Whole<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T: Clone> Merge for Whole<T> {
    fn over(self, parent: &Self) -> Self {
        Self(self.0.over(&parent.0))
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Whole<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(|value| Self(Some(value)))
    }
}

impl<T: JsonSchema> JsonSchema for Whole<T> {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        T::schema_name()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        generator.subschema_for::<T>()
    }
}

/// The options of a site.
#[derive(Debug, Clone, Default)]
pub struct SiteOptions {
    pub root: Option<PathBuf>,
    pub php: Toggle<PhpOptions>,
    pub http: HttpOptions,
    /// Headers set on the responses.
    pub headers: BTreeMap<String, String>,
    pub access_log: Toggle<Whole<AccessLogConfig>>,
}

merge!(SiteOptions {
    root,
    php,
    http,
    headers,
    access_log
});

impl SiteOptions {
    /// Makes the paths of the options absolute with `path`.
    pub fn rebase(&mut self, path: &impl Fn(PathBuf) -> PathBuf) {
        self.root = self.root.take().map(path);
        if let Some(log) = &mut self.access_log.options.0 {
            log.path = log.path.take().map(path);
        }
        if let Some(roots) = self.http.sendfile.options.roots.take() {
            self.http.sendfile.options.roots = Some(roots.into_iter().map(path).collect());
        }
    }
}

/// The `php` section: `false` serves only the static files.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(default)]
#[schemars(deny_unknown_fields)]
pub struct PhpOptions {
    /// The pool of `pools` that runs the scripts.
    pub pool: Option<String>,
    /// The script of a directory.
    pub index: Option<String>,
    /// The script of the paths that match no file. Empty: a 404.
    pub fallback: Option<String>,
}

merge!(PhpOptions { pool, index, fallback });

/// The `http` section.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(default)]
#[schemars(deny_unknown_fields)]
pub struct HttpOptions {
    /// Compress the responses with brotli or gzip.
    pub compress: Toggle<Whole<Levels>>,
    /// Send the file a PHP response names in `X-Sendfile`.
    pub sendfile: Toggle<SendfileOptions>,
    /// Request bodies up to this size are read before PHP starts.
    pub body_buffer_size: Option<ByteSize>,
}

merge!(HttpOptions {
    compress,
    sendfile,
    body_buffer_size
});

/// The `http.sendfile` section.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(default)]
#[schemars(deny_unknown_fields)]
pub struct SendfileOptions {
    /// The header of the responses with a file: `X-Sendfile` or `X-Accel-Redirect`.
    pub header: Option<String>,
    /// The directories the files may come from. Empty: the document root.
    pub roots: Option<Vec<PathBuf>>,
}

merge!(SendfileOptions { header, roots });

/// The `certificate` section: the certificates of the `tls://` listeners.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(default)]
#[schemars(deny_unknown_fields)]
pub struct CertificateOptions {
    /// Certificates in files, one per entry: each serves the names it has.
    pub file: Option<OneOrMany<FileCertificate>>,
    /// Certificates from an ACME authority, for the domains of the virtual host.
    pub acme: Toggle<AcmeOptions>,
}

impl CertificateOptions {
    fn rebase(&mut self, path: &impl Fn(PathBuf) -> PathBuf) {
        if let Some(files) = self.file.take() {
            let files = files.into_vec().into_iter().map(|file| FileCertificate {
                key: path(file.key),
                certificates: OneOrMany::Many(file.certificates.into_vec().into_iter().map(path).collect()),
            });
            self.file = Some(OneOrMany::Many(files.collect()));
        }
        let acme = &mut self.acme.options;
        acme.storage = acme.storage.take().map(path);
        acme.ca = acme.ca.take().map(path);
    }
}

/// The `certificate.acme` section.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(default)]
#[schemars(deny_unknown_fields)]
pub struct AcmeOptions {
    /// The names of the certificate, instead of the domains of the virtual host. The default site
    /// has no domains: it only gets a certificate for these.
    pub domains: Option<Vec<String>>,
    /// `mailto:` addresses the authority writes to about the certificates.
    pub contacts: Option<Vec<String>>,
    /// Let's Encrypt by default.
    pub directory_url: Option<String>,
    /// Where the account and the certificates stay between two starts: `/var/lib/hyperphp/acme` by
    /// default.
    pub storage: Option<PathBuf>,
    /// The certificate of the authority, in PEM, when the system does not trust it (a test
    /// authority, as Pebble).
    pub ca: Option<PathBuf>,
}

impl Merge for AcmeOptions {
    fn over(self, parent: &Self) -> Self {
        Self {
            // The ones of the parent have their certificate already.
            domains: self.domains,
            contacts: self.contacts.over(&parent.contacts),
            directory_url: self.directory_url.over(&parent.directory_url),
            storage: self.storage.over(&parent.storage),
            ca: self.ca.over(&parent.ca),
        }
    }
}

/// The options of a site for some paths.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(default)]
#[schemars(deny_unknown_fields)]
pub struct Route {
    pub path: PathMatch,
    /// The document root.
    pub root: Option<PathBuf>,
    pub php: Toggle<PhpOptions>,
    pub http: HttpOptions,
    /// Headers set on the responses.
    pub headers: BTreeMap<String, String>,
    /// Where the requests are logged.
    pub access_log: Toggle<Whole<AccessLogConfig>>,
}

impl Route {
    /// The paths of the route, and its options.
    pub fn into_parts(self) -> (PathMatch, SiteOptions) {
        let options = SiteOptions {
            root: self.root,
            php: self.php,
            http: self.http,
            headers: self.headers,
            access_log: self.access_log,
        };
        (self.path, options)
    }
}

/// One of the two.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(default)]
#[schemars(deny_unknown_fields)]
pub struct PathMatch {
    pub exact: Option<String>,
    /// Whole segments: `/api` is not a prefix of `/apiary`.
    pub prefix: Option<String>,
}

/// The options of a site for some domains.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(default)]
#[schemars(deny_unknown_fields)]
pub struct VirtualHost {
    /// `example.com`, `*.example.com`, or with the listener: `tls://example.com:443`, `:8081`.
    pub domains: Option<OneOrMany<String>>,
    /// The document root.
    pub root: Option<PathBuf>,
    pub php: Toggle<PhpOptions>,
    pub http: HttpOptions,
    /// Headers set on the responses.
    pub headers: BTreeMap<String, String>,
    /// Where the requests are logged.
    pub access_log: Toggle<Whole<AccessLogConfig>>,
    pub certificate: CertificateOptions,
    pub routes: Vec<Route>,
}

/// A site: its options, over the ones of the level above, and the ones of its routes over them.
#[derive(Debug, Clone, Default)]
pub struct Site {
    pub domains: Vec<String>,
    pub options: SiteOptions,
    pub certificate: CertificateOptions,
    pub routes: Vec<(PathMatch, SiteOptions)>,
}

impl Site {
    /// The site with `options`, already over the ones of the level above.
    pub fn new(
        options: SiteOptions,
        mut certificate: CertificateOptions,
        routes: Vec<Route>,
        path: &impl Fn(PathBuf) -> PathBuf,
    ) -> Self {
        certificate.rebase(path);
        let routes = routes
            .into_iter()
            .map(|route| {
                let (paths, mut own) = route.into_parts();
                own.rebase(path);
                (paths, own.over(&options))
            })
            .collect();
        Self {
            domains: Vec::new(),
            options,
            certificate,
            routes,
        }
    }

    /// A virtual host takes what it does not set from `parent`, the default site.
    pub fn virtual_host(host: VirtualHost, parent: &Self, path: &impl Fn(PathBuf) -> PathBuf) -> Self {
        let mut options = SiteOptions {
            root: host.root,
            php: host.php,
            http: host.http,
            headers: host.headers,
            access_log: host.access_log,
        };
        options.rebase(path);
        let mut site = Self::new(options.over(&parent.options), host.certificate, host.routes, path);
        site.domains = host.domains.map(OneOrMany::into_vec).unwrap_or_default();
        // The files of the parent serve their names already.
        site.certificate.acme = site.certificate.acme.over(&parent.certificate.acme);
        site
    }

    /// The options of the site, then the ones of its routes.
    pub fn all_options(&self) -> impl Iterator<Item = &SiteOptions> {
        std::iter::once(&self.options).chain(self.routes.iter().map(|(_, options)| options))
    }

    pub fn all_options_mut(&mut self) -> impl Iterator<Item = &mut SiteOptions> {
        std::iter::once(&mut self.options).chain(self.routes.iter_mut().map(|(_, options)| options))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(yaml: &str) -> Site {
        let host: VirtualHost = serde_yaml::from_str(yaml).unwrap();
        let parent: Route = serde_yaml::from_str(
            "root: /srv/app\nphp: {index: app.php, fallback: app.php}\nhttp: {compress: {gzip: 6}}\n\
             headers: {A: parent, B: parent}\naccess_log: {output: file, path: /var/log/a.log}",
        )
        .unwrap();
        let parent = Site {
            options: parent.into_parts().1,
            certificate: serde_yaml::from_str("acme: {domains: [parent.test], contacts: ['mailto:a@a.test']}").unwrap(),
            ..Site::default()
        };
        Site::virtual_host(host, &parent, &|p| PathBuf::from("/base").join(p))
    }

    #[test]
    fn a_level_takes_what_it_does_not_set_from_the_one_above() {
        let site = site(
            "domains: a.test\nroot: web\nphp: {index: index.php}\nheaders: {B: host}\n\
             routes: [{path: {prefix: /b}, root: other, headers: {C: route}}]",
        );
        assert_eq!(site.domains, ["a.test"]);
        assert_eq!(site.options.root.as_deref(), Some("/base/web".as_ref()));
        assert_eq!(site.options.php.options.index.as_deref(), Some("index.php"));
        assert_eq!(site.options.php.options.fallback.as_deref(), Some("app.php"));
        assert_eq!(site.options.headers["A"], "parent");
        assert_eq!(site.options.headers["B"], "host");

        let route = &site.routes[0].1;
        assert_eq!(route.root.as_deref(), Some("/base/other".as_ref()));
        assert_eq!(route.php.options.index.as_deref(), Some("index.php"));
        assert_eq!(route.headers.len(), 3);
        assert_eq!(route.http.compress.options.0.unwrap().gzip, 6);
    }

    #[test]
    fn a_virtual_host_takes_the_authority_but_not_the_names() {
        let host = site("certificate: {acme: {storage: acme}}");
        let acme = &host.certificate.acme;
        assert_eq!(acme.enabled, Some(true));
        assert_eq!(acme.options.domains, None);
        assert_eq!(
            acme.options.contacts.as_deref(),
            Some(&["mailto:a@a.test".to_owned()][..])
        );
        assert_eq!(acme.options.storage.as_deref(), Some("/base/acme".as_ref()));

        assert_eq!(site("certificate: {acme: false}").certificate.acme.enabled, Some(false));
        assert_eq!(site("root: a").certificate.acme.enabled, Some(true));
    }

    #[test]
    fn a_section_turned_on_again_finds_its_options() {
        let site = site(
            "php: false\nhttp: {compress: false}\naccess_log: false\n\
             routes: [{path: {prefix: /b}, php: true, http: {compress: true}, access_log: true}]",
        );
        assert_eq!(site.options.php.enabled, Some(false));
        assert_eq!(site.options.http.compress.enabled, Some(false));
        assert_eq!(site.options.access_log.enabled, Some(false));

        let route = &site.routes[0].1;
        assert_eq!(route.php.enabled, Some(true));
        assert_eq!(route.php.options.fallback.as_deref(), Some("app.php"));
        assert_eq!(route.http.compress.options.0.unwrap().gzip, 6);
        assert!(route.access_log.options.0.as_ref().unwrap().path.is_some());
    }
}
