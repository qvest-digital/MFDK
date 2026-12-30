//! The peer certificates of an instance.
//!
//! The chart generates one CA per install and keeps it in a Secret, which
//! every voter mounts with its key. Each voter issues its own leaf from it
//! in memory, never on disk: valid for [`LEAF_FOR`], reissued after
//! [`REISSUE_EVERY`], naming the voter's slot in a URI SAN
//! `urn:mfdk:peer:<namespace>:<name>:<slot>` and its peer host in a DNS or
//! IP SAN. After the TLS handshake, [`admit`] checks that the slot the
//! peer's certificate names is the one its `Hello` derives its node id
//! from.

use std::fmt;
use std::io;
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use mfdk_obs::log::{events, log};
use mfdk_obs::metrics::{Counter, Gauge};
use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, Issuer, KeyPair, PublicKeyData, SanType};
use serde_json::json;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::client::{ResolvesClientCert, WebPkiServerVerifier};
use tokio_rustls::rustls::crypto::CryptoProvider;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime,
};
use tokio_rustls::rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use tokio_rustls::rustls::server::{ClientHello, ResolvesServerCert, WebPkiClientVerifier};
use tokio_rustls::rustls::sign::CertifiedKey;
use tokio_rustls::rustls::{
    ClientConfig, DigitallySignedStruct, DistinguishedName, Error as TlsError, RootCertStore,
    ServerConfig, SignatureScheme,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use x509_parser::extensions::GeneralName;

use crate::node_id;
use crate::wire::Hello;

/// How long a leaf is valid.
pub const LEAF_FOR: Duration = Duration::from_secs(24 * 3600);

/// How old a leaf grows before the next handshake reissues it.
pub const REISSUE_EVERY: Duration = Duration::from_secs(8 * 3600);

/// How far before its issue a leaf is valid, for peers whose clock is
/// behind.
const SKEW: Duration = Duration::from_secs(300);

const URN: &str = "urn:mfdk:peer:";

/// The URI SAN of the leaf of `slot` in the instance whose cluster id is
/// `cluster`, `<namespace>/<name>`.
///
/// ```
/// assert_eq!(mfdk_replica::pki::uri("ns/set", "w"), "urn:mfdk:peer:ns:set:w");
/// ```
pub fn uri(cluster: &str, slot: &str) -> String {
    format!("{URN}{}:{slot}", cluster.replace('/', ":"))
}

/// How often a voter re-reads the instance CA.
pub const RELOAD_EVERY: Duration = Duration::from_secs(10);

/// The instance CA as a voter reads it: the certificates it trusts, and
/// the one it issues from with its key.
pub struct Ca {
    roots: Vec<CertificateDer<'static>>,
    cert: CertificateDer<'static>,
    issuer: Issuer<'static, KeyPair>,
    /// The end of the validity of the certificate it issues from, in
    /// seconds since the Unix epoch.
    pub not_after: i64,
}

impl Ca {
    /// The CA under `dir`: every certificate in `ca.crt`, and the key in
    /// `ca.key`, PKCS#8, or SEC1 as Helm's `genPrivateKey "ecdsa"` writes
    /// it.
    pub fn read(dir: &Path) -> Result<Ca, String> {
        let roots = CertificateDer::pem_file_iter(dir.join("ca.crt"))
            .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
            .map_err(|e| format!("ca.crt: {e}"))?;
        let key =
            PrivateKeyDer::from_pem_file(dir.join("ca.key")).map_err(|e| format!("ca.key: {e}"))?;
        Ca::new(roots, key)
    }

    /// The CA that trusts every certificate of `roots` and issues from the
    /// newest of them whose public key is that of `key`. A rotation adds
    /// the new certificate, then swaps the key, then drops the old
    /// certificate, so every voter trusts each leaf it meets on the way.
    pub fn new(roots: Vec<CertificateDer<'static>>, key: PrivateKeyDer<'_>) -> Result<Ca, String> {
        let pkcs8 = match key {
            PrivateKeyDer::Pkcs8(k) => k.secret_pkcs8_der().to_vec(),
            PrivateKeyDer::Sec1(k) => pkcs8_of_sec1(k.secret_sec1_der()),
            _ => return Err("the CA key is neither PKCS#8 nor SEC1".into()),
        };
        let key = KeyPair::try_from(&PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8)))
            .map_err(|e| format!("the CA key: {e}"))?;
        let public = key.subject_public_key_info();
        let mut newest: Option<(i64, &CertificateDer<'static>)> = None;
        for der in &roots {
            let (_, cert) = x509_parser::parse_x509_certificate(der)
                .map_err(|e| format!("a CA certificate: {e}"))?;
            let not_after = cert.validity().not_after.timestamp();
            if cert.public_key().raw == public.as_slice()
                && newest.is_none_or(|(end, _)| not_after > end)
            {
                newest = Some((not_after, der));
            }
        }
        let Some((not_after, cert)) = newest else {
            return Err("no CA certificate is of the CA key".into());
        };
        let cert = cert.clone();
        let issuer = Issuer::from_ca_cert_der(&cert, key).map_err(|e| format!("the CA: {e}"))?;
        Ok(Ca {
            roots,
            cert,
            issuer,
            not_after,
        })
    }

    /// Whether `other` trusts the same certificates and issues from the
    /// same one.
    fn same(&self, other: &Ca) -> bool {
        self.roots == other.roots && self.cert == other.cert
    }

    /// A leaf for `slot` of `cluster` and the peer host `host`, valid from
    /// now for [`LEAF_FOR`], and its key.
    pub fn leaf(
        &self,
        cluster: &str,
        slot: &str,
        host: &str,
    ) -> Result<(CertificateDer<'static>, PrivateKeyDer<'static>), String> {
        let fail = |e: rcgen::Error| format!("a leaf: {e}");
        let key = KeyPair::generate().map_err(fail)?;
        let mut params = CertificateParams::new(vec![host.to_owned()]).map_err(fail)?;
        params
            .subject_alt_names
            .push(SanType::URI(uri(cluster, slot).try_into().map_err(fail)?));
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let now = SystemTime::now();
        params.not_before = (now - SKEW).into();
        params.not_after = (now + LEAF_FOR).into();
        let cert = params.signed_by(&key, &self.issuer).map_err(fail)?;
        let key = PrivatePkcs8KeyDer::from(key.serialize_der());
        Ok((cert.der().clone(), key.into()))
    }
}

/// A P-256 key in SEC1 as PKCS#8, which ring reads.
fn pkcs8_of_sec1(sec1: &[u8]) -> Vec<u8> {
    // AlgorithmIdentifier: id-ecPublicKey, prime256v1.
    const ALGORITHM: [u8; 21] = [
        0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86,
        0x48, 0xce, 0x3d, 0x03, 0x01, 0x07,
    ];
    let mut body = vec![0x02, 0x01, 0x00];
    body.extend_from_slice(&ALGORITHM);
    body.extend(der(0x04, sec1));
    der(0x30, &body)
}

fn der(tag: u8, value: &[u8]) -> Vec<u8> {
    let n = value.len();
    let mut out = vec![tag];
    match n {
        0..0x80 => out.push(n as u8),
        0x80..0x100 => out.extend([0x81, n as u8]),
        _ => out.extend([0x82, (n >> 8) as u8, n as u8]),
    }
    out.extend_from_slice(value);
    out
}

/// How often a voter's TLS renews: it issues a new leaf every `reissue`
/// and re-reads the CA every `reload`.
#[derive(Clone, Copy, Debug)]
pub struct Renew {
    pub reissue: Duration,
    pub reload: Duration,
}

impl Default for Renew {
    fn default() -> Renew {
        Renew {
            reissue: REISSUE_EVERY,
            reload: RELOAD_EVERY,
        }
    }
}

/// What a voter's TLS reports: when the CA certificate it issues from and
/// its leaf expire, in seconds since the Unix epoch, and how many issues
/// of a leaf failed.
#[derive(Clone, Debug, Default)]
pub struct Watch {
    pub ca_expiry: Gauge,
    pub leaf_expiry: Gauge,
    pub reissue_failures: Counter,
}

/// A voter's TLS: the CA it trusts and issues from, and the leaf it
/// presents.
struct Peer {
    dir: PathBuf,
    cluster: String,
    slot: String,
    host: String,
    every: Renew,
    provider: Arc<CryptoProvider>,
    watch: Watch,
    now: Mutex<Now>,
}

struct Now {
    ca: Ca,
    clients: Arc<dyn ClientCertVerifier>,
    servers: Arc<dyn ServerCertVerifier>,
    leaf: Arc<CertifiedKey>,
    issued: Instant,
    /// Whether the last read of the CA failed, and the last issue of a
    /// leaf; each logs once as it starts failing.
    unread: bool,
    unissued: bool,
}

type Verifiers = (Arc<dyn ClientCertVerifier>, Arc<dyn ServerCertVerifier>);

type Issue =
    fn(&Ca, (&str, &str), &str, &CryptoProvider) -> Result<(Arc<CertifiedKey>, i64), String>;

/// The verifiers of peers' leaves against every certificate `ca` trusts.
fn verifiers(ca: &Ca, provider: &Arc<CryptoProvider>) -> Result<Verifiers, String> {
    let mut roots = RootCertStore::empty();
    for der in &ca.roots {
        roots.add(der.clone()).map_err(|e| e.to_string())?;
    }
    let roots = Arc::new(roots);
    let clients = WebPkiClientVerifier::builder_with_provider(roots.clone(), provider.clone())
        .build()
        .map_err(|e| e.to_string())?;
    let servers = WebPkiServerVerifier::builder_with_provider(roots, provider.clone())
        .build()
        .map_err(|e| e.to_string())?;
    Ok((clients, servers))
}

/// A leaf of `ca` for `slot` of `cluster` and the peer host `host`, and
/// the end of its validity in seconds since the Unix epoch.
fn issue(
    ca: &Ca,
    (cluster, slot): (&str, &str),
    host: &str,
    provider: &CryptoProvider,
) -> Result<(Arc<CertifiedKey>, i64), String> {
    let (cert, key) = ca.leaf(cluster, slot, host)?;
    let expiry = x509_parser::parse_x509_certificate(&cert)
        .map_err(|e| format!("a leaf: {e}"))?
        .1
        .validity()
        .not_after
        .timestamp();
    let key = CertifiedKey::from_der(vec![cert], key, provider).map_err(|e| e.to_string())?;
    Ok((Arc::new(key), expiry))
}

impl Peer {
    fn start(
        provider: Arc<CryptoProvider>,
        dir: &Path,
        at: (&str, &str),
        host: &str,
        every: Renew,
        watch: Watch,
    ) -> Result<Peer, String> {
        let ca = Ca::read(dir)?;
        let (clients, servers) = verifiers(&ca, &provider)?;
        let (leaf, expiry) = issue(&ca, at, host, &provider)?;
        watch.ca_expiry.set(ca.not_after as f64);
        watch.leaf_expiry.set(expiry as f64);
        Ok(Peer {
            dir: dir.to_owned(),
            cluster: at.0.to_owned(),
            slot: at.1.to_owned(),
            host: host.to_owned(),
            every,
            provider,
            watch,
            now: Mutex::new(Now {
                ca,
                clients,
                servers,
                leaf,
                issued: Instant::now(),
                unread: false,
                unissued: false,
            }),
        })
    }

    fn now(&self) -> MutexGuard<'_, Now> {
        self.now.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Re-reads the CA, and issues a new leaf with `issue` when the CA
    /// changed, the last issue failed or the leaf grew [`Renew::reissue`]
    /// old. A CA that fails to read leaves the last one read in place, and
    /// a leaf that fails to issue the current one.
    fn renew(&self, issue: Issue) {
        let mut now = self.now();
        let read = Ca::read(&self.dir).and_then(|ca| match ca.same(&now.ca) {
            true => Ok(None),
            false => verifiers(&ca, &self.provider).map(|v| Some((ca, v))),
        });
        let mut changed = false;
        match read {
            Ok(fresh) => {
                now.unread = false;
                if let Some((ca, (clients, servers))) = fresh {
                    self.watch.ca_expiry.set(ca.not_after as f64);
                    (now.ca, now.clients, now.servers) = (ca, clients, servers);
                    changed = true;
                }
            }
            Err(e) => {
                if !mem::replace(&mut now.unread, true) {
                    log(
                        events::REPLICA_PEER_CA_UNREAD,
                        &format!("the peer CA in {} fails to read: {e}", self.dir.display()),
                        json!({"dir": self.dir, "error": e}),
                    );
                }
            }
        }
        if !changed && !now.unissued && now.issued.elapsed() < self.every.reissue {
            return;
        }
        let at = (self.cluster.as_str(), self.slot.as_str());
        match issue(&now.ca, at, &self.host, &self.provider) {
            Ok((leaf, expiry)) => {
                self.watch.leaf_expiry.set(expiry as f64);
                (now.leaf, now.issued, now.unissued) = (leaf, Instant::now(), false);
            }
            Err(e) => {
                self.watch.reissue_failures.inc();
                if !mem::replace(&mut now.unissued, true) {
                    log(
                        events::REPLICA_PEER_LEAF_UNISSUED,
                        &format!("the peer leaf of slot {} fails to issue: {e}", self.slot),
                        json!({"slot": self.slot, "error": e}),
                    );
                }
            }
        }
    }
}

impl fmt::Debug for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Peer({})", uri(&self.cluster, &self.slot))
    }
}

impl ResolvesServerCert for Peer {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.now().leaf.clone())
    }
}

impl ResolvesClientCert for Peer {
    fn resolve(&self, _: &[&[u8]], _: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
        Some(self.now().leaf.clone())
    }

    fn has_certs(&self) -> bool {
        true
    }
}

impl ClientCertVerifier for Peer {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, TlsError> {
        let clients = self.now().clients.clone();
        clients.verify_client_cert(end_entity, intermediates, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        let clients = self.now().clients.clone();
        clients.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        let clients = self.now().clients.clone();
        clients.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.now().clients.supported_verify_schemes()
    }
}

impl ServerCertVerifier for Peer {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let servers = self.now().servers.clone();
        servers.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        let servers = self.now().servers.clone();
        servers.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        let servers = self.now().servers.clone();
        servers.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.now().servers.supported_verify_schemes()
    }
}

/// The TLS of the voter of `slot` in the instance `cluster`, reachable at
/// the peer host `host`, with the instance CA under `dir`. It presents a
/// leaf it issues from the CA and accepts only peers holding a leaf of a
/// certificate the CA trusts. Until the TLS is dropped, a thread re-reads
/// the CA and reissues the leaf as `every` says, reporting to `watch`.
pub fn tls(
    provider: Arc<CryptoProvider>,
    dir: &Path,
    at: (&str, &str),
    host: &str,
    every: Renew,
    watch: Watch,
) -> Result<(TlsAcceptor, TlsConnector), String> {
    let peer = Arc::new(Peer::start(provider.clone(), dir, at, host, every, watch)?);
    let renewed = Arc::downgrade(&peer);
    thread::Builder::new()
        .name("mfdk-peer-tls".into())
        .spawn(move || {
            loop {
                thread::sleep(every.reload);
                match renewed.upgrade() {
                    Some(peer) => peer.renew(issue),
                    None => return,
                }
            }
        })
        .map_err(|e| e.to_string())?;
    let server = ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_client_cert_verifier(peer.clone())
        .with_cert_resolver(peer.clone());
    let client = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(peer.clone())
        .with_client_cert_resolver(peer);
    Ok((
        TlsAcceptor::from(Arc::new(server)),
        TlsConnector::from(Arc::new(client)),
    ))
}

/// Whether the peer that presented `cert` and sent `theirs` may speak as
/// `theirs.node` to the voter that sent `ours`. A voter without a seat,
/// whose TLS its caller builds, binds nothing beyond that TLS; the
/// runtime and the witness always run seated. For a seated voter, a
/// certificate that names a slot binds the peer to it: its `Hello` must
/// carry a seat of our instance in that slot, from which its node id and
/// the slot its `Hello` names derive. A certificate that names none is
/// refused.
pub fn admit(ours: &Hello, cert: &CertificateDer<'_>, theirs: &Hello) -> io::Result<()> {
    let refuse = |why: String| Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
    let (_, parsed) = x509_parser::parse_x509_certificate(cert)
        .map_err(|e| io::Error::new(io::ErrorKind::PermissionDenied, e.to_string()))?;
    let sans = parsed.subject_alternative_name().map_err(|e| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("node {} presents SANs that fail to parse: {e}", theirs.node),
        )
    })?;
    let names: Vec<&str> = sans
        .map(|san| {
            san.value
                .general_names
                .iter()
                .filter_map(|n| match n {
                    GeneralName::URI(u) if u.starts_with(URN) => Some(*u),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let node = theirs.node;
    let Some(own) = &ours.seat else {
        return Ok(());
    };
    let Some(name) = names.first() else {
        return refuse(format!("node {node} presents a leaf that names no slot"));
    };
    let Some(seat) = &theirs.seat else {
        return refuse(format!("node {node} presents {name} without a seat"));
    };
    if seat.cluster != own.cluster {
        return refuse(format!(
            "node {node} is of {}, not {}",
            seat.cluster, own.cluster
        ));
    }
    let named = uri(&seat.cluster, &seat.slot);
    if !names.contains(&named.as_str()) {
        return refuse(format!(
            "node {node} names slot {} and presents {names:?}",
            seat.slot
        ));
    }
    if node_id(&seat.cluster, &seat.slot, seat.incarnation) != node {
        return refuse(format!(
            "node {node} is not the id of slot {} in incarnation {}",
            seat.slot, seat.incarnation
        ));
    }
    if theirs.slot != seat.slot {
        return refuse(format!(
            "node {node} of slot {} says it runs slot {:?}",
            seat.slot, theirs.slot
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::logged::logged;
    use rcgen::{BasicConstraints, IsCa};
    use tokio_rustls::rustls::crypto::ring;
    use tokio_rustls::rustls::pki_types::{PrivateSec1KeyDer, ServerName};

    use super::*;
    use crate::NodeId;
    use crate::wire::{Seat, WIRE};

    /// A P-256 key in SEC1 with its parameters and public key, as Helm's
    /// `genPrivateKey "ecdsa"` and OpenSSL write it. Throwaway, for tests.
    const SEC1: &str = "307702010104201f638d20358ae15e8afb10e15f054a6747c9ca21b76782560cd26afd91a2d712a00a06082a8648ce3d030107a14403420004fbe95bd0627b83baa9a369cad1f5dccc3b8007065b91a2938e856ef40bf8ddf4e043e151528f3d963d95fdf1b96a8a700b1fccc358ea8c2b327c25b8120ac960";

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    const RELOAD: Duration = Duration::from_millis(50);

    /// A CA as the chart keeps it: its certificate and its key, and in
    /// PEM, as a voter mounts them.
    struct Kept {
        cert: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
        pem: (String, String),
        dir: tempfile::TempDir,
    }

    impl Kept {
        fn new() -> Kept {
            let key = KeyPair::generate().unwrap();
            let pkcs8 = PrivatePkcs8KeyDer::from(key.serialize_der()).into();
            let kept = Kept::signed(&key, pkcs8);
            kept.mount(&[&kept], &kept);
            kept
        }

        fn signed(key: &KeyPair, kept: PrivateKeyDer<'static>) -> Kept {
            let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            let cert = params.self_signed(key).unwrap();
            Kept {
                cert: cert.der().clone(),
                key: kept,
                pem: (cert.pem(), key.serialize_pem()),
                dir: tempfile::TempDir::new().unwrap(),
            }
        }

        /// Writes the certificates of `roots` and the key of `key` into
        /// this CA's directory.
        fn mount(&self, roots: &[&Kept], key: &Kept) {
            let crt: String = roots.iter().map(|k| k.pem.0.as_str()).collect();
            std::fs::write(self.dir.path().join("ca.crt"), crt).unwrap();
            std::fs::write(self.dir.path().join("ca.key"), &key.pem.1).unwrap();
        }

        fn ca(&self) -> Ca {
            Ca::new(vec![self.cert.clone()], self.key.clone_key()).unwrap()
        }

        fn every(reissue: Duration) -> Renew {
            Renew {
                reissue,
                reload: RELOAD,
            }
        }

        fn peer(&self, seat: &Seat, reissue: Duration, watch: Watch) -> Peer {
            #[expect(
                deprecated,
                reason = "deprecated for lacking post-quantum key exchange; ring builds with a C compiler alone"
            )]
            let provider = Arc::new(ring::default_provider());
            let at = (seat.cluster.as_str(), seat.slot.as_str());
            let every = Kept::every(reissue);
            Peer::start(provider, self.dir.path(), at, "peer.test", every, watch).unwrap()
        }

        fn voter(&self, seat: &Seat, reissue: Duration) -> (TlsAcceptor, TlsConnector) {
            #[expect(
                deprecated,
                reason = "deprecated for lacking post-quantum key exchange; ring builds with a C compiler alone"
            )]
            let provider = Arc::new(ring::default_provider());
            let at = (seat.cluster.as_str(), seat.slot.as_str());
            let every = Kept::every(reissue);
            tls(
                provider,
                self.dir.path(),
                at,
                "peer.test",
                every,
                Watch::default(),
            )
            .unwrap()
        }
    }

    fn seat(cluster: &str, slot: &str, incarnation: u64) -> Seat {
        Seat {
            cluster: cluster.into(),
            slot: slot.into(),
            incarnation,
        }
    }

    fn hello(node: NodeId, seat: Option<Seat>) -> Hello {
        Hello {
            slot: seat.as_ref().map_or_else(String::new, |s| s.slot.clone()),
            incarnation_seq: 0,
            node,
            wire: WIRE,
            digests: vec![],
            seat,
        }
    }

    /// The hello of `seat`, its node id derived from it.
    fn of(seat: &Seat) -> Hello {
        let node = node_id(&seat.cluster, &seat.slot, seat.incarnation);
        hello(node, Some(seat.clone()))
    }

    /// The leaf each side of one handshake presents: the server's, then
    /// the client's.
    async fn handshake(
        server: &(TlsAcceptor, TlsConnector),
        client: &(TlsAcceptor, TlsConnector),
    ) -> io::Result<(CertificateDer<'static>, CertificateDer<'static>)> {
        let (a, b) = tokio::io::duplex(1 << 16);
        let acceptor = server.0.clone();
        let accepted = tokio::spawn(async move { acceptor.accept(a).await });
        let name = ServerName::try_from("peer.test").unwrap();
        let dialed = client.1.connect(name, b).await?;
        let accepted = accepted.await.unwrap()?;
        let first = |c: Option<&[CertificateDer<'_>]>| c.unwrap()[0].clone().into_owned();
        Ok((
            first(dialed.get_ref().1.peer_certificates()),
            first(accepted.get_ref().1.peer_certificates()),
        ))
    }

    fn names(cert: &CertificateDer<'_>) -> Vec<String> {
        let (_, parsed) = x509_parser::parse_x509_certificate(cert).unwrap();
        let san = parsed.subject_alternative_name().unwrap().unwrap();
        san.value
            .general_names
            .iter()
            .map(|n| n.to_string())
            .collect()
    }

    #[tokio::test]
    async fn voters_of_one_ca_admit_each_other_by_their_slots() {
        let kept = Kept::new();
        let (s0, s1) = (seat("ns/set", "0", 3), seat("ns/set", "1", 4));
        let (v0, v1) = (
            kept.voter(&s0, REISSUE_EVERY),
            kept.voter(&s1, REISSUE_EVERY),
        );
        let (server, client) = handshake(&v0, &v1).await.unwrap();
        assert_eq!(
            names(&server),
            ["DNSName(peer.test)", "URI(urn:mfdk:peer:ns:set:0)"]
        );
        admit(&of(&s1), &server, &of(&s0)).unwrap();
        admit(&of(&s0), &client, &of(&s1)).unwrap();
    }

    #[tokio::test]
    async fn a_voter_of_another_ca_fails_the_handshake() {
        let s0 = seat("ns/set", "0", 3);
        let ours = Kept::new().voter(&s0, REISSUE_EVERY);
        let theirs = Kept::new().voter(&s0, REISSUE_EVERY);
        assert!(handshake(&ours, &theirs).await.is_err());
        assert!(handshake(&theirs, &ours).await.is_err());
    }

    #[test]
    fn a_slot_1_leaf_cannot_speak_as_slot_2() {
        let kept = Kept::new().ca();
        let s0 = seat("ns/set", "0", 3);
        let (one, _) = kept.leaf("ns/set", "1", "peer.test").unwrap();
        let s1 = seat("ns/set", "1", 5);
        admit(&of(&s0), &one, &of(&s1)).unwrap();

        // Its own seat with slot 2's node id.
        let two = node_id("ns/set", "2", 5);
        let err = admit(&of(&s0), &one, &hello(two, Some(s1.clone()))).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(err.to_string().contains("not the id of slot 1"), "{err}");
        // Slot 2's seat and node id.
        let err = admit(&of(&s0), &one, &of(&seat("ns/set", "2", 5))).unwrap_err();
        assert!(err.to_string().contains("names slot 2"), "{err}");
        // No seat at all.
        let err = admit(&of(&s0), &one, &hello(two, None)).unwrap_err();
        assert!(err.to_string().contains("without a seat"), "{err}");
        // Its own seat, and slot 2 where a dial looks for a slot.
        let mut other = of(&s1);
        other.slot = "2".into();
        let err = admit(&of(&s0), &one, &other).unwrap_err();
        assert!(err.to_string().contains("says it runs slot \"2\""), "{err}");
    }

    #[test]
    fn a_leaf_of_another_instance_is_refused() {
        let kept = Kept::new().ca();
        let s0 = seat("ns/set", "0", 3);
        let (other, _) = kept.leaf("ns/other", "1", "peer.test").unwrap();
        let err = admit(&of(&s0), &other, &of(&seat("ns/other", "1", 5))).unwrap_err();
        assert!(err.to_string().contains("is of ns/other"), "{err}");
        let err = admit(&of(&s0), &other, &of(&seat("ns/set", "1", 5))).unwrap_err();
        assert!(err.to_string().contains("names slot 1"), "{err}");
    }

    // A seated voter refuses a leaf that names no slot. A voter without a
    // seat binds nothing beyond its caller's TLS.
    #[test]
    fn a_leaf_naming_no_slot_passes_only_an_unseated_voter() {
        let key = KeyPair::generate().unwrap();
        let params = CertificateParams::new(vec!["peer.test".to_string()]).unwrap();
        let plain = params.self_signed(&key).unwrap().der().clone();
        let s0 = of(&seat("ns/set", "0", 3));
        for theirs in [hello(7, None), of(&seat("ns/set", "1", 5))] {
            let err = admit(&s0, &plain, &theirs).unwrap_err();
            assert!(err.to_string().contains("names no slot"), "{err}");
        }
        admit(&hello(1, None), &plain, &hello(7, None)).unwrap();
    }

    // SANs that fail to parse are refused rather than read as naming no
    // slot.
    #[test]
    fn a_leaf_whose_sans_fail_to_parse_is_refused() {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec!["peer.test".to_string()]).unwrap();
        // A SAN extension whose value is no sequence of names.
        let oid = [2, 5, 29, 17];
        params.custom_extensions = vec![rcgen::CustomExtension::from_oid_content(
            &oid,
            vec![0x05, 0x00],
        )];
        params.subject_alt_names.clear();
        let broken = params.self_signed(&key).unwrap().der().clone();
        let err = admit(&of(&seat("ns/set", "0", 3)), &broken, &hello(7, None)).unwrap_err();
        assert!(err.to_string().contains("SANs that fail to parse"), "{err}");
    }

    #[test]
    fn a_ca_key_in_sec1_signs_leaves() {
        let sec1 = hex(SEC1);
        let key = KeyPair::try_from(&PrivateKeyDer::Pkcs8(pkcs8_of_sec1(&sec1).into())).unwrap();
        // The public key closes the SEC1 structure.
        assert_eq!(key.public_key_raw(), &sec1[sec1.len() - 65..]);
        let kept = Kept::signed(&key, PrivateSec1KeyDer::from(sec1).into());
        let ca = kept.ca();
        assert!(ca.not_after > 0);
        ca.leaf("ns/set", "0", "peer.test").unwrap();
    }

    #[tokio::test]
    async fn a_leaf_is_reissued_once_it_is_due() {
        let kept = Kept::new();
        let s0 = seat("ns/set", "0", 3);
        let peer = kept.voter(&seat("ns/set", "1", 4), REISSUE_EVERY);

        let held = kept.voter(&s0, REISSUE_EVERY);
        let first = handshake(&held, &peer).await.unwrap().0;
        assert_eq!(handshake(&held, &peer).await.unwrap().0, first);

        let due = kept.voter(&s0, Duration::ZERO);
        let first = handshake(&due, &peer).await.unwrap().0;
        tokio::time::sleep(RELOAD * 4).await;
        let second = handshake(&due, &peer).await.unwrap().0;
        assert_ne!(second, first);
        admit(&of(&seat("ns/set", "1", 4)), &second, &of(&s0)).unwrap();
    }

    // A leaf that fails to issue leaves the current one in place and
    // counts, logging once; the next issue that works replaces it.
    #[test]
    fn a_failing_reissue_keeps_the_leaf_and_counts() {
        if let Some(log) = logged("pki::tests::a_failing_reissue_keeps_the_leaf_and_counts") {
            let msg = "the peer leaf of slot 0 fails to issue: refused";
            let unissued = serde_json::json!({"msg": msg, "slot": "0", "error": "refused"});
            assert_eq!(log.of("replica.peer_leaf_unissued"), [unissued]);
            return;
        }
        let kept = Kept::new();
        let watch = Watch::default();
        let peer = kept.peer(&seat("ns/set", "0", 3), Duration::ZERO, watch.clone());
        let first = peer.now().leaf.clone();
        let refused: Issue = |_, _, _, _| Err("refused".into());
        peer.renew(refused);
        peer.renew(refused);
        assert!(Arc::ptr_eq(&peer.now().leaf, &first));
        assert!(peer.now().unissued);
        assert_eq!(watch.reissue_failures.get(), 2);
        watch.leaf_expiry.set(0.0);
        peer.renew(issue);
        assert!(!Arc::ptr_eq(&peer.now().leaf, &first));
        assert!(!peer.now().unissued);
        assert_eq!(watch.reissue_failures.get(), 2);
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap();
        assert!(watch.leaf_expiry.get() > (now + LEAF_FOR - SKEW).as_secs_f64());
    }

    // The CA changed and the leaf of the new one fails to issue. The next
    // turn reads the same CA and issues again, though the leaf is not due.
    #[test]
    fn a_leaf_a_new_ca_failed_to_issue_is_issued_at_the_next_turn() {
        let (old, new) = (Kept::new(), Kept::new());
        let peer = old.peer(&seat("ns/set", "0", 3), REISSUE_EVERY, Watch::default());
        let first = peer.now().leaf.clone();
        old.mount(&[&new], &new);
        peer.renew(|_, _, _, _| Err("refused".into()));
        assert!(Arc::ptr_eq(&peer.now().leaf, &first));
        peer.renew(issue);
        assert!(!Arc::ptr_eq(&peer.now().leaf, &first));
        let second = peer.now().leaf.clone();
        peer.renew(issue);
        assert!(Arc::ptr_eq(&peer.now().leaf, &second), "not due");
    }

    // A rotation adds the new CA certificate, swaps the key, then drops
    // the old certificate. The voter trusts every certificate of the
    // bundle, issues from the one of the key, and reissues its leaf as
    // that changes. A bundle without a certificate of the key leaves the
    // last CA read in place.
    #[test]
    fn a_ca_bundle_rotates_without_a_restart() {
        if let Some(log) = logged("pki::tests::a_ca_bundle_rotates_without_a_restart") {
            let unread = log.of("replica.peer_ca_unread");
            let dir = unread[0]["dir"].as_str().unwrap();
            let error = "no CA certificate is of the CA key";
            let msg = format!("the peer CA in {dir} fails to read: {error}");
            let once = serde_json::json!({"msg": msg, "dir": dir, "error": error});
            assert_eq!(unread, [once]);
            return;
        }
        let (old, new) = (Kept::new(), Kept::new());
        let watch = Watch::default();
        let peer = old.peer(&seat("ns/set", "0", 3), REISSUE_EVERY, watch.clone());
        let leaf = |p: &Peer| p.now().leaf.clone();
        let first = leaf(&peer);

        old.mount(&[&old, &new], &old);
        peer.renew(issue);
        assert_eq!(peer.now().ca.roots, [old.cert.clone(), new.cert.clone()]);
        assert_eq!(peer.now().ca.cert, old.cert);
        let both = leaf(&peer);
        assert!(!Arc::ptr_eq(&both, &first));

        old.mount(&[&old, &new], &new);
        peer.renew(issue);
        assert_eq!(peer.now().ca.cert, new.cert);
        assert!(!Arc::ptr_eq(&leaf(&peer), &both));

        old.mount(&[&old], &new);
        peer.renew(issue);
        peer.renew(issue);
        assert!(peer.now().unread);
        assert_eq!(peer.now().ca.cert, new.cert);

        old.mount(&[&new], &new);
        let issued = leaf(&peer);
        peer.renew(issue);
        assert!(!peer.now().unread);
        assert_eq!(peer.now().ca.roots, std::slice::from_ref(&new.cert));
        assert!(!Arc::ptr_eq(&leaf(&peer), &issued));
        assert_eq!(watch.ca_expiry.get(), new.ca().not_after as f64);
        assert_eq!(watch.reissue_failures.get(), 0);
    }
}
