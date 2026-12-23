// Each test binary uses part of this module.
#![allow(dead_code)]

//! A test CA: TLS acceptors and connectors that present a leaf of it and
//! accept only peers holding one.

use std::sync::Arc;
use std::time::Duration;

use mfdk_replica::pki;
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    SanType,
};
use tempfile::TempDir;
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::server::WebPkiClientVerifier;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio_rustls::{TlsAcceptor, TlsConnector};

/// How often the TLS of [`Ca::peer`] re-reads the CA.
pub const RELOAD: Duration = Duration::from_millis(100);

/// A CA, and a directory holding it as the chart mounts the instance CA.
pub struct Ca(CertifiedIssuer<'static, KeyPair>, TempDir);

impl Ca {
    pub fn new() -> Ca {
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let issuer = CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap();
        let ca = Ca(issuer, TempDir::new().unwrap());
        ca.mount(&[&ca], &ca);
        ca
    }

    /// Writes the certificates of `roots` and the key of `key` into this
    /// CA's directory, each file replaced whole.
    pub fn mount(&self, roots: &[&Ca], key: &Ca) {
        let write = |name: &str, text: String| {
            let part = self.1.path().join(format!(".{name}"));
            std::fs::write(&part, text).unwrap();
            std::fs::rename(part, self.1.path().join(name)).unwrap();
        };
        write("ca.crt", roots.iter().map(|ca| ca.0.pem()).collect());
        write("ca.key", key.0.key().serialize_pem());
    }

    /// A TLS acceptor and connector that present a leaf of this CA and
    /// accept only peers holding one.
    pub fn tls(&self) -> (TlsAcceptor, TlsConnector) {
        self.tls_with(true, None)
    }

    /// As [`Ca::tls`], the leaf naming its slot by the URI SAN `uri`.
    pub fn tls_as(&self, uri: &str) -> (TlsAcceptor, TlsConnector) {
        self.tls_with(true, Some(uri))
    }

    /// The TLS of the voter of `slot` in the instance `cluster` as the
    /// runtime builds it from this CA's directory: a leaf naming its slot
    /// that it issues itself, reissued after `every`.
    pub fn peer(&self, cluster: &str, slot: &str, every: Duration) -> (TlsAcceptor, TlsConnector) {
        #[expect(
            deprecated,
            reason = "deprecated for lacking post-quantum key exchange; ring builds with a C compiler alone"
        )]
        let provider = Arc::new(ring::default_provider());
        let every = pki::Renew {
            reissue: every,
            reload: RELOAD,
        };
        let at = (cluster, slot);
        pki::tls(
            provider,
            self.1.path(),
            at,
            "127.0.0.1",
            every,
            Default::default(),
        )
        .unwrap()
    }

    /// As [`Ca::tls`]; without `client_auth`, the acceptor asks for no
    /// client certificate and the connector presents none.
    pub fn tls_with(&self, client_auth: bool, uri: Option<&str>) -> (TlsAcceptor, TlsConnector) {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
        let uri = uri.map(|u| SanType::URI(u.try_into().unwrap()));
        params.subject_alt_names.extend(uri);
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let leaf = params.signed_by(&key, &self.0).unwrap();
        let chain = vec![leaf.der().clone()];
        let key = || PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));

        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::clone(self.0.der())).unwrap();
        let roots = Arc::new(roots);
        // ring needs no C build beyond a compiler; post-quantum key exchange
        // is not what these tests check.
        #[expect(
            deprecated,
            reason = "deprecated for lacking post-quantum key exchange; ring builds with a C compiler alone"
        )]
        let provider = Arc::new(ring::default_provider());
        let verifier = WebPkiClientVerifier::builder_with_provider(roots.clone(), provider.clone())
            .build()
            .unwrap();
        let server = ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap();
        let server = if client_auth {
            server.with_client_cert_verifier(verifier)
        } else {
            server.with_no_client_auth()
        };
        let server = server.with_single_cert(chain.clone(), key()).unwrap();
        let client = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots);
        let client = if client_auth {
            client.with_client_auth_cert(chain, key()).unwrap()
        } else {
            client.with_no_client_auth()
        };
        (
            TlsAcceptor::from(Arc::new(server)),
            TlsConnector::from(Arc::new(client)),
        )
    }
}
