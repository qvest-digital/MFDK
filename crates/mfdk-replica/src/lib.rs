//! The replicated log of a function instance.
//!
//! One embedded openraft log per replicated component, with openraft pinned
//! at 0.9.26. Each voter keeps its log, vote and snapshot in a
//! [`store::Store`] in its pod's memory, applies committed entries to a
//! [`state::State`], and talks to the other voters over the channels of
//! [`net`] in the messages of [`wire`]. Beside the log, each voter sends
//! the others a [`report::Report`] every period over [`exchange`]; the
//! [`contact`] core reads them to fence each tick and to judge each entry's
//! apply deadline, and the [`quorum`] gate stops a leader no quorum
//! acknowledges.

pub mod admission;
pub mod baseline;
pub mod contact;
pub mod decide;
pub mod depart;
pub mod entry;
mod error;
pub mod exchange;
pub mod join;
pub mod journal;
pub mod kube;
pub mod leader;
#[cfg(test)]
#[path = "../../mfdk-obs/tests/common/logged.rs"]
mod logged;
pub mod membership;
pub mod net;
pub mod observe;
pub mod pki;
pub mod quorum;
pub mod rejoin;
pub mod report;
pub mod restart;
pub mod series;
pub mod stamp;
pub mod state;
pub mod store;
pub mod timeline;
pub mod verify;
pub mod wire;
pub mod withhold;
pub mod witness;

pub use error::Error;

/// What this build's voters share with their peers, for the roll gate.
pub const FORMATS: mfdk_obs::gate::Formats = mfdk_obs::gate::Formats {
    wire: (wire::WIRE.min, wire::WIRE.max),
    snapshot: timeline::SNAPSHOT_FORMAT,
};

/// A voter's id in the log.
pub type NodeId = u64;

/// The id of the voter of slot `slot` in its `incarnation`, in the
/// instance whose cluster id is `cluster`. A fresh incarnation draws a
/// fresh id, so it never answers as a voter that acked what it forgot.
///
/// ```
/// use mfdk_replica::node_id;
/// assert_eq!(node_id("c", "w", 1), node_id("c", "w", 1));
/// assert_ne!(node_id("c", "w", 1), node_id("c", "w", 2));
/// assert_ne!(node_id("c", "w", 1), node_id("c", "0", 1));
/// ```
pub fn node_id(cluster: &str, slot: &str, incarnation: u64) -> NodeId {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for part in [cluster.as_bytes(), slot.as_bytes()] {
        h.update((part.len() as u64).to_le_bytes());
        h.update(part);
    }
    h.update(incarnation.to_le_bytes());
    let digest = h.finalize();
    NodeId::from_le_bytes(digest[..8].try_into().expect("8 bytes"))
}

/// Another voter of the set, as `MFDK_PEERS` lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    /// Its slot; the node id of the incarnation running it is the one its
    /// `Hello` names.
    pub slot: String,
    /// Its log listener's address.
    pub log: String,
    /// Its contact listener's address.
    pub contact: String,
}

/// The voters of `list` other than slot `own`: `list` names every voter,
/// `<slot>=<log address>/<contact address>`, comma separated.
pub fn peers(list: &str, own: &str) -> Result<Vec<Peer>, String> {
    list.split(',')
        .filter(|p| !p.is_empty() && p.split_once('=').is_none_or(|(s, _)| s != own))
        .map(|p| {
            let refused = || format!("MFDK_PEERS: {p:?} is not <slot>=<log>/<contact>");
            let (slot, addrs) = p.split_once('=').ok_or_else(refused)?;
            let (log, contact) = addrs.split_once('/').ok_or_else(refused)?;
            if slot.is_empty() {
                return Err(refused());
            }
            Ok(Peer {
                slot: slot.to_owned(),
                log: log.to_owned(),
                contact: contact.to_owned(),
            })
        })
        .collect()
}

/// The cryptography every TLS connection of an engine and a witness uses.
pub fn tls_provider() -> std::sync::Arc<tokio_rustls::rustls::crypto::CryptoProvider> {
    #[expect(
        deprecated,
        reason = "deprecated for lacking post-quantum key exchange; ring builds with a C compiler alone"
    )]
    std::sync::Arc::new(tokio_rustls::rustls::crypto::ring::default_provider())
}

/// A random incarnation from the kernel, for a store that records none.
/// Before the kernel's pool is initialised, getrandom blocks and a signal
/// can interrupt it.
pub fn draw() -> u64 {
    let mut buf = [0u8; 8];
    loop {
        // SAFETY: `buf` is valid for writes of its length, and getrandom
        // writes at most that many bytes into it.
        let n = unsafe { libc::getrandom(buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n == buf.len() as isize {
            return u64::from_le_bytes(buf);
        }
        let e = std::io::Error::last_os_error();
        assert_eq!(e.kind(), std::io::ErrorKind::Interrupted, "getrandom: {e}");
    }
}

/// A voter as the log's configuration names it: where its log listens,
/// its slot, and when its incarnation started, on its own TAI clock in
/// ns. Incarnations of one slot are ordered by `incarnation_seq`.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Member {
    pub addr: String,
    pub slot: String,
    pub incarnation_seq: u64,
}

/// A group epoch above `heard`, the highest epoch heard: `heard` plus an
/// increment in [1, 2^32] taken from `random`, so an epoch is never
/// reused.
///
/// ```
/// use mfdk_replica::epoch_above;
/// assert_eq!(epoch_above(10, 0), 11);
/// assert_eq!(epoch_above(10, u64::MAX), 10 + (1 << 32));
/// ```
pub fn epoch_above(heard: u64, random: u64) -> u64 {
    heard.saturating_add(1 + random % (1 << 32))
}

/// A fresh incarnation: a random value from the kernel, started now on
/// the TAI clock.
pub fn fresh() -> store::Identity {
    store::Identity {
        incarnation: draw(),
        seq: exchange::tai_now(),
    }
}

openraft::declare_raft_types!(
    /// openraft's types for the log. An entry's body is bytes the layer
    /// above encodes.
    pub TypeConfig:
        D = Vec<u8>,
        R = (),
        Node = Member,
        SnapshotData = state::SnapshotBytes,
);

/// One voter's handle on the log.
pub type Raft = openraft::Raft<TypeConfig>;

/// The longest a follower waits without a leader before it campaigns, in ms.
const ELECTION_MAX_MS: u64 = 600;

/// openraft's configuration with the MFDK's defaults: heartbeat every
/// 100 ms, an election after 300 to 600 ms without a leader, a snapshot
/// only when asked for with `Raft::trigger().snapshot()`, as
/// [`Store::snapshot_when_due`](store::Store::snapshot_when_due) does, and
/// [`store::RETAINED`] entries kept below it.
///
/// ```
/// let config = mfdk_replica::config();
/// assert_eq!(config.heartbeat_interval, 100);
/// assert_eq!(config.snapshot_policy, openraft::SnapshotPolicy::Never);
/// assert_eq!(config.max_in_snapshot_log_to_keep, 8);
/// ```
pub fn config() -> openraft::Config {
    openraft::Config {
        cluster_name: "mfdk".into(),
        heartbeat_interval: 100,
        election_timeout_min: 300,
        election_timeout_max: ELECTION_MAX_MS,
        snapshot_policy: openraft::SnapshotPolicy::Never,
        snapshot_max_chunk_size: wire::SNAPSHOT_CHUNK as u64,
        max_in_snapshot_log_to_keep: store::RETAINED,
        ..Default::default()
    }
    .validate()
    .expect("the defaults are valid")
}
