//! The voter's read of the Kubernetes API that classifies its departure:
//! its own StatefulSet, over its pod's service account.
//!
//! ```text
//! KUBERNETES_SERVICE_HOST, KUBERNETES_SERVICE_PORT  the API server
//! MFDK_SERVICE_ACCOUNT  token and ca.crt, else the service account mount
//! MFDK_NAMESPACE, MFDK_STATEFULSET, MFDK_POD_NAME, MFDK_REVISION
//!
//! GET /apis/apps/v1/namespaces/<ns>/statefulsets/<set>
//!   spec.replicas, status.updateRevision, metadata.deletionTimestamp
//!   -> depart::Api
//! ```

use std::io;
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::crypto::CryptoProvider;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use crate::depart::Api;

/// Where Kubernetes mounts a pod's service account; `MFDK_SERVICE_ACCOUNT`
/// names another directory.
pub const SERVICE_ACCOUNT: &str = "/var/run/secrets/kubernetes.io/serviceaccount";

/// The largest answer read, headers included.
const MAX_ANSWER: u64 = 1 << 20;

/// The API server and what the voter reads from it.
pub struct Kube {
    /// `host:port`.
    addr: String,
    host: ServerName<'static>,
    tls: TlsConnector,
    token: String,
    path: String,
    /// The pod's `controller-revision-hash`.
    revision: String,
    ordinal: u32,
}

impl Kube {
    /// The API of the pod `var` describes, `None` outside a cluster, where
    /// `KUBERNETES_SERVICE_HOST` is unset. A pod name without an ordinal,
    /// another variable unset, or a service account it cannot read is an
    /// error.
    pub fn from_env(
        var: impl Fn(&str) -> Option<String>,
        provider: Arc<CryptoProvider>,
    ) -> Result<Option<Kube>, String> {
        let Some(host) = var("KUBERNETES_SERVICE_HOST") else {
            return Ok(None);
        };
        let need = |n: &str| var(n).ok_or_else(|| format!("{n} is not set"));
        let port = need("KUBERNETES_SERVICE_PORT")?;
        let (namespace, set, pod) = (
            need("MFDK_NAMESPACE")?,
            need("MFDK_STATEFULSET")?,
            need("MFDK_POD_NAME")?,
        );
        let ordinal = pod
            .rsplit_once('-')
            .and_then(|(_, o)| o.parse().ok())
            .ok_or_else(|| format!("MFDK_POD_NAME {pod}: no ordinal"))?;
        let account = var("MFDK_SERVICE_ACCOUNT").unwrap_or_else(|| SERVICE_ACCOUNT.into());
        let file = |n: &str| format!("{account}/{n}");
        let token = std::fs::read_to_string(file("token"))
            .map_err(|e| format!("{}: {e}", file("token")))?;
        let mut roots = RootCertStore::empty();
        let ca = CertificateDer::pem_file_iter(file("ca.crt"))
            .map_err(|e| format!("{}: {e}", file("ca.crt")))?;
        for c in ca {
            let c = c.map_err(|e| format!("{}: {e}", file("ca.crt")))?;
            roots
                .add(c)
                .map_err(|e| format!("{}: {e}", file("ca.crt")))?;
        }
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name = ServerName::try_from(host.clone())
            .map_err(|e| format!("KUBERNETES_SERVICE_HOST {host}: {e}"))?;
        // An IPv6 address takes brackets beside its port.
        let addr = match host.contains(':') {
            true => format!("[{host}]:{port}"),
            false => format!("{host}:{port}"),
        };
        Ok(Some(Kube {
            addr,
            host: name,
            tls: TlsConnector::from(Arc::new(config)),
            token: token.trim().into(),
            path: format!("/apis/apps/v1/namespaces/{namespace}/statefulsets/{set}"),
            revision: need("MFDK_REVISION")?,
            ordinal,
        }))
    }

    /// What the API says of the pod's StatefulSet now.
    pub async fn statefulset(&self) -> io::Result<Api> {
        let body = self.get(&self.path).await?;
        let set: serde_json::Value = serde_json::from_slice(&body).map_err(io::Error::other)?;
        let missing = |name: &str| io::Error::other(format!("the StatefulSet has no {name}"));
        let replicas = set["spec"]["replicas"].as_u64();
        let update = set["status"]["updateRevision"].as_str();
        Ok(Api {
            current: update.ok_or_else(|| missing("status.updateRevision"))? == self.revision,
            replicas: u32::try_from(replicas.ok_or_else(|| missing("spec.replicas"))?)
                .unwrap_or(u32::MAX),
            ordinal: self.ordinal,
            deleting: !set["metadata"]["deletionTimestamp"].is_null(),
        })
    }

    /// The body of a GET of `path`, which must answer 200.
    async fn get(&self, path: &str) -> io::Result<Vec<u8>> {
        let tcp = TcpStream::connect(&self.addr).await?;
        let mut tls = self.tls.connect(self.host.clone(), tcp).await?;
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\
             Accept: application/json\r\nConnection: close\r\n\r\n",
            self.addr, self.token
        );
        tls.write_all(request.as_bytes()).await?;
        tls.flush().await?;
        let mut answer = Vec::new();
        // A server that closes without a TLS close_notify ends the read
        // with an error after the whole answer.
        let read = (&mut tls).take(MAX_ANSWER).read_to_end(&mut answer).await;
        match (body(&answer), read) {
            (Ok(body), _) => Ok(body),
            (Err(e), Ok(_)) => Err(e),
            (Err(_), Err(e)) => Err(e),
        }
    }
}

/// The body of an HTTP/1.1 answer `answer`, read to its end: by its
/// `Content-Length`, or chunk by chunk. An answer other than 200 is an
/// error naming its status line.
fn body(answer: &[u8]) -> io::Result<Vec<u8>> {
    let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_owned());
    let end = find(answer, b"\r\n\r\n").ok_or_else(|| bad("no end of the headers"))?;
    let head = std::str::from_utf8(&answer[..end]).map_err(|_| bad("headers not UTF-8"))?;
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap_or_default();
    if status.split(' ').nth(1) != Some("200") {
        return Err(io::Error::other(format!("the API answered {status:?}")));
    }
    let header = |name: &str| {
        let mut found = lines.clone().filter_map(|l| l.split_once(':'));
        found
            .find(|(n, _)| n.trim().eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim().to_ascii_lowercase())
    };
    let rest = &answer[end + 4..];
    if header("transfer-encoding").is_some_and(|v| v.ends_with("chunked")) {
        return unchunk(rest).ok_or_else(|| bad("a chunk cut short"));
    }
    match header("content-length").map(|v| v.parse::<usize>()) {
        Some(Ok(n)) => rest
            .get(..n)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| bad("a body cut short")),
        Some(Err(_)) => Err(bad("a Content-Length that is no number")),
        None => Ok(rest.to_vec()),
    }
}

/// The body of chunked `data`, once its last chunk arrived.
fn unchunk(mut data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line = find(data, b"\r\n")?;
        let size = std::str::from_utf8(&data[..line]).ok()?;
        let size = usize::from_str_radix(size.split(';').next()?.trim(), 16).ok()?;
        data = &data[line + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(data.get(..size)?);
        data = data.get(size + 2..)?;
    }
}

fn find(data: &[u8], what: &[u8]) -> Option<usize> {
    data.windows(what.len()).position(|w| w == what)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The API answers with chunks, or with a length; either body is read
    // whole, and a status other than 200 is an error.
    #[test]
    fn an_answer_is_read_by_its_chunks_or_its_length() {
        let chunked =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\n{\"a\r\n4;x=y\r\n\":1}\r\n0\r\n\r\n";
        assert_eq!(body(chunked).unwrap(), b"{\"a\":1}");
        let sized = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}trailing";
        assert_eq!(body(sized).unwrap(), b"{}");
        let cut = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n9\r\n{\"a\"";
        assert!(body(cut).is_err());
        let refused = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n";
        let e = body(refused).unwrap_err().to_string();
        assert!(e.contains("403 Forbidden"), "{e}");
    }

    // The read sends the service account's token to the API server the
    // CA vouches for, and takes the StatefulSet's replicas, its update
    // revision against the pod's own and whether it is being deleted.
    #[tokio::test]
    async fn the_statefulset_is_read_over_the_service_account() {
        use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
        use tokio_rustls::TlsAcceptor;
        use tokio_rustls::rustls::ServerConfig;
        use tokio_rustls::rustls::pki_types::PrivateKeyDer;

        let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = CertifiedIssuer::self_signed(ca, KeyPair::generate().unwrap()).unwrap();
        let key = KeyPair::generate().unwrap();
        let leaf = CertificateParams::new(vec!["127.0.0.1".to_string()])
            .unwrap()
            .signed_by(&key, &ca)
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ca.crt"), ca.pem()).unwrap();
        std::fs::write(dir.path().join("token"), "secret\n").unwrap();
        #[allow(deprecated)]
        let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
        let server = ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
            )
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        let served = tokio::spawn(async move {
            let mut requests = Vec::new();
            for answer in [
                r#"{"spec":{"replicas":3},"status":{"updateRevision":"tc-2"},"metadata":{}}"#,
                r#"{"spec":{"replicas":3},"status":{"updateRevision":"tc-1"},
                    "metadata":{"deletionTimestamp":"2026-01-01T00:00:00Z"}}"#,
            ] {
                let (tcp, _) = listener.accept().await.unwrap();
                let acceptor = TlsAcceptor::from(Arc::new(server.clone()));
                let mut tls = acceptor.accept(tcp).await.unwrap();
                let mut request = Vec::new();
                while find(&request, b"\r\n\r\n").is_none() {
                    let mut buf = [0; 1024];
                    let n = tls.read(&mut buf).await.unwrap();
                    request.extend_from_slice(&buf[..n]);
                }
                requests.push(String::from_utf8(request).unwrap());
                let chunked = format!(
                    "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{answer}\r\n0\r\n\r\n",
                    answer.len()
                );
                tls.write_all(chunked.as_bytes()).await.unwrap();
                tls.shutdown().await.unwrap();
            }
            requests
        });
        let account = dir.path().display().to_string();
        let var = |n: &str| {
            Some(match n {
                "KUBERNETES_SERVICE_HOST" => "127.0.0.1".to_owned(),
                "KUBERNETES_SERVICE_PORT" => port.clone(),
                "MFDK_SERVICE_ACCOUNT" => account.clone(),
                "MFDK_NAMESPACE" => "ns".into(),
                "MFDK_STATEFULSET" => "tc".into(),
                "MFDK_POD_NAME" => "tc-2".into(),
                "MFDK_REVISION" => "tc-1".into(),
                _ => return None,
            })
        };
        let kube = Kube::from_env(var, provider).unwrap().unwrap();
        let roll = Api {
            current: false,
            replicas: 3,
            ordinal: 2,
            deleting: false,
        };
        assert_eq!(kube.statefulset().await.unwrap(), roll);
        let deleting = Api {
            current: true,
            deleting: true,
            ..roll
        };
        assert_eq!(kube.statefulset().await.unwrap(), deleting);
        for request in served.await.unwrap() {
            assert!(
                request.starts_with("GET /apis/apps/v1/namespaces/ns/statefulsets/tc HTTP/1.1\r\n"),
                "{request}"
            );
            assert!(request.contains("\r\nAuthorization: Bearer secret\r\n"));
        }
    }

    // Outside a cluster there is no API to read; inside one, every
    // variable the read needs is required.
    #[test]
    fn the_api_is_read_only_inside_a_cluster() {
        #[allow(deprecated)]
        let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
        assert!(matches!(
            Kube::from_env(|_| None, provider.clone()),
            Ok(None)
        ));
        let some = |n: &str| (n == "KUBERNETES_SERVICE_HOST").then(|| "10.0.0.1".to_owned());
        let e = Kube::from_env(some, provider).err().unwrap();
        assert_eq!(e, "KUBERNETES_SERVICE_PORT is not set");
    }
}
