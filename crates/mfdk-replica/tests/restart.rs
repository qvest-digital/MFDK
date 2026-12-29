//! Restart empty over loopback: voters of an instance run the restart
//! rules each period over mutual TLS, and a voter the rules stop starts
//! again on its store, as its pod does.

mod common;
#[path = "../../mfdk-obs/tests/common/logged.rs"]
mod logged;
#[path = "common/port.rs"]
mod port;
#[path = "common/tls.rs"]
mod tls;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use mfdk_replica::contact::{Contact, PERIOD, Timing};
use mfdk_replica::exchange::Exchange;
use mfdk_replica::net::{Endpoint, Epochs, Network, serve};
use mfdk_replica::rejoin::Rejoin;
use mfdk_replica::report::Role;
use mfdk_replica::state::StateMachine;
use mfdk_replica::store::Store;
use mfdk_replica::wire::{Hello, WIRE};
use mfdk_replica::{Error, Member, NodeId, Raft};
use openraft::ServerState;
use openraft::Vote;
use openraft::network::{RPCOption, RaftNetwork, RaftNetworkFactory};
use openraft::raft::AppendEntriesRequest;
use tempfile::TempDir;
use tokio::task::JoinHandle;

use common::Log;
use logged::logged;
use tls::Ca;

const MS: u64 = 1_000_000;

/// The design's timing times 100, so a loaded host holds no voter
/// silent.
const TIMING: Timing = Timing {
    w: 800 * MS,
    g: 600 * MS,
    d: 1000 * MS,
    m: 0,
    cap: 8000 * MS,
};

// 60,000 report periods. It only ends a stuck test: every step waits,
// polled each period, on a state the set reaches, never on a duration,
// and a slow host takes more periods to reach the same state.
const WAIT: Duration = Duration::from_secs(60);

/// The epoch slot 0 takes at the first start.
const FIRST: u64 = 7;

/// Awaits `step` within [`WAIT`], failing as stuck on `what` past it.
async fn within<T>(what: &str, step: impl std::future::Future<Output = T>) -> T {
    use std::io::Write;

    let Ok(done) = tokio::time::timeout(WAIT, step).await else {
        let _ = writeln!(std::io::stderr(), "not within {WAIT:?}: {what}");
        panic!("not within {WAIT:?}: {what}");
    };
    done
}

/// Completes a committed joint configuration to its new half, as the
/// leader's turn in the runtime does: openraft leaves a change there when
/// its leader loses leadership before the second step, and the rules swap
/// no incarnation into a joint configuration.
async fn complete(raft: &Raft) {
    let m = raft.metrics().borrow().clone();
    let stored = &m.membership_config;
    if m.state != ServerState::Leader || m.last_applied < *stored.log_id() {
        return;
    }
    if let [_, new] = &stored.membership().get_joint_config()[..] {
        let change = raft.change_membership(new.clone(), false);
        let _ = tokio::time::timeout(Duration::from_millis(100), change).await;
    }
}

/// A slot of the instance: its store and its addresses, which a restart
/// of its pod keeps and a lost store does not.
struct Slot {
    name: &'static str,
    engine: bool,
    dir: TempDir,
    log: String,
    contact: String,
}

impl Slot {
    fn store(&self) -> Store {
        common::reopened(self.dir.path())
    }

    /// The node id and member of the incarnation `store` names, drawn if
    /// it names none.
    fn member(&self, store: &Store) -> (NodeId, Member) {
        let identity = store.identity(mfdk_replica::fresh).unwrap();
        let member = Member {
            addr: self.log.clone(),
            slot: self.name.into(),
            incarnation_seq: identity.seq,
        };
        let id = mfdk_replica::node_id("set", self.name, identity.incarnation);
        (id, member)
    }
}

/// The voter running a slot: its log, its contact exchange and the
/// restart rules, run each period until they stop it.
struct Voter {
    id: NodeId,
    raft: Raft,
    store: Store,
    exchange: Arc<Exchange>,
    server: JoinHandle<std::io::Result<()>>,
    rules: JoinHandle<Error>,
}

struct Set {
    ca: Ca,
    slots: Vec<Slot>,
    voters: Vec<Option<Voter>>,
    /// How many times the rules stopped each slot's voter.
    stopped: Vec<usize>,
    /// The rejoins by cause each slot's store made since it was last lost.
    rejoins: Vec<BTreeMap<String, u64>>,
}

impl Set {
    /// An instance of `slots`, engines but `w`, each started fresh.
    async fn new(slots: &[&'static str]) -> Set {
        let slots = slots.iter().map(|&name| Slot {
            name,
            engine: name != "w",
            dir: TempDir::new().unwrap(),
            log: port::free(),
            contact: port::free(),
        });
        let mut set = Set {
            ca: Ca::new(),
            slots: slots.collect(),
            voters: vec![],
            stopped: vec![],
            rejoins: vec![],
        };
        // A first start through the bootstrap marker, as the runtime's
        // slot 0 begins one: it takes an epoch and initialises alone, then
        // adds every other slot once it heard them all. The rules begin no
        // set, and stop nobody.
        for k in 0..set.slots.len() {
            let voter = set.start(k).await;
            set.voters.push(Some(voter));
            set.stopped.push(0);
            set.rejoins.push(BTreeMap::new());
        }
        set.bootstrap().await;
        set.until("slot 0's group holds every slot", |s| {
            s.formed() == Some(FIRST)
        })
        .await;
        assert_eq!(set.stopped, vec![0; set.slots.len()], "a first start");
        set
    }

    async fn bootstrap(&self) {
        let zero = self.voter(0);
        // Then ten periods more, so its rules read what it heard.
        within("slot 0 hears every slot", async {
            while zero.exchange.latest().len() + 1 < self.slots.len() {
                tokio::time::sleep(Duration::from_nanos(PERIOD)).await;
            }
            let heard = zero.exchange.seq();
            while zero.exchange.seq() < heard + 10 {
                tokio::time::sleep(Duration::from_nanos(PERIOD)).await;
            }
        })
        .await;
        let vote = zero.store.record().unwrap().vote;
        assert_eq!(vote, None, "slot 0 proposes nothing at a first start");
        for k in 1..self.slots.len() {
            let (id, member) = self.slots[k].member(&self.voter(k).store);
            let add = zero.raft.add_learner(id, member, true);
            within("slot 0 adds a slot", add).await.unwrap();
        }
        let all: std::collections::BTreeSet<NodeId> =
            (0..self.slots.len()).map(|k| self.voter(k).id).collect();
        // Its second step fails where `complete` took it first: the caller
        // waits on the group, not on this answer.
        let _ = within(
            "slot 0 promotes them",
            zero.raft.change_membership(all, false),
        )
        .await;
    }

    async fn start(&self, k: usize) -> Voter {
        let slot = &self.slots[k];
        let store = slot.store();
        let (id, member) = slot.member(&store);
        let seq = member.incarnation_seq;
        // Slot 0's first start, holding no restart ballot, takes the
        // marker's epoch on the store it keeps: a store opened again drops
        // an epoch it holds no records for.
        let ballot = store.record().is_some_and(|r| r.vote.is_some());
        let first = k == 0 && self.voters.is_empty() && !ballot;
        if first {
            store.take_epoch(FIRST).unwrap();
        }
        let hello = Hello {
            slot: slot.name.into(),
            incarnation_seq: seq,
            node: id,
            wire: WIRE,
            digests: vec![],
            seat: None,
        };
        let (endpoint, _) = Endpoint::new(hello, store.group_epoch().is_none());
        let endpoint = endpoint.with_epochs(Epochs::of(&store));
        let (acceptor, connector) = self.ca.tls();
        let network = Network::new(connector.clone(), endpoint.clone());
        let state = StateMachine::new(store.clone(), Log::default()).unwrap();
        let config = Arc::new(mfdk_replica::config());
        let raft = Raft::new(id, config, network, store.clone(), state)
            .await
            .unwrap();
        // The runtime takes the epoch and initialises between two periods
        // of the rules: a period between them reads slot 0 fresh with a
        // group epoch heard, and proposes.
        if first {
            let alone = BTreeMap::from([(id, member)]);
            raft.initialize(alone).await.unwrap();
            let wait = raft.wait(None);
            let leads = wait.state(ServerState::Leader, "");
            within("slot 0 leads", leads).await.unwrap();
        }
        let listener = tokio::net::TcpListener::bind(&slot.log).await.unwrap();
        let server = tokio::spawn(serve(
            listener,
            acceptor.clone(),
            raft.clone(),
            endpoint.clone(),
        ));
        let others = self.slots.iter().filter(|s| s.name != slot.name);
        let peers = others.map(|s| (s.name.into(), s.contact.clone())).collect();
        let role = match slot.engine {
            true => Role::Engine,
            false => Role::Witness,
        };
        let mut contact = Contact::new(id, role, TIMING);
        contact.set_process(store.process());
        let exchange = Exchange::start(
            contact,
            raft.clone(),
            peers,
            std::net::TcpListener::bind(&slot.contact).unwrap(),
            acceptor,
            connector,
            endpoint.clone(),
        )
        .unwrap();
        exchange.follow(&store);
        let exchange = Arc::new(exchange);
        let configured = self.slots.iter().map(|s| s.name.to_owned()).collect();
        let logs = self
            .slots
            .iter()
            .map(|s| (s.name.to_owned(), s.log.clone()));
        let mut rejoin = Rejoin::new(
            configured,
            store.clone(),
            endpoint.epochs().clone(),
            slot.name.into(),
            id,
            seq,
            slot.engine,
            logs.collect(),
            false,
        );
        let (r, x, engine) = (raft.clone(), exchange.clone(), slot.engine);
        let rules = tokio::spawn(async move {
            loop {
                if let Err(e) = rejoin.period(&r, &x).await {
                    return e;
                }
                if engine {
                    complete(&r).await;
                }
                tokio::time::sleep(Duration::from_nanos(PERIOD)).await;
            }
        });
        Voter {
            id,
            raft,
            store,
            exchange,
            server,
            rules,
        }
    }

    /// Stops slot `k`'s voter, as its pod ends; `lost` takes its store.
    async fn stop(&mut self, k: usize, lost: bool) {
        let v = self.voters[k].take().unwrap();
        v.rules.abort();
        if !v.rules.is_finished() {
            let _ = v.rules.await;
        }
        v.server.abort();
        let _ = v.server.await;
        let _ = v.raft.shutdown().await;
        let exchange = v.exchange;
        let dropped = tokio::task::spawn_blocking(move || drop(exchange));
        within("the exchange stops", dropped).await.unwrap();
        if lost {
            self.slots[k].dir = TempDir::new().unwrap();
            self.rejoins[k].clear();
        }
    }

    /// Starts again every voter the rules stopped, as its pod restarts on
    /// its store, until `done` holds.
    async fn until(&mut self, what: &str, mut done: impl FnMut(&Set) -> bool) {
        within(what, async {
            loop {
                for k in 0..self.voters.len() {
                    let ended = self.voters[k]
                        .as_ref()
                        .is_some_and(|v| v.rules.is_finished());
                    if !ended {
                        continue;
                    }
                    let rules = &mut self.voters[k].as_mut().unwrap().rules;
                    let e = rules.await.unwrap();
                    assert!(matches!(e, Error::Restarted(_)), "{e}");
                    assert_eq!(e.exit_code(), 75, "a designed rejoin");
                    assert!(e.to_string().starts_with("rejoin: rule "), "{e}");
                    // Each exit counts its cause in the record it keeps.
                    let rule = e.to_string();
                    let cause = match &rule["rejoin: rule ".len()..][..1] {
                        "4" => "form",
                        "5" => "fresh",
                        "6" => "leave",
                        other => panic!("rule {other}"),
                    };
                    *self.rejoins[k].entry(cause.into()).or_default() += 1;
                    let record = self.voter(k).store.record().unwrap();
                    assert_eq!(record.rejoins, self.rejoins[k], "{rule}");
                    self.stopped[k] += 1;
                    self.stop(k, false).await;
                    let voter = self.start(k).await;
                    self.voters[k] = Some(voter);
                }
                if done(self) {
                    return;
                }
                tokio::time::sleep(Duration::from_nanos(PERIOD)).await;
            }
        })
        .await
    }

    fn voter(&self, k: usize) -> &Voter {
        self.voters[k].as_ref().unwrap()
    }

    /// The group epoch every voter holds, if they hold one and the same,
    /// and its leader has every voter in its configuration.
    fn formed(&self) -> Option<u64> {
        let epochs: Vec<_> = (0..self.voters.len())
            .map(|k| self.voter(k).store.group_epoch())
            .collect();
        let epoch = epochs[0]?;
        let ids: std::collections::BTreeSet<NodeId> =
            (0..self.voters.len()).map(|k| self.voter(k).id).collect();
        let led = (0..self.voters.len()).any(|k| {
            let m = self.voter(k).raft.metrics().borrow().clone();
            let voters: std::collections::BTreeSet<NodeId> =
                m.membership_config.membership().voter_ids().collect();
            m.state == ServerState::Leader && voters == ids
        });
        (epochs.iter().all(|e| *e == Some(epoch)) && led).then_some(epoch)
    }

    async fn stop_all(mut self) {
        for k in 0..self.voters.len() {
            self.stop(k, false).await;
        }
    }
}

// An instance whose voters all start on empty stores forms one group of
// every slot under the rules: an engine proposes once it heard every
// slot, the others vote, and the majority forms it.
#[tokio::test(flavor = "multi_thread")]
async fn an_instance_of_empty_stores_forms_one_group_of_every_slot() {
    let mut set = Set::new(&["0", "1", "w"]).await;
    set.until("every slot is in one group", |s| s.formed().is_some())
        .await;
    set.stop_all().await;
}

// A majority of the voters lose their stores at once: each voter left
// holds a group whose configuration lost its majority, so the set restarts
// empty under a newer epoch, the voters left leaving their group to join
// fresh.
#[tokio::test(flavor = "multi_thread")]
async fn a_majority_lost_at_once_restarts_empty_at_2_plus_w() {
    if let Some(log) = logged("a_majority_lost_at_once_restarts_empty_at_2_plus_w") {
        let formed = log.of("replica.restarted_empty").pop().unwrap();
        let epoch = log.of("test.formed").swap_remove(0)["epoch"].clone();
        let msg = "restart empty: formed a new group from the configured slots";
        let expected = serde_json::json!({"msg": msg, "epoch": epoch, "cause": "majority_lost"});
        assert_eq!(formed, expected);
        let rejoin = log.of("replica.rejoin").swap_remove(0);
        let cause = rejoin["cause"].as_str().unwrap();
        assert!(cause.starts_with("rule "), "{cause}");
        let msg = format!("rejoin: {cause}");
        assert_eq!(rejoin, serde_json::json!({"msg": msg, "cause": cause}));
        return;
    }
    majority_lost(&["0", "1", "w"], &[1, 2]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_majority_lost_at_once_restarts_empty_at_n3() {
    majority_lost(&["0", "1", "2"], &[0, 2]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_majority_lost_at_once_restarts_empty_at_n5() {
    majority_lost(&["0", "1", "2", "3", "4"], &[0, 2, 4]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_majority_lost_at_once_restarts_empty_at_n7() {
    majority_lost(&["0", "1", "2", "3", "4", "5", "6"], &[0, 2, 4, 6]).await;
}

async fn majority_lost(slots: &[&'static str], lost: &[usize]) {
    let mut set = Set::new(slots).await;
    set.until("every slot is in one group", |s| s.formed().is_some())
        .await;
    let first = set.formed().unwrap();
    let left: Vec<_> = (0..slots.len()).filter(|k| !lost.contains(k)).collect();
    let before = set.stopped.clone();
    for &k in lost {
        set.stop(k, true).await;
    }
    for &k in lost {
        let voter = set.start(k).await;
        set.voters[k] = Some(voter);
    }
    set.until("the set restarts under a newer epoch", |s| {
        s.formed().is_some_and(|e| e > first)
    })
    .await;
    for k in left {
        assert!(set.stopped[k] > before[k], "slot {k} joined fresh");
    }
    // For the test that compares the records: the epoch the voters hold.
    let formed = serde_json::json!({"event": "test.formed", "epoch": set.formed()});
    println!("{formed}");
    late_append(&set, first).await;
    set.stop_all().await;
}

/// The lost group's leader, late: an AppendEntries of the old group epoch
/// at a term above every voter's reaches each voter of the new group and
/// is refused before it is decoded, so no voter takes its term.
async fn late_append(set: &Set, old: u64) {
    let epochs = Epochs::default();
    epochs.set(Some(old), old, old);
    let hello = Hello {
        slot: "late".into(),
        incarnation_seq: 0,
        node: 99,
        wire: WIRE,
        digests: vec![],
        seat: None,
    };
    let (endpoint, _) = Endpoint::new(hello, false);
    let (_, connector) = set.ca.tls();
    let mut network = Network::new(connector, endpoint.with_epochs(epochs));
    for (slot, voter) in set.slots.iter().zip(&set.voters) {
        let voter = voter.as_ref().unwrap();
        let term = voter.raft.metrics().borrow().current_term;
        let member = Member {
            addr: slot.log.clone(),
            slot: slot.name.into(),
            incarnation_seq: 0,
        };
        let mut peer = network.new_client(voter.id, &member).await;
        let rpc = AppendEntriesRequest {
            vote: Vote::new_committed(term + 100, 99),
            prev_log_id: None,
            entries: vec![],
            leader_commit: None,
        };
        let answer = within(
            "the late append",
            peer.append_entries(rpc, RPCOption::new(WAIT)),
        )
        .await;
        assert!(answer.is_err(), "{}: {answer:?}", slot.name);
        assert!(
            voter.raft.metrics().borrow().current_term < term + 100,
            "{}",
            slot.name
        );
    }
}

// One of three voters loses its store: the group keeps its quorum, so
// nobody in it is empty and votes, and the fresh voter, hearing a slot
// lead it, neither proposes nor votes. Nothing forms.
#[tokio::test(flavor = "multi_thread")]
async fn a_minority_lost_restarts_nothing() {
    let mut set = Set::new(&["0", "1", "2"]).await;
    set.until("every slot is in one group", |s| s.formed().is_some())
        .await;
    let first = set.formed().unwrap();
    let stopped = set.stopped.clone();
    set.stop(2, true).await;
    set.until("the others list slot 2 as unheard", |s| {
        (0..2).all(|k| s.voter(k).exchange.unheard() == ["2"])
    })
    .await;
    let voter = set.start(2).await;
    set.voters[2] = Some(voter);
    // The fresh voter heard every slot, then sent reports after it, so
    // its turns on them ran, and the others heard those reports.
    let mut heard_at = None;
    set.until(
        "the fresh voter's turns on every slot reached the others",
        |s| {
            let fresh = &s.voter(2).exchange;
            let every = ["0", "1"].iter().all(|k| fresh.latest().contains_key(*k));
            if every && heard_at.is_none() {
                heard_at = Some(fresh.seq());
            }
            let turned = heard_at.is_some_and(|at| fresh.seq() > at + 2);
            turned && (0..2).all(|k| s.voter(k).exchange.latest().contains_key("2"))
        },
    )
    .await;
    for k in 0..2 {
        assert_eq!(set.voter(k).store.group_epoch(), Some(first));
        let fresh = set.voter(k).exchange.latest()["2"].standing;
        assert_eq!(fresh.vote, None, "the fresh voter proposes nothing");
        let other = set.voter(1 - k).exchange.latest()[["0", "1"][k]].standing;
        assert_eq!(other.vote, None, "slot {k} in a live group never votes");
        assert!(
            set.voter(k).exchange.unheard().is_empty(),
            "slot {k} heard all"
        );
    }
    assert_eq!(set.stopped, stopped, "the rules stopped nobody");
    set.stop_all().await;
}

// The leader loses its store, with a minority: the others' newest
// configuration, a single half, names the leader's earlier incarnation
// as a voter and holds the fresh one through the election that follows,
// until the new leader swaps it in. No fresh voter proposes and the rules
// stop nobody, at N = 3, at 2 + W and with two of five lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_minority_lost_with_its_leader_restarts_nothing_at_n3() {
    leader_lost(&["0", "1", "2"], 0).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_minority_lost_with_its_leader_restarts_nothing_at_2_plus_w() {
    leader_lost(&["0", "1", "w"], 0).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_minority_lost_with_its_leader_restarts_nothing_at_n5() {
    leader_lost(&["0", "1", "2", "3", "4"], 1).await;
}

/// Loses the leader's store and `more` followers', at once.
async fn leader_lost(slots: &[&'static str], more: usize) {
    let mut set = Set::new(slots).await;
    let leads = |s: &Set, k: usize| s.voter(k).raft.metrics().borrow().state == ServerState::Leader;
    let leader = (0..slots.len()).find(|&k| leads(&set, k)).unwrap();
    let followers = (0..slots.len()).rev().filter(|&k| k != leader);
    let lost: Vec<usize> = [leader].into_iter().chain(followers.take(more)).collect();
    let stopped = set.stopped.clone();
    for &k in &lost {
        set.stop(k, true).await;
    }
    for &k in &lost {
        let voter = set.start(k).await;
        set.voters[k] = Some(voter);
    }
    let mut proposed = vec![];
    set.until("the fresh voters join the group", |s| {
        let votes = lost.iter().filter_map(|&k| s.voter(k).store.record()?.vote);
        proposed.extend(votes);
        s.formed() == Some(FIRST)
    })
    .await;
    assert_eq!(proposed, vec![], "no fresh voter proposes");
    assert_eq!(set.stopped, stopped, "the rules stopped nobody");
    set.stop_all().await;
}

// A slot loses its store, and its leader begins the swap but not the
// change's second step, as one that loses leadership between the two:
// the set completes the joint configuration, and the fresh voter joins.
#[tokio::test(flavor = "multi_thread")]
async fn a_swap_left_in_a_joint_configuration_is_completed() {
    let mut set = Set::new(&["0", "1", "w"]).await;
    let leads = |s: &Set, k: usize| s.voter(k).raft.metrics().borrow().state == ServerState::Leader;
    set.until("an engine leads", |s| leads(s, 0) || leads(s, 1))
        .await;
    let leader = (0..2).find(|&k| leads(&set, k)).unwrap();
    let lost = 1 - leader;
    set.stop(lost, true).await;
    let (id, member) = set.slots[lost].member(&set.slots[lost].store());
    let raft = set.voter(leader).raft.clone();
    let to: std::collections::BTreeSet<_> = [id, set.voter(leader).id, set.voter(2).id].into();
    loop {
        // A leader that lost its lead on a slow host takes it back.
        within("the leader adds the fresh incarnation", async {
            while raft.add_learner(id, member.clone(), false).await.is_err() {
                tokio::time::sleep(Duration::from_nanos(PERIOD)).await;
            }
        })
        .await;
        // Alone, the leader commits nothing: the change writes its first
        // step, and dropped before that commits it never sends the second.
        set.stop(2, false).await;
        let wait = raft.wait(None);
        let joint = wait.metrics(
            |m| m.membership_config.membership().get_joint_config().len() == 2,
            "the first step is written",
        );
        let begun = within("the change begins", async {
            tokio::select! {
                ended = raft.change_membership(to.clone(), false) => Err(ended),
                joint = joint => Ok(joint.unwrap()),
            }
        })
        .await;
        let witness = set.start(2).await;
        set.voters[2] = Some(witness);
        match begun {
            Ok(_) => break,
            Err(ended) => eprintln!("the change ended, it begins again: {ended:?}"),
        }
    }
    let voter = set.start(lost).await;
    set.voters[lost] = Some(voter);
    set.until("the fresh voter joins the group", |s| {
        s.formed() == Some(FIRST)
    })
    .await;
    set.stop_all().await;
}

// Two of five voters lose their stores at once: the group keeps its
// majority, and both fresh voters, hearing each other and the group,
// join it as new incarnations under its epoch. Neither the epoch nor any
// voter restarts.
#[tokio::test(flavor = "multi_thread")]
async fn two_fresh_voters_at_n5_join_their_group() {
    let mut set = Set::new(&["0", "1", "2", "3", "4"]).await;
    set.until("every slot is in one group", |s| s.formed().is_some())
        .await;
    let first = set.formed().unwrap();
    let stopped = set.stopped.clone();
    let old = [set.voter(3).id, set.voter(4).id];
    for k in [3, 4] {
        set.stop(k, true).await;
    }
    for k in [3, 4] {
        let voter = set.start(k).await;
        set.voters[k] = Some(voter);
    }
    assert!(
        old != [set.voter(3).id, set.voter(4).id],
        "new incarnations"
    );
    set.until("both join the group", |s| s.formed() == Some(first))
        .await;
    assert_eq!(set.stopped, stopped, "the rules stopped nobody");
    set.stop_all().await;
}

// A report a slot sent before its contact broke no longer counts: once
// its voter stops, the others drop what they last heard of it, and hear
// it again once it runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_report_from_before_a_slots_contact_broke_does_not_count() {
    let mut set = Set::new(&["0", "1", "w"]).await;
    set.until("0 hears 1", |s| {
        s.voter(0).exchange.latest().contains_key("1")
    })
    .await;
    set.stop(1, false).await;
    set.until("0 drops what it heard of 1", |s| {
        !s.voter(0).exchange.latest().contains_key("1")
    })
    .await;
    let voter = set.start(1).await;
    set.voters[1] = Some(voter);
    set.until("0 hears 1 again", |s| {
        s.voter(0).exchange.latest().contains_key("1")
    })
    .await;
    set.stop_all().await;
}
