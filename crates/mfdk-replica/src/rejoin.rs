//! The restart rules ([`crate::restart`]) as a running voter applies
//! them each turn: what it reads of its log and its peers' reports, the
//! standing its own reports carry, and the act the rules give.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use openraft::ServerState;

use crate::exchange::{Exchange, tai_now};
use crate::net::Epochs;
use crate::report::{Ballot, Standing};
use crate::restart::{self, Act, Cause, Heard, Me, Named, Newest, Restart};
use crate::store::Store;
use crate::{Error, Member, NodeId, Raft};

/// A voter's restart rules, its store and its place in the booking.
pub struct Rejoin {
    restart: Restart,
    store: Store,
    epochs: Epochs,
    slot: String,
    id: NodeId,
    incarnation_seq: u64,
    engine: bool,
    /// Each slot's log listener address, for the group it forms.
    logs: BTreeMap<String, String>,
    /// The group epoch the rules saw it join.
    joined: Option<u64>,
    /// Whether a swap of the incarnation rule runs.
    swapping: Arc<AtomicBool>,
    /// Why and when, in TAI ns, this voter formed its group in place.
    formed: Option<(Cause, u64)>,
    /// The last turn logged: what the rules read and decided.
    told: String,
    /// What the changes of the log's configuration failed with.
    pub changes: Changes,
    /// How many slots the booking holds.
    slots: usize,
    /// Slot 0 on an empty store that found the bootstrap marker.
    marked: bool,
}

/// Logs the changes of the log's configuration that fail. A leader asks
/// again each period, so a step's reason is logged once, until the step
/// fails for another or succeeds.
#[derive(Clone, Default)]
pub struct Changes(Arc<Mutex<BTreeMap<&'static str, String>>>);

impl Changes {
    /// Takes what `step` returned; whether it logged it.
    pub fn note<T, E: std::fmt::Display>(&self, step: &'static str, result: &Result<T, E>) -> bool {
        let mut told = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Err(e) = result else {
            told.remove(step);
            return false;
        };
        let why = e.to_string();
        if told.get(step) == Some(&why) {
            return false;
        }
        mfdk_obs::log::log(
            mfdk_obs::log::events::REPLICA_CHANGE_FAILED,
            &format!("{step}: {why}"),
            serde_json::json!({"step": step}),
        );
        told.insert(step, why);
        true
    }
}

impl Rejoin {
    /// The rules for the voter `id` of `slot` in `booking`, every slot,
    /// from the restart record of `store`; `marked` for slot 0 on an empty
    /// store that found the bootstrap marker.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        booking: Vec<String>,
        store: Store,
        epochs: Epochs,
        slot: String,
        id: NodeId,
        incarnation_seq: u64,
        engine: bool,
        logs: BTreeMap<String, String>,
        marked: bool,
    ) -> Rejoin {
        let slots = booking.len();
        let restart = Restart::new(booking, store.record().unwrap_or_default());
        Rejoin {
            restart,
            store,
            epochs,
            slot,
            id,
            incarnation_seq,
            engine,
            logs,
            joined: None,
            swapping: Arc::default(),
            formed: None,
            told: String::new(),
            changes: Changes::default(),
            slots,
            marked,
        }
    }

    /// One period: the rules over each slot's latest report since its
    /// contact broke and each epoch refused, the standing every later
    /// report carries, and the act the rules give. A fresh voter forms
    /// in place; leaving a group, forming one while holding a log and a
    /// lapsed floor shut the log down, empty the store and return
    /// [`Error::Restarted`]: the voter starts again on it.
    pub async fn period(&mut self, raft: &Raft, exchange: &Exchange) -> Result<(), Error> {
        let m = raft.metrics().borrow().clone();
        let stored = &m.membership_config;
        let named = |id: &NodeId| {
            let node = stored.membership().get_node(id);
            Named {
                node: *id,
                slot: node.map(|n| n.slot.clone()).unwrap_or_default(),
                incarnation_seq: node.map_or(0, |n| n.incarnation_seq),
            }
        };
        let joint = stored.membership().get_joint_config();
        let newest = Newest {
            halves: joint
                .iter()
                .map(|set| set.iter().map(named).collect())
                .collect(),
            committed: m.last_applied >= *stored.log_id(),
        };
        // A fresh voter takes its epoch from the first call it admits, on
        // the log's channels: the rules then record the join.
        let group = self.store.group_epoch();
        if let Some(g) = group.filter(|&g| self.joined != Some(g)) {
            self.restart.joined(g);
            self.joined = Some(g);
        }
        let (group, in_place) = read(group, stored.log_id().is_some());
        let me = Me {
            slot: &self.slot,
            node: self.id,
            incarnation_seq: self.incarnation_seq,
            engine: self.engine,
            group,
            leads: leads(
                m.state == ServerState::Leader,
                exchange.may_lead(),
                stored.membership().voter_ids().count(),
                self.slots,
            ),
            leader: m.state == ServerState::Leader,
            newest: &newest,
            seq: exchange.seq(),
            marked: self.marked,
        };
        let heard: BTreeMap<String, Heard> = exchange
            .latest()
            .into_iter()
            .map(|(slot, l)| {
                let heard = Heard {
                    node: l.node,
                    incarnation_seq: l.standing.incarnation_seq,
                    group_epoch: l.standing.group_epoch,
                    vote: l.standing.vote,
                    held: l.standing.held,
                    leads: l.standing.leads,
                    leader: l.standing.leader,
                    past: l.config > *stored.log_id(),
                    echoes: l.echoes,
                    names: l.names,
                };
                (slot, heard)
            })
            .collect();
        // An instance configured otherwise never joins: until its newest
        // configuration names it a voter, a group led under another config
        // hash refuses it.
        let voter = newest.halves.iter().flatten().any(|n| n.node == self.id);
        let other = |h: &Heard| h.leader && exchange.with(|c, _| c.other_config(h.node));
        if !voter && heard.values().any(other) {
            let _ = raft.shutdown().await;
            return Err(Error::ConfigHash {
                of: "group it would join",
            });
        }
        let refused = exchange.take_refused().into_values();
        let refused = refused.filter_map(|e| self.restart.refused(&me, e)).last();
        let turn = self.restart.turn(tai_now(), &me, &heard, crate::draw);
        // What the rules read and decided, each time it changes, for a
        // set that does not re-form. A ballot names its proposer's slot.
        let by = |b: Option<Ballot>| {
            b.map(|b| {
                let slot = match b.proposer == me.node {
                    true => me.slot,
                    false => (heard.iter().find(|(_, h)| h.node == b.proposer))
                        .map_or("?", |(k, _)| k.as_str()),
                };
                format!("{} by {slot}", b.epoch)
            })
        };
        let read: Vec<String> = (heard.iter())
            .map(|(k, h)| {
                let (g, l, held, n) = (h.group_epoch, h.leads, h.held, h.names);
                let (inc, vote) = (h.incarnation_seq, by(h.vote));
                format!(
                    "{k}: group {g:?} leads {l} held {held} names {n:?} inc {inc} vote {vote:?}"
                )
            })
            .collect();
        let (g, l, e, v) = (me.group, me.leads, turn.empty, turn.votes);
        let act = match &turn.act {
            None => "none",
            Some(Act::Leave) => "leave",
            Some(Act::Fresh) => "fresh",
            Some(Act::Form(_)) => "form",
        };
        let told = format!(
            "group {g:?} leads {l} empty {e} votes {v} vote {:?} act {act}; {}",
            by(self.restart.vote(turn.votes)),
            read.join("; ")
        );
        if told != self.told {
            mfdk_obs::log::log(
                mfdk_obs::log::events::REPLICA_RESTART_TURN,
                &format!("restart turn: {told}"),
                serde_json::json!({}),
            );
            self.told = told;
        }
        exchange.set_standing(Standing {
            incarnation_seq: self.incarnation_seq,
            group_epoch: me.group,
            vote: self.restart.vote(turn.votes),
            held: turn.empty && self.restart.record().held,
            leads: me.leads,
            leader: me.leader,
        });
        let names = heard.iter().map(|(slot, h)| {
            let named = stored.membership().get_node(&h.node).is_some();
            (h.node, restart::names(&me, &heard, slot, named))
        });
        exchange.with(|c, _| c.set_names(names));
        self.keep()?;
        // A diverged follower whose resync Departure committed joins again
        // as a fresh incarnation, which takes the set's state; a diverged
        // leader hands over by silence first.
        if !me.leader && exchange.with(|c, now| c.resynced(now)) {
            let _ = raft.shutdown().await;
            self.count("diverged")?;
            self.store.empty()?;
            return Err(rejoin(
                "diverged: a donor commits on its key, a fresh incarnation joins",
            ));
        }
        match refused.or(turn.act) {
            None if me.leads && !turn.empty => {
                self.swap(raft, exchange, &newest, &heard);
                Ok(())
            }
            None => Ok(()),
            Some(Act::Form(formed)) if in_place => {
                let members = formed.members.iter().map(|n| {
                    let member = Member {
                        addr: self.logs.get(&n.slot).cloned().unwrap_or_default(),
                        slot: n.slot.clone(),
                        incarnation_seq: n.incarnation_seq,
                    };
                    (n.node, member)
                });
                let members: BTreeMap<_, _> = members.collect();
                self.store.take_epoch(formed.epoch)?;
                self.formed = Some((formed.cause, tai_now()));
                mfdk_obs::log::log(
                    mfdk_obs::log::events::REPLICA_RESTARTED_EMPTY,
                    "restart empty: formed a new group from the booking",
                    serde_json::json!({"epoch": formed.epoch, "cause": formed.cause.as_str()}),
                );
                self.restart.joined(formed.epoch);
                self.joined = Some(formed.epoch);
                self.keep()?;
                let (bar, floor) = (self.restart.bar(), self.restart.floor());
                self.epochs.set(Some(formed.epoch), bar, floor);
                self.changes
                    .note("initialize", &raft.initialize(members).await);
                Ok(())
            }
            Some(Act::Fresh) => {
                let _ = raft.shutdown().await;
                self.count("fresh")?;
                self.store.empty()?;
                Err(rejoin(
                    "rule 5: its vote's floor lapsed, a fresh incarnation joins",
                ))
            }
            Some(Act::Leave) => {
                let _ = raft.shutdown().await;
                self.count("leave")?;
                self.store.leave()?;
                Err(rejoin("rule 6: a newer group epoch, it leaves its group"))
            }
            Some(Act::Form(_)) => {
                let _ = raft.shutdown().await;
                self.count("form")?;
                self.store.leave()?;
                Err(rejoin(
                    "rule 4: its proposal formed, it leaves the group it held",
                ))
            }
        }
    }

    /// Why and when, in TAI ns, this voter formed its group in place: its
    /// first leader, since only it holds the configuration, enters
    /// `Restart` as the group's first entry.
    pub fn formed(&self) -> Option<(Cause, u64)> {
        self.formed
    }

    /// The incarnation rule, on a leader within its quorum whose
    /// configuration holds its majority: a slot its committed
    /// configuration names, heard running a later incarnation, has the
    /// old one replaced by the new, one slot at a time, on a task of its
    /// own so the rules' periods go on meanwhile. A later incarnation is
    /// swapped in only once heard, and not when it reports another config
    /// hash than the leader's: an instance configured otherwise never votes.
    fn swap(
        &self,
        raft: &Raft,
        exchange: &Exchange,
        newest: &Newest,
        heard: &BTreeMap<String, Heard>,
    ) {
        if self.swapping.load(Ordering::Acquire) {
            return;
        }
        let swappable = |node| exchange.with(|c, _| c.swappable(node));
        let Some((node, member, to)) = self.swap_of(newest, heard, swappable) else {
            return;
        };
        let (raft, swapping) = (raft.clone(), self.swapping.clone());
        let changes = self.changes.clone();
        swapping.store(true, Ordering::Release);
        tokio::spawn(async move {
            let added = raft.add_learner(node, member, false).await;
            changes.note("add_learner", &added);
            if added.is_ok() {
                let changed = raft.change_membership(to, false).await;
                changes.note("change_membership", &changed);
            }
            swapping.store(false, Ordering::Release);
        });
    }

    /// The swap [`Rejoin::swap`] makes, of the first slot whose later
    /// incarnation is `swappable`: that incarnation's node, its member and
    /// the voters after it. Only an engine swaps: a witness
    /// knows no engine's log address, so an incarnation it added would be
    /// a voter nobody dials.
    fn swap_of(
        &self,
        newest: &Newest,
        heard: &BTreeMap<String, Heard>,
        swappable: impl Fn(NodeId) -> bool,
    ) -> Option<(NodeId, Member, BTreeSet<NodeId>)> {
        let [voters] = newest.halves.as_slice() else {
            return None;
        };
        if !self.engine || !newest.committed {
            return None;
        }
        let (old, new) = voters.iter().find_map(|n| {
            let h = heard.get(&n.slot)?;
            let later = h.node != n.node && h.incarnation_seq > n.incarnation_seq;
            (later && swappable(h.node)).then_some((n, h))
        })?;
        let member = Member {
            addr: self.logs.get(&old.slot).cloned().unwrap_or_default(),
            slot: old.slot.clone(),
            incarnation_seq: new.incarnation_seq,
        };
        let others = voters.iter().map(|n| n.node).filter(|&id| id != old.node);
        Some((new.node, member, others.chain([new.node]).collect()))
    }

    /// Counts a rejoin by exit 75 of `cause` in the restart record, which
    /// emptying the store keeps.
    fn count(&self, cause: &str) -> Result<(), Error> {
        self.store
            .update(|r| *r.rejoins.entry(cause.into()).or_default() += 1)
    }

    /// Writes the rules' record to the store, and the bar and floor the
    /// voter's channels admit by.
    fn keep(&self) -> Result<(), Error> {
        let record = self.restart.record();
        if self.store.record().as_ref() != Some(record) {
            self.store.update(|r| *r = record.clone())?;
        }
        self.epochs.raise(self.restart.bar(), self.restart.floor());
        Ok(())
    }
}

/// Whether a Raft leader leads its group: only within its quorum, as the
/// quorum gate last found, since one that lost it no longer holds its
/// group, and only while its newest configuration names a majority of
/// the booking's `slots` as voters, which slot 0's of itself alone at a
/// first start does not. The gate, which runs the leader's turn that adds
/// and promotes learners, is not changed by it.
fn leads(leader: bool, may_lead: bool, voters: usize, slots: usize) -> bool {
    leader && may_lead && 2 * voters > slots
}

/// What a turn reads of a store holding the group epoch `group`, and an
/// entry if `logged`. First, the group epoch the restart rules and the
/// voter's report take: none while it holds no entry, so one that took an
/// epoch from a RequestVote whose proposer then died stays fresh for the
/// rules. Second, whether a proposal of its that formed forms the group in
/// place: only on a store with no group epoch and no entry. One that holds
/// a group's log, or a Raft vote alone with the epoch of the call it
/// granted it to, leaves and starts again on an emptied store, forming
/// fresh there.
fn read(group: Option<u64>, logged: bool) -> (Option<u64>, bool) {
    (group.filter(|_| logged), group.is_none() && !logged)
}

/// The causes the restart record counts a rejoin by exit 75 under: rule
/// 5's fresh incarnation, rule 6's newer group epoch, rule 4's formed
/// proposal, a diverged engine's resync and first-start decisions.
pub const CAUSES: [&str; 7] = [
    "fresh", "leave", "form", "diverged", "group", "vote", "marker",
];

/// A designed rejoin: logged with its rule before the voter exits 75 and
/// starts again on its emptied store.
fn rejoin(why: &'static str) -> Error {
    mfdk_obs::log::log(
        mfdk_obs::log::events::REPLICA_REJOIN,
        &format!("rejoin: {why}"),
        serde_json::json!({"cause": why}),
    );
    Error::Restarted(why)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::restart::Named;

    // A leader asks for a change each 100 ms: the same reason is logged
    // once, another one or the same after a success again, and each step
    // has its own.
    #[test]
    fn a_failed_change_is_logged_once_per_reason() {
        let changes = Changes::default();
        let failed = |why| Err::<(), _>(why);
        assert!(changes.note("add_learner", &failed("not the leader")));
        assert!(!changes.note("add_learner", &failed("not the leader")));
        assert!(changes.note("change_membership", &failed("not the leader")));
        assert!(changes.note("add_learner", &failed("in progress")));
        assert!(!changes.note("add_learner", &Ok::<_, &str>(())));
        assert!(changes.note("add_learner", &failed("in progress")));
    }

    // A voter that granted a RequestVote took the proposer's epoch before
    // any entry came: should that proposer die, the rules read it fresh,
    // not as a member of a group that never formed.
    #[test]
    fn a_voter_holding_an_epoch_and_no_entry_reads_fresh() {
        assert_eq!(read(Some(7), false).0, None, "an epoch and no entry");
        assert_eq!(read(Some(7), true).0, Some(7), "a group's log");
        assert_eq!(read(None, false).0, None);
    }

    // A proposer whose store holds a Raft vote alone, the epoch taken from
    // a RequestVote and no entry, is fresh for the rules but forms by rule
    // 4's exit, as one holding a log does: only an untouched store forms in
    // place.
    #[test]
    fn a_proposer_holding_a_raft_vote_alone_forms_fresh() {
        assert!(read(None, false).1);
        assert!(!read(Some(7), false).1, "a Raft vote alone");
        assert!(!read(Some(7), true).1, "a group's log");
        assert!(!read(None, true).1, "a log");
    }

    // A leader leads, as its report says, only while its newest
    // configuration names a majority of the booking as voters: slot 0
    // alone at a first start does not, at three slots or five.
    #[test]
    fn a_leader_short_of_a_voter_majority_leads_no_one() {
        assert!(!leads(true, true, 1, 3));
        assert!(leads(true, true, 2, 3));
        assert!(!leads(true, true, 2, 5));
        assert!(leads(true, true, 3, 5));
        assert!(!leads(true, false, 3, 5), "without its quorum");
        assert!(!leads(false, true, 3, 5), "a follower");
    }

    // A leader swaps a slot's later incarnation into its configuration
    // only on an engine: a witness has no engine's log address to give it.
    #[test]
    fn only_an_engine_leader_swaps_in_a_later_incarnation() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        let named = |slot: &str, node| Named {
            node,
            slot: slot.to_owned(),
            incarnation_seq: 1,
        };
        let newest = Newest {
            halves: vec![vec![named("0", 10), named("1", 11), named("w", 12)]],
            committed: true,
        };
        let later = Heard {
            node: 21,
            incarnation_seq: 2,
            ..Heard::default()
        };
        let heard = BTreeMap::from([("1".to_owned(), later)]);
        let logs = BTreeMap::from([("1".to_owned(), "log-1:9443".to_owned())]);
        let booking = ["0", "1", "w"].map(str::to_owned).to_vec();
        let rejoin = |slot: &str, id, engine| {
            let epochs = Epochs::default();
            let (store, logs) = (store.clone(), logs.clone());
            Rejoin::new(
                booking.clone(),
                store,
                epochs,
                slot.into(),
                id,
                1,
                engine,
                logs,
                false,
            )
        };
        let (node, member, to) = rejoin("0", 10, true)
            .swap_of(&newest, &heard, |_| true)
            .unwrap();
        assert_eq!((node, member.addr.as_str()), (21, "log-1:9443"));
        assert_eq!(to, BTreeSet::from([10, 12, 21]));
        assert_eq!(
            rejoin("w", 12, false).swap_of(&newest, &heard, |_| true),
            None
        );
        // A later incarnation that may not vote holds back no other slot's.
        let mut heard = heard;
        let earlier = Heard {
            node: 31,
            incarnation_seq: 2,
            ..Heard::default()
        };
        heard.insert("0".to_owned(), earlier);
        let leader = rejoin("w", 12, true);
        let (node, ..) = leader.swap_of(&newest, &heard, |node| node != 31).unwrap();
        assert_eq!(node, 21);
    }
}
