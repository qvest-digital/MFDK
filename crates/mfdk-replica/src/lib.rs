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

use std::io::Cursor;

pub mod admission;
pub mod answer;
pub mod baseline;
pub mod contact;
pub mod decide;
pub mod depart;
pub mod entry;
mod error;
pub mod exchange;
pub mod join;
pub mod leader;
pub mod membership;
pub mod net;
pub mod observe;
pub mod quorum;
pub mod report;
pub mod stamp;
pub mod state;
pub mod store;
pub mod timeline;
pub mod verify;
pub mod wire;
pub mod withhold;

pub use error::Error;

/// A voter's id in the log.
pub type NodeId = u64;

openraft::declare_raft_types!(
    /// openraft's types for the log. An entry's body is bytes the layer
    /// above encodes.
    pub TypeConfig:
        D = Vec<u8>,
        R = (),
);

/// One voter's handle on the log.
pub type Raft = openraft::Raft<TypeConfig>;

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
        election_timeout_max: 600,
        snapshot_policy: openraft::SnapshotPolicy::Never,
        snapshot_max_chunk_size: wire::SNAPSHOT_CHUNK as u64,
        max_in_snapshot_log_to_keep: store::RETAINED,
        ..Default::default()
    }
    .validate()
    .expect("the defaults are valid")
}
