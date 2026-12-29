//! The tick counter's binary as pods run it: in a lockstep set the
//! engines that do not start it join by replay and commit as the first
//! does, and a joiner whose store holds what the set's binary cannot read
//! exits 78.

#[path = "../../timecode/tests/process/mod.rs"]
mod process;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::process::Stdio;
use std::time::{Duration, Instant};

use mfdk_replica::entry::{Body, Entry};
use mfdk_replica::net::{self, Endpoint, Network};

use mfdk_replica::state::{State, StateMachine};
use mfdk_replica::store::{Store, store_bound};
use mfdk_replica::timeline::Commands;
use mfdk_replica::wire::{Hello, WIRE};
use mfdk_replica::{Error, Member, NodeId, Raft, TypeConfig, config};
use mfdk_time::{IndexMath, Mxl, Rate};
use mxl_sys::{LIBMXL_PATH, Libmxl};
use openraft::error::{InstallSnapshotError, RPCError, RaftError};
use openraft::network::{RPCOption, RaftNetwork, RaftNetworkFactory};
use openraft::raft::{
    AppendEntriesRequest, AppendEntriesResponse, InstallSnapshotRequest, InstallSnapshotResponse,
    VoteRequest, VoteResponse,
};
use openraft::storage::RaftStateMachine;
use openraft::{CommittedLeaderId, LogId, ServerState, SnapshotMeta};
use process::{Restarting, Set, lines, refused, wait};
use tokio::io::AsyncWriteExt;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_mfdk-example-count")
}
const DIR: &str = env!("CARGO_MANIFEST_DIR");
const FLOW: &str = "3176ecd1-9525-4b24-86e6-9c4552f7d42b";
const PORT: &str = "count";
const NAME: &str = "count";
const RESTARTED: &str = "mfdk_replica_restarted_empty_timestamp_seconds";

// Slot 0 starts the set; the other two start without the count, take a
// core from a donor, replay the ticks since and are handed the replayed
// count at a tick boundary. From there every engine commits the same
// grains, and each ends clean on a SIGTERM. An engine that exits past
// its catch-up budget, or for the restart rules, is started again, as
// its StatefulSet would: a stall of the host may end a hard-rt engine
// that way, and a restarted engine joins as the others did. Any other
// exit fails the test. Each joiner counts its join.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn engines_that_join_by_replay_commit_the_same_count() {
    let set = Set::new("join", 3, false);
    let mut run = Restarting::new(&set);
    run.join_and_commit_alike(&[1, 2], 0);
    run.tend();
    for said in &run.said[1..] {
        // An engine started again says its new address last.
        let mut at = said
            .lines()
            .filter_map(|l| l.strip_prefix("mfdk: ops listener on "));
        let completed = "mfdk_replica_resync_total{outcome=\"completed\"}";
        assert_eq!(process::series(at.next_back().unwrap(), completed), 1.0);
    }
    run.end();
}

/// What an engine says as it exits past its catch-up budget.
const STALLED: &str = "mfdk: exit 75: rejoin: tick ";

/// Has every engine of `set` run the fixture.
fn run_fixture(set: &mut Set) {
    let fixture = env!("CARGO_BIN_EXE_count-replay-fault");
    let lock = set.dir.join("lock.json");
    // The fixture's own descriptor and lock, as blessing writes them.
    let out = std::process::Command::new(fixture)
        .arg("--lock")
        .arg(&lock)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let digest = String::from_utf8(out.stdout).unwrap();
    for b in &mut set.engines {
        b.bin = fixture.into();
        b.set("MFDK_LOCK", lock.to_str().unwrap());
        b.set("MFDK_DESCRIPTOR_DIGEST", digest.trim());
    }
}

// A fault in a joiner's replay that the set does not share fails that
// attempt alone and is logged with its stage. A later attempt succeeds, and
// the joiner commits the grains the set commits.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_joiner_whose_replay_faults_logs_it_and_joins_past_it() {
    let mut set = Set::new("replay-fault", 3, false);
    run_fixture(&mut set);
    let mut run = Restarting::new(&set).resyncs();
    run.join_and_commit_alike(&[], 0);
    run.tend();
    let count = |said: &str| {
        let faulted = "mfdk: the replay faulted in process at tick ";
        said.lines().filter(|l| l.starts_with(faulted)).count()
    };
    let joined = |said: &str| said.contains("\nmfdk: joined, the replayed state taken at tick ");
    let reset =
        |said: &str| said.contains("\nmfdk: the signal state is the initial one from tick ");
    // A stall that ends every engine with a memory leaves none: each can
    // start from the initial state, one commits, and the others resync.
    // Without that no engine diverges.
    assert!(
        run.said.iter().any(|s| reset(s)) || (0..3).all(|k| run.resynced(k) == 0),
        "exits {:?}, said: {:#?}",
        run.exits,
        run.said
    );
    // Engine 0 holds the set's memory from the start: no engine resets
    // before it ended.
    assert!(
        !run.said.iter().any(|s| reset(s)) || run.said[0].contains(STALLED),
        "exits {:?}, said: {:#?}",
        run.exits,
        run.said
    );
    // An engine started again faults once more.
    let starts = |k| 1 + run.exits.iter().filter(|(j, _)| *j == k).count();
    for k in [1, 2] {
        let said = &run.said[k];
        assert!(count(said) <= starts(k), "{said}");
        assert!(reset(said) || count(said) > 0 && joined(said), "{said}");
    }
    let past = |said: &String| count(said) > 0 && joined(said);
    assert!(run.said.iter().any(past), "{:#?}", run.said);
    // Engine 0 starts the set without a replay. Started again, it joins as
    // the others do.
    assert!(count(&run.said[0]) < starts(0), "{}", run.said[0]);
    run.end();
}

// An engine with memory that missed a read lacks it for good, so it leaves
// to take the set's state.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn an_engine_that_misses_reads_is_back_without_a_container_restart() {
    back_in_its_container("diverged", process::RESYNC, |set, _| {
        fs::write(set.dir.join("miss"), "").unwrap();
    });
}

// An engine that stood still past its catch-up budget, as where its host
// stopped its CPU, joins again on its store.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn an_engine_that_stood_still_is_back_without_a_container_restart() {
    back_in_its_container("stalled", STALLED, |_, preflight| {
        let children = format!("/proc/{preflight}/task/{preflight}/children");
        let engine = fs::read_to_string(children).unwrap();
        let engine: i32 = engine.trim().parse().unwrap();
        for signal in [libc::SIGSTOP, libc::SIGCONT] {
            // SAFETY: kill reads its two integer arguments.
            assert_eq!(unsafe { libc::kill(engine, signal) }, 0);
            std::thread::sleep(Duration::from_millis(100));
        }
    });
}

/// Has engine 2 of three leave to rejoin by `leave`, given the set and the
/// process id of the engine's preflight, and say `left`. Under the image's
/// entrypoint it is back at once, three times in a row, without an end of
/// its container, which the kubelet would answer with a longer wait each
/// time. The restart record counts each rejoin under `cause`, and no two
/// engines commit another content for a tick.
fn back_in_its_container(cause: &str, left: &str, leave: impl Fn(&Set, u32)) {
    let mut set = Set::new(cause, 3, false);
    run_fixture(&mut set);
    let preflight = preflight();
    let miss = set.dir.join("miss");
    for (k, b) in set.engines.iter_mut().enumerate() {
        let log = b.dir.join("termination-log");
        fs::write(&log, "").unwrap();
        b.set("MFDK_TERMINATION_LOG", log.to_str().unwrap());
        b.args = vec![std::mem::replace(&mut b.bin, preflight.clone())];
        if k == 2 {
            b.set("MISS", miss.to_str().unwrap());
        }
    }
    let mut run = Restarting::new(&set).resyncs();
    run.join_and_commit_alike(&[], 0);
    for n in 1..=3 {
        let from = Instant::now();
        leave(&set, run.engines.0[2].0.id());
        while run.said[2].matches(left).count() < n {
            assert!(
                from.elapsed() < Duration::from_secs(60),
                "engine 2 did not leave: {}",
                run.said[2]
            );
            std::thread::sleep(Duration::from_millis(5));
            run.tend();
        }
        let since = Instant::now();
        run.join_and_commit_alike(&[2], 0);
        eprintln!("back {:?} after exit {n}", since.elapsed());
        // The bound is far below the kubelet's third wait, 20 s.
        assert!(since.elapsed() < Duration::from_secs(10), "exit {n}");
        assert!(
            run.exits.iter().all(|(k, _)| *k != 2),
            "a container ended: {:?}",
            run.exits
        );
    }
    let mut ops = (run.said[2].lines()).filter_map(|l| l.strip_prefix("mfdk: ops listener on "));
    let rejoins = format!("mfdk_replica_rejoins_total{{cause=\"{cause}\"}}");
    // A stall of the host adds to them.
    assert!(process::series(ops.next_back().unwrap(), &rejoins) >= 3.0);
    run.end();
}

/// `mfdk-preflight`, which cargo builds for its own crate's tests alone,
/// built beside this crate's binaries.
fn preflight() -> String {
    let target = std::path::Path::new(bin()).parent().unwrap();
    let mut cargo = std::process::Command::new(env!("CARGO"));
    cargo.args(["build", "-q", "--locked", "-p", "mfdk-rt"]);
    cargo.args(["--bin", "mfdk-preflight", "--target-dir"]);
    let status = cargo.arg(target.parent().unwrap()).status().unwrap();
    assert!(status.success());
    let bin = target.parent().unwrap().join("debug/mfdk-preflight");
    bin.to_str().unwrap().into()
}

// Two of three engines lose their stores at once: killed, they start
// again on fresh stores, and with the third, which kept the old group,
// form a new group by restart empty. Its `Restart` names a start tick
// every engine knows before it prepares that tick, so each resets its
// count there, and from then on all three commit the same grains. No
// bootstrap marker outlives a process outside a cluster, so the
// `Restart` carries the cause `first_start`, which exports no timestamp.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_set_that_lost_its_majority_restarts_empty_and_commits_alike() {
    let set = Set::new("empty", 3, false);
    let mut run = Restarting::new(&set).rejoins();
    run.join_and_commit_alike(&[1, 2], 0);
    for k in [1, 2] {
        let (child, _) = &mut run.engines.0[k];
        child.kill().unwrap();
        child.wait().unwrap();
        let store = set.dir.join(k.to_string());
        let _ = (fs::remove_dir_all(&store), fs::remove_file(&store));
        assert!(!store.exists());
        let mut again = set.engines[k]
            .command()
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let said = lines(&mut again);
        run.engines.0[k] = (again, said);
        run.said[k].clear();
    }
    // An engine restarted since says the address it listens on now last;
    // one between a restart and its listener answers nothing yet. Whether
    // it exports a restart empty's timestamp of any cause.
    let restarted = |said: &str| {
        use std::io::{Read, Write};
        let mut at = said
            .lines()
            .filter_map(|l| l.strip_prefix("mfdk: ops listener on "));
        let mut s = std::net::TcpStream::connect(at.next_back()?).ok()?;
        s.write_all(b"GET /metrics HTTP/1.1\r\n\r\n").ok()?;
        let mut page = String::new();
        s.read_to_string(&mut page).ok()?;
        let mut at = page.lines().filter_map(|l| {
            let at = l.strip_prefix(RESTARTED)?.split_once("} ")?.1;
            Some(at.parse::<f64>().unwrap())
        });
        Some(at.any(|at| at > 0.0))
    };
    let formed = "mfdk: restart empty: formed a new group";
    let deadline = Instant::now() + Duration::from_secs(120);
    while !run.said.iter().any(|s| s.contains(formed)) {
        assert!(
            Instant::now() < deadline,
            "a restart empty formed, exits {:?}, said: {:#?}",
            run.exits,
            run.said
        );
        run.tend();
        std::thread::sleep(Duration::from_millis(50));
    }
    // SAFETY: the path holds the domain runtime's libmxl.
    let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let mxl = Mxl::new(&libmxl);
    let from = mxl.first_index_from(Rate::new(50, 1).unwrap(), mxl.now());
    run.join_and_commit_alike(&[], from);
    for said in &run.said {
        assert_eq!(restarted(said), Some(false), "said: {said}");
    }
    run.end();
}

#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_joiner_on_a_snapshot_of_another_config_is_refused() {
    let set = Set::new("hash", 3, false);
    let other = Commands::new(BTreeMap::new(), [9; 32], Default::default()).encode();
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

// A running joiner takes its log from whoever leads it: here a peer in
// slot 0's place, over the set's TLS, whose commands are another
// instance's, under another config hash. Its log purged, the peer can hand
// the joiner only a snapshot, which the joiner's store refuses on receipt
// before writing any of it, so the joiner exits 78.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_running_joiner_sent_a_snapshot_of_another_config_exits_78() {
    let other = Commands::new(BTreeMap::new(), [9; 32], Default::default());
    refused_on_receipt("sent-snapshot", other, None, "another config hash");
}

// The same peer, its state one that takes any bytes, hands the running
// joiner an entry that does not decode; the joiner's state refuses it on
// receipt and the store stops the log, so the joiner exits 78.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_running_joiner_sent_an_entry_it_cannot_read_exits_78() {
    let entry = Some(b"short".to_vec());
    refused_on_receipt("sent-entry", Raw::default(), entry, "entry does not decode");
}

/// Starts slot 1 of a set named `name` and leads it as slot 0 on `state`:
/// with its log purged through a snapshot, or else writing `entry`. Slot 1
/// exits 78 through its stopped log, naming `cause`.
fn refused_on_receipt<S: State + Send + Sync + 'static>(
    name: &str,
    state: S,
    entry: Option<Vec<u8>>,
    cause: &str,
) {
    let set = Set::new(name, 3, false);
    let mut joiner = set.engines[1]
        .command()
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let said = lines(&mut joiner);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let purge = entry.is_none();
    let leader = runtime.block_on(lead_in_slot_0(&set, state, purge));
    if let Some(entry) = entry {
        runtime.block_on(leader.client_write(entry)).unwrap();
    }
    assert_eq!(wait(&mut joiner, Duration::from_secs(60)), Some(78));
    // The joiner exited, so its stdout is at its end.
    let said: Vec<String> = said.iter().collect();
    let line = "mfdk: exit 78: the log stopped on a refused write: ";
    let named = |l: &String| l.starts_with(line) && l.contains(cause);
    assert!(said.iter().any(named), "{said:#?}");
    runtime.block_on(leader.shutdown()).unwrap();
}

/// Leads a set of its own as slot 0 on `state`, its log purged through
/// a snapshot if `purge`, and adds slot 1 to it.
async fn lead_in_slot_0<S: State + Send + Sync + 'static>(
    set: &Set,
    state: S,
    purge: bool,
) -> Raft {
    let (acceptor, connector) = set.tls("0");
    let (id, log, _) = &set.voters[0];
    let hello = Hello {
        slot: set.seats[0].slot.clone(),
        incarnation_seq: 0,
        node: *id,
        wire: WIRE,
        digests: vec![],
        seat: Some(set.seats[0].clone()),
    };
    let (endpoint, _refusals) = Endpoint::new(hello, false);
    let store = Store::open(&set.dir.join("peer"), store_bound(1 << 20)).unwrap();
    let sm = StateMachine::new(store.clone(), state).unwrap();
    let network = Network::new(connector, endpoint.clone());
    let raft = Raft::new(*id, config().into(), network, store, sm)
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind(log).await.unwrap();
    tokio::spawn(net::serve(listener, acceptor, raft.clone(), endpoint));
    raft.initialize(BTreeSet::from([*id])).await.unwrap();
    let ten = || Some(Duration::from_secs(10));
    raft.wait(ten())
        .state(ServerState::Leader, "leads")
        .await
        .unwrap();
    if purge {
        // The leader's first entry, applied, is what the snapshot holds.
        raft.wait(ten())
            .applied_index_at_least(Some(1), "applied")
            .await
            .unwrap();
        let applied = raft.metrics().borrow().last_applied.unwrap();
        raft.trigger().snapshot().await.unwrap();
        raft.wait(ten()).snapshot(applied, "built").await.unwrap();
        raft.trigger().purge_log(applied.index).await.unwrap();
        raft.wait(ten())
            .purged(Some(applied), "purged")
            .await
            .unwrap();
    }
    let (joiner, joiner_log, _) = &set.voters[1];
    let node = Member {
        addr: joiner_log.into(),
        ..Default::default()
    };
    raft.add_learner(*joiner, node, false).await.unwrap();
    raft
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
    Result<T, RPCError<NodeId, Member, RaftError<NodeId, E>>>;

impl RaftNetworkFactory<TypeConfig> for Alone {
    type Network = Alone;

    async fn new_client(&mut self, _: NodeId, _: &Member) -> Alone {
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

// An engine killed with SIGKILL is started again with its store, as a pod
// restarted in place is, or with its store emptied, as a pod without a
// volume is. It joins again by replay, turns ready and commits alike with
// the set, whichever slot it holds. The API holds the bootstrap marker, so
// slot 0 on its emptied store starts no set alone.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_killed_engine_joins_again_in_any_slot() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for empty in [false, true] {
        let mut set = Set::new(if empty { "kill-empty" } else { "kill" }, 3, false);
        set.api(&runtime, &format!("{NAME}-1"));
        process::kill_each(&set, empty, true);
    }
}
