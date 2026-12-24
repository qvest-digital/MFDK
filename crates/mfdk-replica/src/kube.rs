//! The voter's use of the Kubernetes API, over its pod's service
//! account: the read of its own StatefulSet that classifies its
//! departure, the leader's read of the revision a roll moves the engines
//! to, and at 2 + W the engine leader's remedy for a pod a revert
//! left behind.
//!
//! ```text
//! KUBERNETES_SERVICE_HOST, KUBERNETES_SERVICE_PORT  the API server
//! MFDK_SERVICE_ACCOUNT  token and ca.crt, else the service account mount;
//!                       the token read for each request, as the kubelet
//!                       rotates it
//! MFDK_NAMESPACE, MFDK_STATEFULSET, MFDK_POD_NAME, MFDK_REVISION
//!
//! GET /apis/apps/v1/namespaces/<ns>/statefulsets/<set>
//!   spec.replicas, status.updateRevision, metadata.deletionTimestamp
//!   -> depart::Api, read again while status.observedGeneration is below
//!      metadata.generation
//!   status.updateRevision -> baseline::revision_digest
//!
//! the remedy, each StatefulSet with currentRevision == updateRevision:
//! GET /api/v1/namespaces/<ns>/pods/<set>-<ordinal>
//!   on the update revision, deleting or ready: kept
//!   on another revision, not deleting, not ready for T_DEL:
//!   read the set and the pod again, then
//! DELETE /api/v1/namespaces/<ns>/pods/<set>-<ordinal>
//!   preconditions.uid: the pod judged; the pod's own grace
//!
//! the instance's identity, read once before the marker:
//! GET /api/v1/namespaces/<ns>/configmaps/<MFDK_CONFIG_MAP>
//!   metadata.uid, new at every install, kept by an upgrade
//!
//! the bootstrap marker, read by every engine at its start:
//! GET /api/v1/namespaces/<ns>/configmaps/<MFDK_MARKER>
//!   data.timing: the set's starting timing, JSON   404: absent
//!   data.uid other than the identity: an earlier instance's, absent
//! and created by slot 0 on an empty store, or a singleton, that found
//! none:
//! POST /api/v1/namespaces/<ns>/configmaps  name: MFDK_MARKER, data.uid,
//!   data.timing, an owner reference to MFDK_CONFIG_MAP
//!   201: created, the first start   409: present, a restart
//! where the marker present is an earlier instance's:
//! DELETE /api/v1/namespaces/<ns>/configmaps/<MFDK_MARKER>
//!   preconditions.uid: the marker read; then the POST once more,
//!   as where the marker is gone by the read after the 409
//! ```

use std::io;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::crypto::CryptoProvider;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use crate::baseline::revision_digest;
use crate::contact::Timing;
use crate::depart::Api;

/// Where Kubernetes mounts a pod's service account; `MFDK_SERVICE_ACCOUNT`
/// names another directory.
pub const SERVICE_ACCOUNT: &str = "/var/run/secrets/kubernetes.io/serviceaccount";

/// The largest answer read, headers included.
const MAX_ANSWER: u64 = 1 << 20;

/// How long a request may take, from the connect to the end of its
/// answer.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// How long after a StatefulSet's status that lags its spec it is read
/// again.
const STATUS_POLL: Duration = Duration::from_millis(50);

/// How long a pod a revert left behind stays not ready before the engine
/// leader deletes it, in ns.
pub const T_DEL: u64 = 30_000_000_000;

/// The API server and what the voter reads from it.
pub struct Kube {
    /// `host:port`.
    addr: String,
    host: ServerName<'static>,
    tls: TlsConnector,
    /// The service account token's file.
    token: String,
    namespace: String,
    /// The pod's StatefulSet.
    set: String,
    /// The pod's `controller-revision-hash`.
    revision: String,
    ordinal: u32,
    /// The bootstrap marker ConfigMap's name, `MFDK_MARKER`.
    marker: Option<String>,
    /// The release's config ConfigMap, `MFDK_CONFIG_MAP`, whose UID is
    /// the instance's identity, and that UID once read.
    config: Option<String>,
    identity: tokio::sync::OnceCell<String>,
}

impl Kube {
    /// The API of the pod `var` describes, `None` outside a cluster, where
    /// `KUBERNETES_SERVICE_HOST` is unset. A pod name without an ordinal,
    /// another variable unset, or a CA it cannot read is an error.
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
            token: file("token"),
            namespace,
            set,
            revision: need("MFDK_REVISION")?,
            ordinal,
            marker: var("MFDK_MARKER"),
            config: var("MFDK_CONFIG_MAP"),
            identity: tokio::sync::OnceCell::new(),
        }))
    }

    /// What the API says of the pod's StatefulSet now. One that is gone was
    /// deleted, its pods after it. The controller deletes a roll's first pod
    /// before it writes the update revision to the status, so a status of an
    /// earlier generation than the spec is read again, for at most 10 s,
    /// unless the spec alone says the pod stops.
    pub async fn statefulset(&self) -> io::Result<Api> {
        let end = tokio::time::Instant::now() + REQUEST_TIMEOUT;
        loop {
            let (api, observed) = self.read_statefulset().await?;
            if observed || api.replicas == 0 || api.deleting {
                return Ok(api);
            }
            if tokio::time::Instant::now() >= end {
                let e = "the StatefulSet's status is behind its spec";
                return Err(io::Error::new(io::ErrorKind::TimedOut, e));
            }
            tokio::time::sleep(STATUS_POLL).await;
        }
    }

    /// One read of the pod's StatefulSet, and whether its status is of its
    /// spec's generation.
    async fn read_statefulset(&self) -> io::Result<(Api, bool)> {
        let (status, body) = self.request("GET", &self.set_path(&self.set), "").await?;
        if status == 404 {
            let gone = Api {
                current: true,
                replicas: 0,
                ordinal: self.ordinal,
                deleting: true,
            };
            return Ok((gone, true));
        }
        let set = json(ok(status, body)?)?;
        let missing = |name: &str| io::Error::other(format!("the StatefulSet has no {name}"));
        let replicas = set["spec"]["replicas"].as_u64();
        let update = set["status"]["updateRevision"].as_str();
        let observed =
            set["status"]["observedGeneration"].as_u64() >= set["metadata"]["generation"].as_u64();
        let api = Api {
            current: update.ok_or_else(|| missing("status.updateRevision"))? == self.revision,
            replicas: u32::try_from(replicas.ok_or_else(|| missing("spec.replicas"))?)
                .unwrap_or(u32::MAX),
            ordinal: self.ordinal,
            deleting: !set["metadata"]["deletionTimestamp"].is_null(),
        };
        Ok((api, observed))
    }

    /// The digest of the revision the pod's StatefulSet moves its pods to.
    pub async fn target(&self) -> io::Result<u64> {
        let (_, update, _) = self.revisions(&self.set).await?;
        Ok(revision_digest(&update))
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

    /// Deletes the object at `path`, a pod with its own grace, only while
    /// its uid is `uid`. Whether it deleted it: an object gone or replaced
    /// is not.
    async fn delete(&self, path: &str, uid: &str) -> io::Result<bool> {
        let body = serde_json::json!({"preconditions": {"uid": uid}}).to_string();
        let (status, answer) = self.request("DELETE", path, &body).await?;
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
    /// JSON `body`, none if empty, within [`REQUEST_TIMEOUT`].
    async fn request(&self, method: &str, path: &str, body: &str) -> io::Result<(u16, Vec<u8>)> {
        let answer = tokio::time::timeout(REQUEST_TIMEOUT, self.exchange(method, path, body));
        answer.await.unwrap_or_else(|_| {
            let e = format!("{method} {path}: no answer within {REQUEST_TIMEOUT:?}");
            Err(io::Error::new(io::ErrorKind::TimedOut, e))
        })
    }

    async fn exchange(&self, method: &str, path: &str, body: &str) -> io::Result<(u16, Vec<u8>)> {
        let token = std::fs::read_to_string(&self.token)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", self.token)))?;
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
            self.addr,
            token.trim()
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

/// The set's bootstrap marker: what tells slot 0 on an empty store the
/// set's first start from a later one, as the empty store cannot, and
/// what carries the values the set started with past the loss of every
/// store. Slot 0 creates it and initialises the set alone; finding it
/// present, it joins like any other slot. A singleton creates one too,
/// and a later start of it takes the values it carries.
pub trait Marker {
    /// What the marker holds.
    fn read(&self) -> impl Future<Output = io::Result<Found>> + Send;
    /// Creates the marker carrying `starting` unless it is present;
    /// whether this call created it.
    fn claim(&self, starting: &Starting) -> impl Future<Output = io::Result<bool>> + Send;
}

/// What a read of the bootstrap marker found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Found {
    /// No marker: the set has not started.
    #[default]
    Absent,
    /// The marker of this instance, and the values it carries; `None` for
    /// one without.
    Present(Option<Starting>),
}

/// The values a set or a singleton started with, from the first read of
/// its inputs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Starting {
    pub timing: Timing,
    /// The inputs absent at the end of the first read's wait, which keep
    /// the default floor for the instance's life.
    pub default_floor: Vec<String>,
}

/// The marker's data keys: the starting timing, and the names of the
/// inputs on the default floor, each as JSON.
const TIMING_KEY: &str = "timing";
const DEFAULT_FLOOR_KEY: &str = "defaultFloor";

/// The marker's data key holding the UID of the instance that created it.
const UID_KEY: &str = "uid";

impl Kube {
    fn marker_name(&self) -> io::Result<&str> {
        self.marker
            .as_deref()
            .ok_or_else(|| io::Error::other("MFDK_MARKER is not set"))
    }

    fn config_name(&self) -> io::Result<&str> {
        self.config
            .as_deref()
            .ok_or_else(|| io::Error::other("MFDK_CONFIG_MAP is not set"))
    }

    fn marker_path(&self) -> io::Result<String> {
        let name = self.marker_name()?;
        Ok(format!(
            "/api/v1/namespaces/{}/configmaps/{name}",
            self.namespace
        ))
    }

    /// The instance's identity: the UID of the release's config
    /// ConfigMap, which every install creates anew and an upgrade keeps.
    async fn identity(&self) -> io::Result<&str> {
        let read = || async {
            let path = format!(
                "/api/v1/namespaces/{}/configmaps/{}",
                self.namespace,
                self.config_name()?
            );
            let map = self.get(&path).await?;
            let uid = map["metadata"]["uid"].as_str();
            let uid = uid.ok_or_else(|| io::Error::other(format!("{path}: no metadata.uid")));
            uid.map(str::to_owned)
        };
        self.identity
            .get_or_try_init(read)
            .await
            .map(String::as_str)
    }

    /// The marker ConfigMap, `None` where none exists.
    async fn marker_map(&self) -> io::Result<Option<Value>> {
        let (status, answer) = self.request("GET", &self.marker_path()?, "").await?;
        match status {
            404 => Ok(None),
            _ => json(ok(status, answer)?).map(Some),
        }
    }
}

impl Marker for Kube {
    /// Reads the ConfigMap `MFDK_MARKER` names in the pod's namespace; a
    /// value it carries that does not decode is an error. A marker an
    /// earlier instance under the same name created, of another identity,
    /// is absent.
    async fn read(&self) -> io::Result<Found> {
        let identity = self.identity().await?;
        let Some(map) = self.marker_map().await? else {
            return Ok(Found::Absent);
        };
        let data = &map["data"];
        if data[UID_KEY] != identity {
            return Ok(Found::Absent);
        }
        let Some(timing) = data[TIMING_KEY].as_str() else {
            return Ok(Found::Present(None));
        };
        let default_floor = match data[DEFAULT_FLOOR_KEY].as_str() {
            Some(names) => serde_json::from_str(names)?,
            None => Vec::new(),
        };
        Ok(Found::Present(Some(Starting {
            timing: serde_json::from_str(timing)?,
            default_floor,
        })))
    }

    /// Creates the ConfigMap `MFDK_MARKER` names in the pod's namespace,
    /// owned by the release's config ConfigMap so that the garbage
    /// collector deletes it with the release; either variable unset is an
    /// error. A marker present of an earlier instance is deleted on its
    /// own UID first, so that a create conflicts only with this
    /// instance's; one gone after the conflict is created once more.
    async fn claim(&self, starting: &Starting) -> io::Result<bool> {
        let identity = self.identity().await?;
        let body = serde_json::json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {
                "name": self.marker_name()?,
                "ownerReferences": [{
                    "apiVersion": "v1",
                    "kind": "ConfigMap",
                    "name": self.config_name()?,
                    "uid": identity,
                }],
            },
            "data": {
                UID_KEY: identity,
                TIMING_KEY: serde_json::to_string(&starting.timing)?,
                DEFAULT_FLOOR_KEY: serde_json::to_string(&starting.default_floor)?,
            },
        })
        .to_string();
        let path = format!("/api/v1/namespaces/{}/configmaps", self.namespace);
        let mut answer = self.request("POST", &path, &body).await?;
        if answer.0 == 409 {
            // The collector may delete an earlier instance's marker
            // between the POST and this read.
            match self.marker_map().await? {
                Some(marker) if marker["data"][UID_KEY] == identity => {}
                earlier => {
                    if let Some(earlier) = earlier {
                        let uid = earlier["metadata"]["uid"].as_str().unwrap_or_default();
                        self.delete(&self.marker_path()?, uid).await?;
                    }
                    answer = self.request("POST", &path, &body).await?;
                }
            }
        }
        let (status, answer) = answer;
        match status {
            201 => Ok(true),
            409 => Ok(false),
            _ => ok(status, answer).map(|_| false),
        }
    }
}

/// A marker in memory: absent until the first claim. Outside a cluster
/// nothing durable holds one, so every process starts with it absent;
/// tests share one across the starts of a slot.
///
/// ```
/// use mfdk_replica::contact::Timing;
/// use mfdk_replica::kube::{Found, Marker, Memory, Starting};
/// let marker = Memory::default();
/// let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
/// let first = Starting {
///     timing: Timing { w: 8, g: 6, d: 10, m: 40, cap: 100 },
///     default_floor: vec!["key".into()],
/// };
/// assert_eq!(rt.block_on(marker.read()).unwrap(), Found::Absent);
/// assert!(rt.block_on(marker.claim(&first)).unwrap(), "created");
/// let second = Starting { timing: Timing { m: 1, ..first.timing }, default_floor: vec![] };
/// assert!(!rt.block_on(marker.claim(&second)).unwrap(), "present");
/// assert_eq!(rt.block_on(marker.read()).unwrap(), Found::Present(Some(first)));
/// ```
#[derive(Clone, Default)]
pub struct Memory(Arc<std::sync::Mutex<Found>>);

impl Memory {
    fn found(&self) -> std::sync::MutexGuard<'_, Found> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Marker for Memory {
    async fn read(&self) -> io::Result<Found> {
        Ok(self.found().clone())
    }

    async fn claim(&self, starting: &Starting) -> io::Result<bool> {
        let mut found = self.found();
        let created = *found == Found::Absent;
        if created {
            *found = Found::Present(Some(starting.clone()));
        }
        Ok(created)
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
/// not ready for `t_del` ([`T_DEL`]), the leader reads its set and the
/// pod again and deletes it, with the pod's own grace and
/// `preconditions.uid` set to the pod it judged, so a stale judgement
/// never deletes its successor. It covers the pods `<set>-<ordinal>` of
/// each set, below the set's replicas.
pub struct Remedy {
    sets: Vec<String>,
    /// In ns.
    t_del: u64,
    /// Each pod judged left behind, by uid, and since when.
    behind: Vec<(String, u64)>,
}

impl Remedy {
    pub fn new(sets: Vec<String>, t_del: u64) -> Remedy {
        Remedy {
            sets,
            t_del,
            behind: Vec::new(),
        }
    }

    /// Forgets every judgement, for a voter that does not lead.
    pub fn forget(&mut self) {
        self.behind.clear();
    }

    /// One turn at `now`, a monotonic time in ns: returns the pods it
    /// deleted and the API errors. Each set is judged on its own; one
    /// whose reads failed keeps no judgement, so its pods' `t_del`
    /// starts again.
    pub async fn turn(&mut self, kube: &Kube, now: u64) -> (Vec<String>, Vec<io::Error>) {
        let (mut behind, mut deleted, mut failed) = (Vec::new(), Vec::new(), Vec::new());
        for set in &self.sets {
            let mut judged = Vec::new();
            match self.judge(kube, set, now, &mut judged, &mut deleted).await {
                Ok(()) => behind.append(&mut judged),
                Err(e) => failed.push(io::Error::new(e.kind(), format!("{set}: {e}"))),
            }
        }
        self.behind = behind;
        (deleted, failed)
    }

    /// Judges the pods of `set` at `now` into `behind`, and deletes each
    /// left behind for `t_del` into `deleted`.
    async fn judge(
        &self,
        kube: &Kube,
        set: &str,
        now: u64,
        behind: &mut Vec<(String, u64)>,
        deleted: &mut Vec<String>,
    ) -> io::Result<()> {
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
            if now.saturating_sub(since) < self.t_del {
                continue;
            }
            let (current, update, _) = kube.revisions(set).await?;
            let again = kube.pod(&name).await?;
            if again.is_some_and(|p| p.uid == pod.uid && left_behind(&current, &update, &p))
                && kube.delete(&kube.pod_path(&name), &pod.uid).await?
            {
                deleted.push(name);
            }
        }
        Ok(())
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
    use crate::depart::{Class, classify};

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
    /// a read of the release's config ConfigMap `tc-config` with the UID
    /// [`IDENTITY`], and each other request with what `answer` returns for
    /// its method and path, chunked. Returns the variables a pod of
    /// StatefulSet `tc` in namespace `ns` has, and the requests.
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
                let (status, body) = match line.as_str() {
                    "GET /api/v1/namespaces/ns/configmaps/tc-config" => {
                        (200, format!(r#"{{"metadata":{{"uid":"{IDENTITY}"}}}}"#))
                    }
                    line => answer(line),
                };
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
                "MFDK_MARKER" => "tc-bootstrap".into(),
                "MFDK_CONFIG_MAP" => "tc-config".into(),
                _ => return None,
            })
        };
        (var, requests)
    }

    fn provider() -> Arc<CryptoProvider> {
        #[expect(
            deprecated,
            reason = "deprecated for lacking post-quantum key exchange; ring builds with a C compiler alone"
        )]
        Arc::new(tokio_rustls::rustls::crypto::ring::default_provider())
    }

    // The read sends the service account's token to the API server the
    // CA vouches for, and takes the StatefulSet's replicas, its update
    // revision against the pod's own and whether it is being deleted. The
    // token is read for each request: the kubelet rotates it in place.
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
        std::fs::write(dir.path().join("token"), "rotated\n").unwrap();
        let deleting = Api {
            current: true,
            deleting: true,
            ..roll
        };
        assert_eq!(kube.statefulset().await.unwrap(), deleting);
        let requests = requests.lock().unwrap();
        for (request, token) in requests.iter().zip(["secret", "rotated"]) {
            assert!(
                request.starts_with("GET /apis/apps/v1/namespaces/ns/statefulsets/tc HTTP/1.1\r\n"),
                "{request}"
            );
            let bearer = format!("\r\nAuthorization: Bearer {token}\r\n");
            assert!(request.contains(&bearer), "{request}");
        }
        assert_eq!(requests.len(), 2);
    }

    // The controller deletes a roll's first pod before it writes the update
    // revision to the status. Read in between, the status still names the
    // pod's own revision: taken as it is, the roll would pass for an
    // eviction, which no gate holds. A stop does not wait for the status.
    #[tokio::test]
    async fn a_roll_whose_status_is_late_is_no_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let answers = Mutex::new(vec![
            r#"{"metadata":{"generation":3},"spec":{"replicas":0},
                "status":{"observedGeneration":2,"updateRevision":"tc-2"}}"#,
            r#"{"metadata":{"generation":2},"spec":{"replicas":2},
                "status":{"observedGeneration":2,"updateRevision":"tc-1"}}"#,
            r#"{"metadata":{"generation":2},"spec":{"replicas":2},
                "status":{"observedGeneration":1,"updateRevision":"tc-1"}}"#,
            r#"{"metadata":{"generation":2},"spec":{"replicas":3},
                "status":{"observedGeneration":2,"updateRevision":"tc-2"}}"#,
            r#"{"metadata":{"generation":2},"spec":{"replicas":3},
                "status":{"observedGeneration":1,"updateRevision":"tc-1"}}"#,
        ]);
        let answer = move |_: &str| (200, answers.lock().unwrap().pop().unwrap().to_owned());
        let (var, _requests) = api(dir.path(), answer).await;
        let kube = Kube::from_env(var, provider()).unwrap().unwrap();
        for class in [Class::Roll, Class::ScaleIn, Class::Stop] {
            let read = kube.statefulset().await.unwrap();
            assert_eq!(classify(Some(&read), false), class);
        }
    }

    // A status that does not catch up within the classifier's budget leaves
    // the departure unknown, which waits at the gate.
    #[tokio::test]
    async fn a_status_that_stays_late_leaves_the_departure_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let late = r#"{"metadata":{"generation":2},"spec":{"replicas":3},
            "status":{"observedGeneration":1,"updateRevision":"tc-1"}}"#;
        let (var, _requests) = api(dir.path(), move |_| (200, late.to_owned())).await;
        let kube = Kube::from_env(var, provider()).unwrap().unwrap();
        let budget = Duration::from_nanos(crate::depart::CLASSIFY_BUDGET);
        let read = tokio::time::timeout(budget, kube.statefulset()).await;
        let class = classify(read.ok().map(Result::unwrap).as_ref(), false);
        assert_eq!(class, Class::Unknown);
        assert!(class.gated());
    }

    // An uninstall that deletes in the background removes the StatefulSet
    // before its pods: they stop, rather than waiting at the gate. An
    // answer that is refused says nothing of the kind.
    #[tokio::test]
    async fn a_statefulset_that_is_gone_was_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let answers = Mutex::new(vec![403, 404]);
        let answer = move |_: &str| (answers.lock().unwrap().pop().unwrap(), "{}".to_owned());
        let (var, _requests) = api(dir.path(), answer).await;
        let kube = Kube::from_env(var, provider()).unwrap().unwrap();
        let gone = kube.statefulset().await.unwrap();
        assert_eq!(classify(Some(&gone), false), Class::Stop);
        assert!(kube.statefulset().await.is_err());
    }

    // Slot 0 creates the marker once, carrying the starting timing and the
    // instance's identity, owned by the release's config ConfigMap: the
    // API server's 201 is a first start, its 409 a marker of this
    // instance another start created, and anything else an error, never
    // taken for either. The identity is read once.
    #[tokio::test]
    async fn the_marker_is_created_once_and_found_present_after() {
        let dir = tempfile::tempdir().unwrap();
        let answers = Mutex::new(vec![(500, "{}"), (409, "{}"), (201, "{}")]);
        let answer = move |line: &str| match line {
            "POST /api/v1/namespaces/ns/configmaps" => {
                let (status, body) = answers.lock().unwrap().pop().unwrap();
                (status, body.to_owned())
            }
            _ => (200, format!(r#"{{"data":{{"uid":"{IDENTITY}"}}}}"#)),
        };
        let (var, requests) = api(dir.path(), answer).await;
        let kube = Kube::from_env(var, provider()).unwrap().unwrap();
        let starting = starting();
        assert!(kube.claim(&starting).await.unwrap(), "created");
        assert!(!kube.claim(&starting).await.unwrap(), "present");
        assert!(kube.claim(&starting).await.is_err(), "a server error");
        let requests = requests.lock().unwrap();
        let lines: Vec<_> = requests
            .iter()
            .map(|r| r.split("\r\n").next().unwrap())
            .collect();
        let config = "GET /api/v1/namespaces/ns/configmaps/tc-config HTTP/1.1";
        let post = "POST /api/v1/namespaces/ns/configmaps HTTP/1.1";
        let marker = "GET /api/v1/namespaces/ns/configmaps/tc-bootstrap HTTP/1.1";
        assert_eq!(lines, [config, post, post, marker, post]);
        let request = &requests[1];
        let body = &request[request.find("\r\n\r\n").unwrap() + 4..];
        let body: Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["kind"], "ConfigMap");
        assert_eq!(body["metadata"]["name"], "tc-bootstrap");
        let owner = serde_json::json!([
            {"apiVersion": "v1", "kind": "ConfigMap", "name": "tc-config", "uid": IDENTITY}
        ]);
        assert_eq!(body["metadata"]["ownerReferences"], owner);
        let data = &body["data"];
        assert_eq!(data["uid"], IDENTITY);
        let timing = data["timing"].as_str().unwrap();
        assert_eq!(serde_json::from_str::<Timing>(timing).unwrap(), TIMING);
        assert_eq!(data["defaultFloor"], r#"["key"]"#);
    }

    /// The UID of the release's config ConfigMap the API server answers.
    const IDENTITY: &str = "4c3f0a52-instance";

    const TIMING: Timing = Timing {
        w: 8_000_000,
        g: 6_000_000,
        d: 10_000_000,
        m: 40_000_000,
        cap: 100_000_000,
    };

    fn starting() -> Starting {
        Starting {
            timing: TIMING,
            default_floor: vec!["key".into()],
        }
    }

    // Every engine reads the marker at its start: 404 is a set not
    // started, as is a marker of an earlier instance, another identity or
    // none; a marker of this instance may carry no timing, one without
    // the default-floor key no input on it, and a value that does not
    // decode, or a server error, is an error.
    #[tokio::test]
    async fn the_marker_read_gives_its_starting_values() {
        let dir = tempfile::tempdir().unwrap();
        let timing = serde_json::to_string(&TIMING).unwrap();
        let earlier = |uid: Option<&str>| {
            let mut data = serde_json::json!({"timing": timing});
            if let Some(uid) = uid {
                data["uid"] = uid.into();
            }
            (200, serde_json::json!({ "data": data }).to_string())
        };
        let carried = |default: Option<&str>| {
            let mut data = serde_json::json!({"timing": timing, "uid": IDENTITY});
            if let Some(names) = default {
                data["defaultFloor"] = names.into();
            }
            (200, serde_json::json!({ "data": data }).to_string())
        };
        let answers = Mutex::new(vec![
            (500, "{}".to_owned()),
            carried(Some("key")),
            (
                200,
                format!(r#"{{"data":{{"timing":"{{}}","uid":"{IDENTITY}"}}}}"#),
            ),
            (200, format!(r#"{{"data":{{"uid":"{IDENTITY}"}}}}"#)),
            carried(None),
            carried(Some(r#"["key"]"#)),
            earlier(None),
            earlier(Some("4c3f0a52-earlier")),
            (404, "{}".to_owned()),
        ]);
        let answer = move |_: &str| answers.lock().unwrap().pop().unwrap();
        let (var, requests) = api(dir.path(), answer).await;
        let kube = Kube::from_env(var, provider()).unwrap().unwrap();
        assert_eq!(kube.read().await.unwrap(), Found::Absent);
        assert_eq!(
            kube.read().await.unwrap(),
            Found::Absent,
            "another identity"
        );
        assert_eq!(kube.read().await.unwrap(), Found::Absent, "no identity");
        assert_eq!(kube.read().await.unwrap(), Found::Present(Some(starting())));
        let none = Starting {
            timing: TIMING,
            default_floor: vec![],
        };
        assert_eq!(kube.read().await.unwrap(), Found::Present(Some(none)));
        assert_eq!(kube.read().await.unwrap(), Found::Present(None));
        assert!(kube.read().await.is_err(), "an undecodable timing");
        assert!(kube.read().await.is_err(), "an undecodable list");
        assert!(kube.read().await.is_err(), "a server error");
        let requests = requests.lock().unwrap();
        assert!(
            requests[1]
                .starts_with("GET /api/v1/namespaces/ns/configmaps/tc-bootstrap HTTP/1.1\r\n"),
            "{}",
            requests[1]
        );
    }

    // A reinstall under the same name meets the marker of the instance
    // before it until the garbage collector removes it. That marker is
    // absent to the read, and the create deletes it on its own UID, so
    // that it removes no marker created meanwhile, then creates this
    // instance's: a first start, never the earlier instance's values.
    #[tokio::test]
    async fn a_marker_of_an_earlier_instance_is_absent_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let timing = serde_json::to_string(&TIMING).unwrap();
        let earlier = serde_json::json!({
            "metadata": {"uid": "9d1e-marker"},
            "data": {"uid": "4c3f0a52-earlier", "timing": timing},
        })
        .to_string();
        let posts = Mutex::new(vec![201, 409]);
        let answer = move |line: &str| match line {
            "POST /api/v1/namespaces/ns/configmaps" => {
                (posts.lock().unwrap().pop().unwrap(), "{}".to_owned())
            }
            "DELETE /api/v1/namespaces/ns/configmaps/tc-bootstrap" => (200, "{}".to_owned()),
            _ => (200, earlier.clone()),
        };
        let (var, requests) = api(dir.path(), answer).await;
        let kube = Kube::from_env(var, provider()).unwrap().unwrap();
        assert_eq!(kube.read().await.unwrap(), Found::Absent);
        assert!(kube.claim(&starting()).await.unwrap(), "created");
        let requests = requests.lock().unwrap();
        let lines: Vec<_> = requests
            .iter()
            .map(|r| r.split("\r\n").next().unwrap())
            .collect();
        let marker = "/api/v1/namespaces/ns/configmaps/tc-bootstrap HTTP/1.1";
        let post = "POST /api/v1/namespaces/ns/configmaps HTTP/1.1";
        assert_eq!(
            lines[1..],
            [
                format!("GET {marker}"),
                post.into(),
                format!("GET {marker}"),
                format!("DELETE {marker}"),
                post.into()
            ]
        );
        let delete = &requests[4];
        let body: Value =
            serde_json::from_str(&delete[delete.find("\r\n\r\n").unwrap() + 4..]).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"preconditions": {"uid": "9d1e-marker"}})
        );
    }

    // The garbage collector removes an earlier instance's marker on a
    // schedule of its own, so it can go between the create's 409 and the
    // read after it. The create then runs once more: taking the conflict
    // for this instance's marker would leave the set waiting for one
    // nobody creates.
    #[tokio::test]
    async fn a_marker_gone_after_the_conflict_is_created_once_more() {
        let dir = tempfile::tempdir().unwrap();
        let posts = Mutex::new(vec![201, 409]);
        let answer = move |line: &str| match line {
            "POST /api/v1/namespaces/ns/configmaps" => {
                (posts.lock().unwrap().pop().unwrap(), "{}".to_owned())
            }
            _ => (404, "{}".to_owned()),
        };
        let (var, requests) = api(dir.path(), answer).await;
        let kube = Kube::from_env(var, provider()).unwrap().unwrap();
        assert!(kube.claim(&starting()).await.unwrap(), "created");
        let requests = requests.lock().unwrap();
        let lines: Vec<_> = requests
            .iter()
            .map(|r| r.split("\r\n").next().unwrap())
            .collect();
        let post = "POST /api/v1/namespaces/ns/configmaps HTTP/1.1";
        let marker = "GET /api/v1/namespaces/ns/configmaps/tc-bootstrap HTTP/1.1";
        assert_eq!(lines[1..], [post, marker, post]);
    }

    // A request the API server takes and never answers ends at
    // REQUEST_TIMEOUT with an error, so the remedy's next turn runs.
    #[tokio::test(start_paused = true)]
    async fn a_request_without_an_answer_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let (var, _) = api(dir.path(), |_| (200, String::new())).await;
        let mute = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = mute.local_addr().unwrap().port().to_string();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((tcp, _)) = mute.accept().await {
                held.push(tcp);
            }
        });
        let var = move |n: &str| match n {
            "KUBERNETES_SERVICE_PORT" => Some(port.clone()),
            _ => var(n),
        };
        let kube = Kube::from_env(var, provider()).unwrap().unwrap();
        let read = tokio::time::timeout(2 * REQUEST_TIMEOUT, kube.statefulset());
        let e = read.await.expect("bounded").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{e}");
    }

    const SETS: &str = "GET /apis/apps/v1/namespaces/ns/statefulsets/";
    const PODS: &str = "GET /api/v1/namespaces/ns/pods/";

    fn set(current: &str, update: &str, replicas: u32) -> (u16, String) {
        let status = format!(r#""currentRevision":"{current}","updateRevision":"{update}""#);
        let set = format!(r#"{{"spec":{{"replicas":{replicas}}},"status":{{{status}}}}}"#);
        (200, set)
    }

    fn pod(uid: &str, revision: &str, ready: bool, deleting: bool) -> (u16, String) {
        let deleting = match deleting {
            true => r#","deletionTimestamp":"2026-01-01T00:00:00Z""#,
            false => "",
        };
        let meta = format!(
            r#""uid":"{uid}","labels":{{"controller-revision-hash":"{revision}"}}{deleting}"#
        );
        let ready = match ready {
            true => "True",
            false => "False",
        };
        let ready = format!(r#""conditions":[{{"type":"Ready","status":"{ready}"}}]"#);
        (
            200,
            format!(r#"{{"metadata":{{{meta}}},"status":{{{ready}}}}}"#),
        )
    }

    /// The DELETEs among `requests`.
    fn deletes(requests: &Requests) -> Vec<String> {
        let requests = requests.lock().unwrap();
        let deletes = requests.iter().filter(|r| r.starts_with("DELETE "));
        deletes.cloned().collect()
    }

    /// The remedy over the engines' set `tc` and the witness's `tc-w`, at
    /// the API server `answer` gives.
    async fn remedy(
        dir: &std::path::Path,
        answer: impl Fn(&str) -> (u16, String) + Send + Sync + 'static,
    ) -> (Remedy, Kube, Requests) {
        let (var, requests) = api(dir, answer).await;
        let kube = Kube::from_env(var, provider()).unwrap().unwrap();
        let sets = ["tc", "tc-w"].map(str::to_owned).to_vec();
        (Remedy::new(sets, T_DEL), kube, requests)
    }

    // A revert made the witness set's revisions equal again, and its pod
    // stayed on the reverted revision, not ready: the remedy deletes it
    // once T_DEL passed since it first judged so, and only the pod with
    // the uid it judged. An engine pod that is ready, one still starting
    // on the update revision, one already deleting, or one of a set in a
    // forward roll, stays.
    #[tokio::test]
    async fn the_remedy_deletes_a_pod_a_revert_left_behind() {
        let dir = tempfile::tempdir().unwrap();
        let answer = |line: &str| match line {
            l if l == format!("{SETS}tc") => set("tc-1", "tc-1", 3),
            l if l == format!("{SETS}roll") => set("roll-1", "roll-2", 1),
            l if l == format!("{SETS}gone") => set("g-1", "g-1", 1),
            l if l == format!("{SETS}tc-w") => set("w-1", "w-1", 1),
            l if l == format!("{PODS}tc-0") => pod("e0", "tc-1", true, false),
            l if l == format!("{PODS}tc-1") => pod("e1", "tc-0", true, false),
            l if l == format!("{PODS}tc-2") => pod("e2", "tc-1", false, false),
            l if l == format!("{PODS}roll-0") => pod("r0", "roll-1", false, false),
            l if l == format!("{PODS}gone-0") => pod("g0", "g-2", false, true),
            l if l == format!("{PODS}tc-w-0") => pod("w0", "w-2", false, false),
            "DELETE /api/v1/namespaces/ns/pods/tc-w-0" => (200, "{}".into()),
            _ => (404, String::new()),
        };
        let (var, requests) = api(dir.path(), answer).await;
        let kube = Kube::from_env(var, provider()).unwrap().unwrap();
        let sets = ["tc", "roll", "gone", "tc-w"].map(str::to_owned).to_vec();
        let mut remedy = Remedy::new(sets, T_DEL);
        let t0 = 7;
        let nothing = (Vec::new(), Vec::new());
        let turn = |r: (Vec<String>, Vec<io::Error>)| (r.0, r.1.len());
        assert_eq!(turn(remedy.turn(&kube, t0).await), (Vec::new(), 0));
        assert!(deletes(&requests).is_empty());
        let before = remedy.turn(&kube, t0 + T_DEL - 1).await;
        assert_eq!(turn(before), turn(nothing));
        let at = remedy.turn(&kube, t0 + T_DEL).await;
        assert_eq!(turn(at), (vec!["tc-w-0".to_owned()], 0));
        let deleted = deletes(&requests);
        assert_eq!(deleted.len(), 1, "{deleted:#?}");
        assert!(deleted[0].starts_with("DELETE /api/v1/namespaces/ns/pods/tc-w-0 HTTP/1.1\r\n"));
        assert!(deleted[0].ends_with("\r\n\r\n{\"preconditions\":{\"uid\":\"w0\"}}"));
        // A voter that stops leading forgets, and judges anew.
        remedy.forget();
        let (deleted, _) = remedy.turn(&kube, t0 + 2 * T_DEL).await;
        assert!(deleted.is_empty());
    }

    // The judgement belongs to the pod's uid: a pod replaced under the
    // same name before T_DEL is judged from its own first sight.
    #[tokio::test]
    async fn a_replaced_pod_is_judged_anew() {
        let dir = tempfile::tempdir().unwrap();
        let uid = Arc::new(Mutex::new("w0"));
        let now = uid.clone();
        let answer = move |line: &str| match line {
            l if l == format!("{SETS}tc") => set("tc-1", "tc-1", 0),
            l if l == format!("{SETS}tc-w") => set("w-1", "w-1", 1),
            l if l == format!("{PODS}tc-w-0") => pod(&now.lock().unwrap(), "w-2", false, false),
            l if l.starts_with("DELETE ") => (200, "{}".into()),
            _ => (404, String::new()),
        };
        let (mut remedy, kube, requests) = remedy(dir.path(), answer).await;
        remedy.turn(&kube, 0).await;
        *uid.lock().unwrap() = "w1";
        remedy.turn(&kube, T_DEL / 2).await;
        let (deleted, _) = remedy.turn(&kube, T_DEL).await;
        assert!(deleted.is_empty(), "{deleted:?}");
        let (deleted, _) = remedy.turn(&kube, T_DEL / 2 + T_DEL).await;
        assert_eq!(deleted, ["tc-w-0"]);
        let deleted = deletes(&requests);
        assert!(deleted[0].ends_with("{\"preconditions\":{\"uid\":\"w1\"}}"));
    }

    // Before it deletes, the remedy reads the pod again: one that turned
    // ready since its first read this turn stays.
    #[tokio::test]
    async fn a_pod_ready_again_at_the_second_read_stays() {
        let dir = tempfile::tempdir().unwrap();
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let answer = move |line: &str| match line {
            l if l == format!("{SETS}tc") => set("tc-1", "tc-1", 0),
            l if l == format!("{SETS}tc-w") => set("w-1", "w-1", 1),
            l if l == format!("{PODS}tc-w-0") => {
                // Ready from the third read on: the one before the delete.
                let n = reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                pod("w0", "w-2", n >= 2, false)
            }
            l if l.starts_with("DELETE ") => (200, "{}".into()),
            _ => (404, String::new()),
        };
        let (mut remedy, kube, requests) = remedy(dir.path(), answer).await;
        remedy.turn(&kube, 0).await;
        let (deleted, failed) = remedy.turn(&kube, T_DEL).await;
        assert!(deleted.is_empty() && failed.is_empty(), "{failed:?}");
        assert!(deletes(&requests).is_empty());
    }

    // A DELETE answered 409, the pod replaced since, or 404, the pod gone,
    // deletes nothing and is no error.
    #[tokio::test]
    async fn a_delete_of_a_pod_replaced_or_gone_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let status = Arc::new(std::sync::atomic::AtomicU16::new(409));
        let answered = status.clone();
        let answer = move |line: &str| match line {
            l if l == format!("{SETS}tc") => set("tc-1", "tc-1", 0),
            l if l == format!("{SETS}tc-w") => set("w-1", "w-1", 1),
            l if l == format!("{PODS}tc-w-0") => pod("w0", "w-2", false, false),
            l if l.starts_with("DELETE ") => (
                answered.load(std::sync::atomic::Ordering::Relaxed),
                String::new(),
            ),
            _ => (404, String::new()),
        };
        let (mut remedy, kube, requests) = remedy(dir.path(), answer).await;
        remedy.turn(&kube, 0).await;
        for answer in [409, 404] {
            status.store(answer, std::sync::atomic::Ordering::Relaxed);
            let (deleted, failed) = remedy.turn(&kube, T_DEL).await;
            assert!(
                deleted.is_empty() && failed.is_empty(),
                "{answer}: {failed:?}"
            );
        }
        assert_eq!(deletes(&requests).len(), 2);
    }

    // A set whose read fails is reported and keeps no judgement, so its
    // pod's T_DEL starts again at the next turn that reads it; the other
    // set is judged meanwhile.
    #[tokio::test]
    async fn a_failed_read_drops_its_sets_judgements_and_spares_the_other_set() {
        let dir = tempfile::tempdir().unwrap();
        let failing = Arc::new(Mutex::new(""));
        let fails = failing.clone();
        let answer = move |line: &str| match line {
            l if l == format!("{SETS}{}", fails.lock().unwrap()) => (500, String::new()),
            l if l == format!("{SETS}tc") => set("tc-1", "tc-1", 0),
            l if l == format!("{SETS}tc-w") => set("w-1", "w-1", 1),
            l if l == format!("{PODS}tc-w-0") => pod("w0", "w-2", false, false),
            l if l.starts_with("DELETE ") => (200, "{}".into()),
            _ => (404, String::new()),
        };
        let (mut remedy, kube, requests) = remedy(dir.path(), answer).await;
        let reads = || {
            let requests = requests.lock().unwrap();
            let pod = format!("{PODS}tc-w-0 ");
            requests.iter().filter(|r| r.starts_with(&pod)).count()
        };
        remedy.turn(&kube, 0).await;
        *failing.lock().unwrap() = "tc";
        let (_, failed) = remedy.turn(&kube, 1).await;
        let failed: Vec<String> = failed.iter().map(|e| e.to_string()).collect();
        assert_eq!(failed, ["tc: the API answered 500"]);
        assert_eq!(reads(), 2, "the witness's set was not judged");
        *failing.lock().unwrap() = "tc-w";
        let (_, failed) = remedy.turn(&kube, 2).await;
        assert_eq!(failed.len(), 1);
        *failing.lock().unwrap() = "";
        let (deleted, _) = remedy.turn(&kube, T_DEL).await;
        assert!(deleted.is_empty(), "{deleted:?}");
        let (deleted, _) = remedy.turn(&kube, 2 * T_DEL).await;
        assert_eq!(deleted, ["tc-w-0"]);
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
