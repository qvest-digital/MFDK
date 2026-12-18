//! The tick counter's binary as pods run it: in a lockstep set the
//! engines that do not start it join by replay and commit as the first
//! does, and a joiner whose store holds what the set's binary cannot read
//! exits 78.

#[path = "../../timecode/tests/process/mod.rs"]
mod process;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use mfdk_replica::entry::{Body, Entry};

use mfdk_replica::state::{State, StateMachine};
use mfdk_replica::store::{Store, store_bound};
use mfdk_replica::timeline::Commands;
use mfdk_replica::{Error, NodeId, Raft, TypeConfig, config};
use openraft::error::{InstallSnapshotError, RPCError, RaftError};
use openraft::network::{RPCOption, RaftNetwork, RaftNetworkFactory};
use openraft::raft::{
    AppendEntriesRequest, AppendEntriesResponse, InstallSnapshotRequest, InstallSnapshotResponse,
    VoteRequest, VoteResponse,
};
use openraft::storage::RaftStateMachine;
use openraft::{BasicNode, CommittedLeaderId, LogId, ServerState, SnapshotMeta};
use process::{Restarting, Set, refused};
use tokio::io::AsyncWriteExt;

const BIN: &str = env!("CARGO_BIN_EXE_mfdk-example-count");
const DIR: &str = env!("CARGO_MANIFEST_DIR");
const FLOW: &str = "3176ecd1-9525-4b24-86e6-9c4552f7d42b";
const PORT: &str = "count";
const NAME: &str = "count";

// Slot 0 starts the set; the other two start without the count, take a
// core from a donor, replay the ticks since and are handed the replayed
// count at a tick boundary. From there every engine commits the same
// grains, and each ends clean on a SIGTERM. An engine that exits past
// its catch-up budget is started again, as its StatefulSet would: a
// stall of the host may end a hard-rt engine that way, and a restarted
// engine joins as the others did. Any other exit fails the test.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn engines_that_join_by_replay_commit_the_same_count() {
    let set = Set::new("join", 3, false);
    let mut run = Restarting::new(&set);
    run.join_and_commit_alike(&[1, 2]);
    run.end();
}

#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_joiner_on_a_snapshot_of_another_config_is_refused() {
    let set = Set::new("hash", 3, false);
    let other = Commands::new(BTreeMap::new(), [9; 32]).encode();
    snapshot(&set, &other);
    refused(&set.engines[1].run(), "another config hash");
}

// A snapshot whose state does not decode.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_joiner_on_a_state_that_does_not_decode_is_refused() {
    let set = Set::new("state", 3, false);
    snapshot(&set, &[0xff; 4]);
    refused(&set.engines[1].run(), "state does not decode");
}

// A log entry that does not decode.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_joiner_on_a_log_it_cannot_read_is_refused() {
    let set = Set::new("entry", 3, false);
    entry(&set, vec![0xff; 8]);
    refused(&set.engines[1].run(), "log entry does not decode");
}

// A log entry enabling a command under a digest the binary does not carry.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_joiner_on_a_command_digest_it_lacks_is_refused() {
    let set = Set::new("digest", 3, false);
    let enable = Entry {
        e_ns: 0,
        floor_ns: 0,
        body: Body::EnableCommands(vec![("set_offset".into(), [7; 32])]),
    };
    entry(&set, enable.encode().unwrap());
    refused(
        &set.engines[1].run(),
        "set_offset under a digest this build lacks",
    );
}

/// Any state at all: what a store of slot 1 holds, written as given.
#[derive(Default)]
struct Raw(Vec<u8>);

impl State for Raw {
    fn apply(&mut self, _: LogId<NodeId>, _: Option<&[u8]>) -> Result<(), Error> {
        Ok(())
    }

    fn encode(&self) -> Vec<u8> {
        self.0.clone()
    }

    fn decode(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.0 = bytes.to_vec();
        Ok(())
    }
}

/// Slot 1's store and node id.
fn slot_1(set: &Set) -> (Store, NodeId) {
    let store = Store::open(&set.dir.join("1"), store_bound(1 << 20)).unwrap();
    (store, set.voters[1].0)
}

/// Installs `state` as the snapshot slot 1's store holds.
fn snapshot(set: &Set, state: &[u8]) {
    let (store, id) = slot_1(set);
    let mut sm = StateMachine::new(store.clone(), Raw::default()).unwrap();
    let meta = SnapshotMeta {
        last_log_id: Some(LogId::new(CommittedLeaderId::new(1, id), 1)),
        snapshot_id: "1".into(),
        ..Default::default()
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut data = sm.begin_receiving_snapshot().await.unwrap();
        data.write_all(state).await.unwrap();
        data.shutdown().await.unwrap();
        sm.install_snapshot(&meta, data).await.unwrap();
    });
    assert_eq!(store.snapshot_index(), Some(1));
}

/// Commits `body` to slot 1's log, slot 1 the one voter of a set of its
/// own, as its leader.
fn entry(set: &Set, body: Vec<u8>) {
    let (store, id) = slot_1(set);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let sm = StateMachine::new(store.clone(), Raw::default()).unwrap();
        let raft = Raft::new(id, config().into(), Alone, store, sm)
            .await
            .unwrap();
        raft.initialize(BTreeSet::from([id])).await.unwrap();
        let leads = raft.wait(Some(Duration::from_secs(10)));
        leads.state(ServerState::Leader, "leads").await.unwrap();
        raft.client_write(body).await.unwrap();
        raft.shutdown().await.unwrap();
    });
}

/// The network of a set of one voter, which sends nothing.
struct Alone;

type Rpc<T, E = openraft::error::Infallible> =
    Result<T, RPCError<NodeId, BasicNode, RaftError<NodeId, E>>>;

impl RaftNetworkFactory<TypeConfig> for Alone {
    type Network = Alone;

    async fn new_client(&mut self, _: NodeId, _: &BasicNode) -> Alone {
        Alone
    }
}

impl RaftNetwork<TypeConfig> for Alone {
    async fn append_entries(
        &mut self,
        _: AppendEntriesRequest<TypeConfig>,
        _: RPCOption,
    ) -> Rpc<AppendEntriesResponse<NodeId>> {
        unreachable!("a set of one voter sends no entries")
    }

    async fn vote(&mut self, _: VoteRequest<NodeId>, _: RPCOption) -> Rpc<VoteResponse<NodeId>> {
        unreachable!("a set of one voter asks no vote")
    }

    async fn install_snapshot(
        &mut self,
        _: InstallSnapshotRequest<TypeConfig>,
        _: RPCOption,
    ) -> Rpc<InstallSnapshotResponse<NodeId>, InstallSnapshotError> {
        unreachable!("a set of one voter sends no snapshot")
    }
}
