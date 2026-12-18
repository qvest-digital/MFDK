//! The voter's use of the Kubernetes API, over its pod's service
//! account: the read of its own StatefulSet that classifies its
//! departure, and at 2 + W the engine leader's remedy for a pod a revert
//! left behind.
//!
//! ```text
//! KUBERNETES_SERVICE_HOST, KUBERNETES_SERVICE_PORT  the API server
//! MFDK_SERVICE_ACCOUNT  token and ca.crt, else the service account mount
//! MFDK_NAMESPACE, MFDK_STATEFULSET, MFDK_POD_NAME, MFDK_REVISION
//!
//! GET /apis/apps/v1/namespaces/<ns>/statefulsets/<set>
//!   spec.replicas, status.updateRevision, metadata.deletionTimestamp
//!   -> depart::Api
//!
//! the remedy, each StatefulSet with currentRevision == updateRevision:
//! GET /api/v1/namespaces/<ns>/pods/<set>-<ordinal>
//!   on another revision, not deleting, not ready for T_DEL:
//!   read the set and the pod again, then
//! DELETE /api/v1/namespaces/<ns>/pods/<set>-<ordinal>
//!   preconditions.uid: the pod judged; the pod's own grace
//! ```

use std::io;
use std::sync::Arc;

use serde_json::Value;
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

/// How long a pod a revert left behind stays not ready before the engine
/// leader deletes it, in ns.
pub const T_DEL: u64 = 30_000_000_000;

/// The API server and what the voter reads from it.
pub struct Kube {
    /// `host:port`.
    addr: String,
    host: ServerName<'static>,
    tls: TlsConnector,
    token: String,
    namespace: String,
    /// The pod's StatefulSet.
    set: String,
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
            namespace,
            set,
            revision: need("MFDK_REVISION")?,
            ordinal,
        }))
    }

    /// What the API says of the pod's StatefulSet now.
    pub async fn statefulset(&self) -> io::Result<Api> {
        let set = self.get(&self.set_path(&self.set)).await?;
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

    /// The current and update revisions of the StatefulSet `set`, and its
    /// replicas.
    async fn revisions(&self, set: &str) -> io::Result<(String, String, u64)> {
        let s = self.get(&self.set_path(set)).await?;
        let revision = |k: &str| {
            let r = s["status"][k].as_str().map(str::to_owned);
            r.ok_or_else(|| io::Error::other(format!("{set} has no status.{k}")))
        };
        let replicas = s["spec"]["replicas"].as_u64().unwrap_or(0);
        Ok((
            revision("currentRevision")?,
            revision("updateRevision")?,
            replicas,
        ))
    }

    /// The pod `name`, `None` once it is gone.
    async fn pod(&self, name: &str) -> io::Result<Option<Pod>> {
        let (status, body) = self.request("GET", &self.pod_path(name), "").await?;
        if status == 404 {
            return Ok(None);
        }
        let p = json(ok(status, body)?)?;
        let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        let conditions = p["status"]["conditions"].as_array().into_iter().flatten();
        Ok(Some(Pod {
            uid: text(&p["metadata"]["uid"]),
            revision: text(&p["metadata"]["labels"]["controller-revision-hash"]),
            deleting: !p["metadata"]["deletionTimestamp"].is_null(),
            ready: { conditions }.any(|c| c["type"] == "Ready" && c["status"] == "True"),
        }))
    }

    /// Deletes the pod `name` with its own grace, only while its uid is
    /// `uid`. Whether it deleted it: a pod gone or replaced is not.
    async fn delete(&self, name: &str, uid: &str) -> io::Result<bool> {
        let body = serde_json::json!({"preconditions": {"uid": uid}}).to_string();
        let (status, answer) = self.request("DELETE", &self.pod_path(name), &body).await?;
        match status {
            200 | 202 => Ok(true),
            404 | 409 => Ok(false),
            _ => ok(status, answer).map(|_| false),
        }
    }

    fn set_path(&self, set: &str) -> String {
        format!(
            "/apis/apps/v1/namespaces/{}/statefulsets/{set}",
            self.namespace
        )
    }

    fn pod_path(&self, name: &str) -> String {
        format!("/api/v1/namespaces/{}/pods/{name}", self.namespace)
    }

    /// The JSON body of a GET of `path`, which must answer 200.
    async fn get(&self, path: &str) -> io::Result<Value> {
        let (status, body) = self.request("GET", path, "").await?;
        json(ok(status, body)?)
    }

    /// The status and body of the answer to `method` on `path` with the
    /// JSON `body`, none if empty.
    async fn request(&self, method: &str, path: &str, body: &str) -> io::Result<(u16, Vec<u8>)> {
        let tcp = TcpStream::connect(&self.addr).await?;
        let mut tls = self.tls.connect(self.host.clone(), tcp).await?;
        let content = match body.is_empty() {
            true => String::new(),
            false => format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                body.len()
            ),
        };
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\
             Accept: application/json\r\n{content}Connection: close\r\n\r\n{body}",
            self.addr, self.token
        );
        tls.write_all(request.as_bytes()).await?;
        tls.flush().await?;
        let mut answer = Vec::new();
        // A server that closes without a TLS close_notify ends the read
        // with an error after the whole answer.
        let read = (&mut tls).take(MAX_ANSWER).read_to_end(&mut answer).await;
        match (parse(&answer), read) {
            (Ok(parsed), _) => Ok(parsed),
            (Err(e), Ok(_)) => Err(e),
            (Err(_), Err(e)) => Err(e),
        }
    }
}

/// A pod as the remedy judges it.
#[derive(Clone, Debug, PartialEq)]
struct Pod {
    uid: String,
    /// Its `controller-revision-hash` label.
    revision: String,
    deleting: bool,
    ready: bool,
}

/// Whether `pod` of a StatefulSet at `current` and `update` revisions is
/// one a revert left behind: the revert made both revisions equal, and
/// the pod, on another revision, is neither deleting nor ready. In a
/// forward roll the revisions differ, so no pod is.
fn left_behind(current: &str, update: &str, pod: &Pod) -> bool {
    current == update && pod.revision != update && !pod.deleting && !pod.ready
}

/// The engine leader's remedy at 2 + W for a pod a revert left behind,
/// which the StatefulSet controller does not replace: once one stayed
/// not ready for [`T_DEL`], the leader reads its set and the pod again
/// and deletes it, with the pod's own grace and `preconditions.uid` set
/// to the pod it judged, so a stale judgement never deletes its
/// successor. It covers the pods `<set>-<ordinal>` of each set, below
/// the set's replicas.
pub struct Remedy {
    sets: Vec<String>,
    /// Each pod judged left behind, by uid, and since when.
    behind: Vec<(String, u64)>,
}

impl Remedy {
    pub fn new(sets: Vec<String>) -> Remedy {
        Remedy {
            sets,
            behind: Vec::new(),
        }
    }

    /// Forgets every judgement, for a voter that does not lead.
    pub fn forget(&mut self) {
        self.behind.clear();
    }

    /// One turn at `now`: returns the pods it deleted.
    pub async fn turn(&mut self, kube: &Kube, now: u64) -> io::Result<Vec<String>> {
        let (mut behind, mut deleted) = (Vec::new(), Vec::new());
        for set in &self.sets {
            let (current, update, replicas) = kube.revisions(set).await?;
            for ordinal in 0..replicas {
                let name = format!("{set}-{ordinal}");
                let Some(pod) = kube.pod(&name).await? else {
                    continue;
                };
                if !left_behind(&current, &update, &pod) {
                    continue;
                }
                let since = self.behind.iter().find(|(u, _)| *u == pod.uid);
                let since = since.map_or(now, |&(_, at)| at);
                behind.push((pod.uid.clone(), since));
                if now.saturating_sub(since) < T_DEL {
                    continue;
                }
                let (current, update, _) = kube.revisions(set).await?;
                let again = kube.pod(&name).await?;
                if again.is_some_and(|p| p.uid == pod.uid && left_behind(&current, &update, &p))
                    && kube.delete(&name, &pod.uid).await?
                {
                    deleted.push(name);
                }
            }
        }
        self.behind = behind;
        Ok(deleted)
    }
}

/// `body` parsed as JSON.
fn json(body: Vec<u8>) -> io::Result<Value> {
    serde_json::from_slice(&body).map_err(io::Error::other)
}

/// `body` of an answer of `status`, which must be 200.
fn ok(status: u16, body: Vec<u8>) -> io::Result<Vec<u8>> {
    match status {
        200 => Ok(body),
        _ => Err(io::Error::other(format!("the API answered {status}"))),
    }
}

/// The status and body of an HTTP/1.1 answer `answer`, read to its end:
/// by its `Content-Length`, or chunk by chunk.
fn parse(answer: &[u8]) -> io::Result<(u16, Vec<u8>)> {
    let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_owned());
    let end = find(answer, b"\r\n\r\n").ok_or_else(|| bad("no end of the headers"))?;
    let head = std::str::from_utf8(&answer[..end]).map_err(|_| bad("headers not UTF-8"))?;
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap_or_default();
    let status = status.split(' ').nth(1).and_then(|s| s.parse().ok());
    let status = status.ok_or_else(|| bad("no status"))?;
    let header = |name: &str| {
        let mut found = lines.clone().filter_map(|l| l.split_once(':'));
        found
            .find(|(n, _)| n.trim().eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim().to_ascii_lowercase())
    };
    let rest = &answer[end + 4..];
    let body = if header("transfer-encoding").is_some_and(|v| v.ends_with("chunked")) {
        unchunk(rest).ok_or_else(|| bad("a chunk cut short"))?
    } else {
        match header("content-length").map(|v| v.parse::<usize>()) {
            Some(Ok(n)) => rest
                .get(..n)
                .ok_or_else(|| bad("a body cut short"))?
                .to_vec(),
            Some(Err(_)) => return Err(bad("a Content-Length that is no number")),
            None => rest.to_vec(),
        }
    };
    Ok((status, body))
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
    use std::sync::Mutex;

    use super::*;

    // The API answers with chunks, or with a length; either body is read
    // whole, with its status.
    #[test]
    fn an_answer_is_read_by_its_chunks_or_its_length() {
        let chunked =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\n{\"a\r\n4;x=y\r\n\":1}\r\n0\r\n\r\n";
        assert_eq!(parse(chunked).unwrap(), (200, b"{\"a\":1}".to_vec()));
        let sized = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}trailing";
        assert_eq!(parse(sized).unwrap(), (200, b"{}".to_vec()));
        let cut = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n9\r\n{\"a\"";
        assert!(parse(cut).is_err());
        let refused = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n";
        assert_eq!(parse(refused).unwrap(), (403, Vec::new()));
        assert_eq!(
            ok(403, Vec::new()).unwrap_err().to_string(),
            "the API answered 403"
        );
    }

    /// The requests an API server took, each in full.
    type Requests = Arc<Mutex<Vec<String>>>;

    /// An API server on loopback under a CA of its own, the service account
    /// directory `dir` holding that CA and the token `secret`: it answers
    /// each request with what `answer` returns for its method and path,
    /// chunked. Returns the variables a pod of StatefulSet `tc` in
    /// namespace `ns` has, and the requests.
    async fn api(
        dir: &std::path::Path,
        answer: impl Fn(&str) -> (u16, String) + Send + Sync + 'static,
    ) -> (impl Fn(&str) -> Option<String>, Requests) {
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
        std::fs::write(dir.join("ca.crt"), ca.pem()).unwrap();
        std::fs::write(dir.join("token"), "secret\n").unwrap();
        let server = ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
            )
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        let requests = Requests::default();
        let took = requests.clone();
        tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut tls = acceptor.accept(tcp).await.unwrap();
                let mut request = Vec::new();
                // The headers, then the body by its length.
                loop {
                    if let Some(end) = find(&request, b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&request[..end]).to_lowercase();
                        let length = head
                            .split("\r\n")
                            .find_map(|l| l.strip_prefix("content-length: "))
                            .map_or(0, |n| n.parse().unwrap());
                        if request.len() >= end + 4 + length {
                            break;
                        }
                    }
                    let mut buf = [0; 1024];
                    let n = tls.read(&mut buf).await.unwrap();
                    request.extend_from_slice(&buf[..n]);
                }
                let request = String::from_utf8(request).unwrap();
                let line = request.split(" HTTP/1.1").next().unwrap().to_owned();
                took.lock().unwrap().push(request);
                let (status, body) = answer(&line);
                let chunked = format!(
                    "HTTP/1.1 {status} X\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
                    body.len()
                );
                tls.write_all(chunked.as_bytes()).await.unwrap();
                tls.shutdown().await.unwrap();
            }
        });
        let account = dir.display().to_string();
        let var = move |n: &str| {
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
        (var, requests)
    }

    fn provider() -> Arc<CryptoProvider> {
        #[allow(deprecated)]
        Arc::new(tokio_rustls::rustls::crypto::ring::default_provider())
    }

    // The read sends the service account's token to the API server the
    // CA vouches for, and takes the StatefulSet's replicas, its update
    // revision against the pod's own and whether it is being deleted.
    #[tokio::test]
    async fn the_statefulset_is_read_over_the_service_account() {
        let dir = tempfile::tempdir().unwrap();
        let answers = Mutex::new(vec![
            r#"{"spec":{"replicas":3},"status":{"updateRevision":"tc-1"},
                "metadata":{"deletionTimestamp":"2026-01-01T00:00:00Z"}}"#,
            r#"{"spec":{"replicas":3},"status":{"updateRevision":"tc-2"},"metadata":{}}"#,
        ]);
        let answer = move |_: &str| (200, answers.lock().unwrap().pop().unwrap().to_owned());
        let (var, requests) = api(dir.path(), answer).await;
        let kube = Kube::from_env(var, provider()).unwrap().unwrap();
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
        for request in requests.lock().unwrap().iter() {
            assert!(
                request.starts_with("GET /apis/apps/v1/namespaces/ns/statefulsets/tc HTTP/1.1\r\n"),
                "{request}"
            );
            assert!(request.contains("\r\nAuthorization: Bearer secret\r\n"));
        }
    }

    // A revert made the witness set's revisions equal again, and its pod
    // stayed on the reverted revision, not ready: the remedy deletes it
    // once T_DEL passed since it first judged so, and only the pod with
    // the uid it judged. An engine pod that is ready, or one of a set in
    // a forward roll, stays.
    #[tokio::test]
    async fn the_remedy_deletes_a_pod_a_revert_left_behind() {
        let dir = tempfile::tempdir().unwrap();
        let answer = |line: &str| {
            let set = |current: &str, update: &str, replicas: u32| {
                let status =
                    format!(r#""currentRevision":"{current}","updateRevision":"{update}""#);
                format!(r#"{{"spec":{{"replicas":{replicas}}},"status":{{{status}}}}}"#)
            };
            let pod = |uid: &str, revision: &str, ready: &str| {
                let meta = format!(
                    r#""uid":"{uid}","labels":{{"controller-revision-hash":"{revision}"}}"#
                );
                let ready = format!(r#""conditions":[{{"type":"Ready","status":"{ready}"}}]"#);
                format!(r#"{{"metadata":{{{meta}}},"status":{{{ready}}}}}"#)
            };
            let sets = "GET /apis/apps/v1/namespaces/ns/statefulsets/";
            let pods = "GET /api/v1/namespaces/ns/pods/";
            match line {
                l if l == format!("{sets}tc") => (200, set("tc-1", "tc-1", 2)),
                l if l == format!("{sets}roll") => (200, set("roll-1", "roll-2", 1)),
                l if l == format!("{sets}tc-w") => (200, set("w-1", "w-1", 1)),
                l if l == format!("{pods}tc-0") => (200, pod("e0", "tc-1", "True")),
                l if l == format!("{pods}tc-1") => (200, pod("e1", "tc-0", "True")),
                l if l == format!("{pods}roll-0") => (200, pod("r0", "roll-1", "False")),
                l if l == format!("{pods}tc-w-0") => (200, pod("w0", "w-2", "False")),
                "DELETE /api/v1/namespaces/ns/pods/tc-w-0" => (200, "{}".into()),
                _ => (404, String::new()),
            }
        };
        let (var, requests) = api(dir.path(), answer).await;
        let kube = Kube::from_env(var, provider()).unwrap().unwrap();
        let sets = ["tc", "roll", "tc-w"].map(str::to_owned).to_vec();
        let mut remedy = Remedy::new(sets);
        let t0 = 7;
        assert!(remedy.turn(&kube, t0).await.unwrap().is_empty());
        let deletes = || {
            let requests = requests.lock().unwrap();
            let deletes = requests.iter().filter(|r| r.starts_with("DELETE "));
            deletes.cloned().collect::<Vec<_>>()
        };
        assert!(deletes().is_empty());
        assert!(remedy.turn(&kube, t0 + T_DEL - 1).await.unwrap().is_empty());
        assert_eq!(remedy.turn(&kube, t0 + T_DEL).await.unwrap(), ["tc-w-0"]);
        let deleted = deletes();
        assert_eq!(deleted.len(), 1);
        assert!(deleted[0].starts_with("DELETE /api/v1/namespaces/ns/pods/tc-w-0 HTTP/1.1\r\n"));
        assert!(deleted[0].ends_with("\r\n\r\n{\"preconditions\":{\"uid\":\"w0\"}}"));
        // A voter that stops leading forgets, and judges anew.
        remedy.forget();
        assert!(remedy.turn(&kube, t0 + 2 * T_DEL).await.unwrap().is_empty());
    }

    // Outside a cluster there is no API to read; inside one, every
    // variable the read needs is required.
    #[test]
    fn the_api_is_read_only_inside_a_cluster() {
        assert!(matches!(Kube::from_env(|_| None, provider()), Ok(None)));
        let some = |n: &str| (n == "KUBERNETES_SERVICE_HOST").then(|| "10.0.0.1".to_owned());
        let e = Kube::from_env(some, provider()).err().unwrap();
        assert_eq!(e, "KUBERNETES_SERVICE_PORT is not set");
    }
}
