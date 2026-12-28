//! The contact report each voter sends every other voter every period.
//!
//! Every field has a fixed capacity, so a report is built, encoded and
//! decoded without allocating. A frame is the epoch header of
//! [`crate::wire`] followed by the report in postcard, at most
//! [`MAX_REPORT`] bytes in all.

use heapless::{String, Vec};
use openraft::LogId;
use serde::{Deserialize, Serialize};

use crate::NodeId;
use crate::decide::Stage;
use crate::timeline::Slot;
use crate::wire::HEADER;

/// The most voters in one configuration.
pub const MEMBERS: usize = 7;
/// The most entries one report lists.
pub const LISTED: usize = 64;
/// The most slack records one report carries.
pub const SLACK: usize = 64;
/// The most voters a report relays: every member of a joint configuration
/// but the sender.
pub const HEARD: usize = 2 * MEMBERS - 1;
/// The most status runs one report carries. Each output gets one run in
/// turn, newest first, so a slow output's status is carried beside a fast
/// one's.
pub const RUNS: usize = 16;
/// The most entries one report names unresolved.
pub const UNRESOLVED: usize = 64;
/// The most unit records one report carries.
pub const UNITS: usize = 16;
/// The most input records one report carries.
pub const INPUTS: usize = 16;
/// The most bytes of one cause in a port record.
pub const CAUSE: usize = 96;
/// The largest frame of a report, length included. A report with every
/// field at capacity takes about 12 KiB.
pub const MAX_REPORT: usize = 13 << 10;

/// Voter ids, as many as a joint configuration holds.
pub type Ids = Vec<NodeId, { 2 * MEMBERS }>;

/// How a configuration names a slot, as a voter or a learner.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Names {
    /// Neither of the others.
    #[default]
    Unnamed,
    /// The incarnation running the slot now.
    This,
    /// Another incarnation of the slot, as a voter in a half of a joint
    /// configuration that lost its majority as the sender heard it.
    Another,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub from: NodeId,
    /// The number of the sender's process ([`crate::store::Store::process`]):
    /// higher after a restart than before it.
    pub process: u64,
    /// The sender's period, counted from 1 in each process. One value per
    /// period for every peer.
    pub seq: u64,
    /// The sender's TAI clock when it built the report, in ns.
    pub sent_at: u64,
    /// The addressee's newest report the sender holds.
    pub echo: Option<Echo>,
    /// How the sender's newest configuration names the addressee's slot.
    pub names: Names,
    /// The voters the sender holds silent, while its clock is verified.
    pub silent: Vec<Silent, { 2 * MEMBERS }>,
    /// The newest entry the sender knows committed.
    pub committed: Option<LogId<NodeId>>,
    /// The newest configuration in the sender's log.
    pub config: Config,
    /// Entries the sender stores above the addressee's commit index, lowest
    /// apply point first.
    pub listed: Vec<Listed, LISTED>,
    /// The lowest apply point of an entry that did not fit in `listed`, and
    /// the last such entry in the sender's log. The addressee withholds from
    /// that point on until its log holds this entry.
    pub unlisted_min: Option<(u64, LogId<NodeId>)>,
    /// The last entry up to which the sender cannot list every one above
    /// the addressee's commit index: a snapshot stands for them, it stopped
    /// keeping them, or a decision that takes a command back has no apply
    /// point to list. The addressee withholds until its log holds
    /// this entry.
    pub unlisted_through: Option<LogId<NodeId>>,
    /// The highest stamping floor P the sender has seen, in ns.
    pub floor: Option<u64>,
    pub slack: Vec<Slack, SLACK>,
    pub own: Own,
    /// A digest of the revision the sender's pod runs (`MFDK_REVISION`):
    /// a key change hands over to a replica at the roll's target. Not
    /// relayed in `heard`, since the leader names from direct reports
    /// alone.
    pub revision: Option<u64>,
    /// The sender departs. Not relayed in `heard`: its readers read it
    /// from direct reports alone.
    pub departing: Option<crate::depart::Departing>,
    /// The `own` of each other voter the sender heard directly: one relay
    /// hop.
    pub heard: Vec<Heard, HEARD>,
    /// The sender's status of its recent ticks, per output, in runs.
    pub status: Vec<Run, RUNS>,
    /// The log indices of the entries the sender holds unresolved, lowest
    /// apply point first.
    pub unresolved: Vec<u64, UNRESOLVED>,
    /// The sender's newest unit hashes, oldest first.
    pub units: Vec<UnitRecord, UNITS>,
    /// What the sender reads of each input.
    pub inputs: Vec<InputRecord, INPUTS>,
    /// The last entry of the newest snapshot the sender's store holds. A
    /// witness purges its log only below the lowest an engine voter
    /// reports, so either engine can catch up from it.
    pub snapshot_index: Option<u64>,
    /// The fault in the function's code the sender halted on, until the
    /// leader's verdict on each command it falls on commits.
    pub fault: Option<Fault>,
    /// What the restart rules read of the sender.
    pub standing: Standing,
    /// The sender's newest record of one NMOS port, each port's in turn.
    pub port: Option<PortRecord>,
}

/// What the restart rules ([`crate::restart`]) read of a report's sender.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Standing {
    /// When the sender's incarnation started, on its TAI clock in ns: a
    /// slot runs a later incarnation than another of a higher one.
    pub incarnation_seq: u64,
    /// The sender's group epoch, `None` while it is fresh.
    pub group_epoch: Option<u64>,
    /// The sender's vote for a new group's epoch, while rule 4 lets it
    /// vote: empty, and not held beside a live group.
    pub vote: Option<Ballot>,
    /// While it is empty: the sender's pod held a group epoch.
    pub held: bool,
    /// The sender leads its group, within its quorum and over a voter
    /// majority of the instance.
    pub leads: bool,
    /// The sender is its group's Raft leader, quorum or not.
    pub leader: bool,
}

/// A fault a replica raised in `reduce`, `derive` or `process`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault {
    pub stage: Stage,
    /// The tick boundary it was raised for, TAI ns.
    pub at: u64,
    /// The first and the last command it falls on, by slot: the command
    /// `reduce` faulted on, or the commands the tick applied. `None` for a
    /// tick that applied none.
    pub commands: Option<(Slot, Slot)>,
}

impl Fault {
    /// Whether the fault falls on the command at `slot`.
    pub fn covers(&self, slot: &Slot) -> bool {
        self.commands
            .is_some_and(|(first, last)| first <= *slot && *slot <= last)
    }
}

/// One engine's view of one input.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputRecord {
    pub input: u16,
    /// The readable history of its flow, in ns.
    pub history_ns: u64,
    /// A digest of its flow definition.
    pub flow: u64,
    /// The apply point of the activation it was read under, 0 without one.
    pub route: u64,
}

/// What one engine's BCP-008 monitor judged of one NMOS port. The levels
/// and causes are in the order link, flow, clock, content, numbered as
/// BCP-008 does: 0 inactive, 1 healthy, 2 partially healthy, 3 unhealthy.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct PortRecord {
    /// A digest of the port's command, alike in every build that has it.
    pub port: u64,
    /// The apply point of the activation the port was judged under, 0 for
    /// none.
    pub activation: u64,
    /// The port is within its reporting delay after an activation or the
    /// engine's start: its levels do not count yet.
    pub settling: bool,
    pub levels: [u8; 4],
    /// Why the flow and the content are not healthy.
    pub causes: [String<CAUSE>; 2],
    /// Since when `counts` count: the last reset, TAI ns, 0 for the
    /// process's start.
    pub epoch: u64,
    /// The units a receiver lost and got late, or a sender's failed
    /// commits, as libmxl-monitoring tells them apart.
    pub counts: [u64; 3],
    pub total: PortTotal,
}

/// As much of `text` as a port record holds.
pub fn cause(text: &str) -> String<CAUSE> {
    let mut out = String::new();
    // Fails at the first character that does not fit.
    let _ = text.chars().try_for_each(|c| out.push(c));
    out
}

/// What a set counted at one NMOS port, as one engine holds it.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PortTotal {
    /// The reset it counts from. A later one's total replaces it.
    pub epoch: u64,
    /// The transitions to a less healthy status, by domain.
    pub transitions: [u64; 4],
    /// The engines' `counts`, summed.
    pub counts: [u64; 3],
}

/// One replica's hash of one unit of an output.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnitRecord {
    pub output: u16,
    /// The unit's index: a grain's tick, or an audio page's index. A
    /// peer's status of the tick that completes the unit, the tick that
    /// holds its last sample, says whether it committed the unit.
    pub unit: u64,
    pub hash: u64,
    /// A digest of the log entries applied in the tick.
    pub fingerprint: u64,
    /// The hash covers the whole unit, not sampled lines.
    pub whole: bool,
}

/// Where a tick of an output stands on one replica.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Passed the fence, degraded, waiting for evidence to commit through.
    Held,
    Committed,
    Withheld,
}

/// Consecutive ticks of one output with one status.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub output: u16,
    /// The first tick index, and the one after the last.
    pub from: u64,
    pub to: u64,
    pub kind: Kind,
    /// What degraded the ticks; 0 when nothing did.
    pub digest: u64,
    /// The replica's rank for the ticks; 0 ranks first.
    pub rank: u8,
    /// The voters whose silence a commit through counted.
    pub silence: Ids,
}

/// A vote for a new group's epoch: the epoch, and the node id of the
/// replica that proposed it, which names its incarnation. A proposer's
/// vote is its own proposal.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ballot {
    pub epoch: u64,
    pub proposer: NodeId,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Echo {
    /// The process and seq of the echoed report.
    pub process: u64,
    pub seq: u64,
    /// When the echoed report arrived, on the echoing voter's clock.
    pub received_at: u64,
    /// The latest instant the echoing voter held the addressee silent, on
    /// its clock; `None` if it never did.
    pub silent_at: Option<u64>,
}

/// A voter the sender of a report holds silent.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Silent {
    pub voter: NodeId,
    /// The sender received no report the voter sent after this, on the
    /// voter's clock.
    pub heard_through: u64,
}

/// A configuration: one voter set, or both halves of a joint one.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Config {
    pub id: Option<LogId<NodeId>>,
    pub sets: Vec<Vec<NodeId, MEMBERS>, 2>,
}

impl Config {
    pub fn contains(&self, voter: NodeId) -> bool {
        self.sets.iter().any(|s| s.contains(&voter))
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Listed {
    pub log_id: LogId<NodeId>,
    pub apply_ns: u64,
    /// The entry changes the timing from its apply point.
    pub retimes: bool,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slack {
    pub log_index: u64,
    pub slack_ns: i64,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Role {
    #[default]
    Engine,
    Witness,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Role::Engine => "engine",
            Role::Witness => "witness",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Own {
    pub role: Role,
    pub ready: bool,
    /// The contact window w this voter's measurements require, in ns, once
    /// they count; a witness requires none.
    pub required_w: Option<u64>,
    /// The end of the last tick this engine processed, TAI ns.
    pub processed: Option<u64>,
    /// This engine's p99.99 time to prepare a warm entry, in ns.
    pub build_ns: Option<u64>,
    /// The start of the first tick from which this engine is withdrawn:
    /// it commits only through on evidence.
    pub withdrawn: Option<u64>,
    /// When the sender's clock last stepped, on its clock after the step.
    /// A peer drops its exchanges with the sender from before it.
    pub stepped_at: Option<u64>,
    /// The sender's clock lay within g of a majority when it built the
    /// report.
    pub clock_verified: bool,
    /// The clock guard the sender's descriptor declares, in ns: the g it
    /// requires of the set.
    pub required_g: Option<u64>,
    /// The margin the sender's input arrivals require, in ns.
    pub required_m: Option<u64>,
    /// Bit i: the sender reads input i.
    pub readable: u64,
    /// The sender's compatibility key; a witness reports none.
    pub key: Option<[u8; 32]>,
    /// The versions under the sender's key; a witness reports none.
    pub versions: Option<Versions>,
    /// The sender's config hash; a witness reports none.
    pub config_hash: Option<[u8; 32]>,
    /// The sender's function state is built: it applies no log tail, and
    /// takes no snapshot or core.
    pub built: bool,
    /// The sender still fills its inputs' history.
    pub filling: bool,
    /// The sender's state differs from what the log decided.
    pub diverged: bool,
    /// The sender replays its log at a start: it withholds every tick, and
    /// `processed` is the time up to which what applies is final here.
    pub replaying: bool,
    /// A fault or its Void halts the sender's processing: it processes no
    /// tick, so `processed` stays where the halt began.
    pub halted: bool,
    /// Whether the sender passes its own start check; `None` until it
    /// judged it, and for a witness.
    pub start_check: Option<bool>,
}

/// The versions a compatibility key is built under, compared field by
/// field in this order: a replica of higher versions may take over from
/// a baseline of lower ones, never the other way round.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Versions {
    /// The core's content version: entry semantics, hashing and
    /// fingerprint rules.
    pub content: u32,
    pub compute: u32,
    pub derivation: u32,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Heard {
    pub voter: NodeId,
    /// The `sent_at` of the voter's report the `own` came from.
    pub generated_at: u64,
    pub own: Own,
}

/// Writes `report` as one frame of group epoch `epoch` at the start of
/// `buf` and returns its length ([`crate::wire`] has the header).
///
/// ```
/// use mfdk_replica::report::{MAX_REPORT, Report, decode, encode, epoch};
/// let report = Report { from: 2, seq: 9, ..Report::default() };
/// let mut buf = [0; MAX_REPORT];
/// let len = encode(&report, 5, &mut buf).unwrap();
/// assert_eq!(epoch(&buf[..len]), Some(5));
/// assert_eq!(decode(&buf[..len]).unwrap(), report);
/// ```
pub fn encode(report: &Report, epoch: u64, buf: &mut [u8; MAX_REPORT]) -> postcard::Result<usize> {
    let len = postcard::to_slice(report, &mut buf[HEADER..])?.len();
    buf[..4].copy_from_slice(&(len as u32).to_le_bytes());
    buf[4..HEADER].copy_from_slice(&epoch.to_le_bytes());
    Ok(HEADER + len)
}

/// The group epoch in a frame's header, read without its body.
pub fn epoch(frame: &[u8]) -> Option<u64> {
    Some(u64::from_le_bytes(frame.get(4..HEADER)?.try_into().ok()?))
}

/// Reads the report of one whole frame.
pub fn decode(frame: &[u8]) -> postcard::Result<Report> {
    let len = frame
        .get(..4)
        .map(|l| u32::from_le_bytes([l[0], l[1], l[2], l[3]]) as usize);
    match len {
        Some(len) if frame.len() == HEADER + len => postcard::from_bytes(&frame[HEADER..]),
        _ => Err(postcard::Error::DeserializeUnexpectedEnd),
    }
}

#[cfg(test)]
pub(crate) fn full() -> Report {
    let id = |i: u64| {
        let leader = openraft::CommittedLeaderId::new(u64::MAX, u64::MAX - i);
        LogId::new(leader, u64::MAX - i)
    };
    let own = Own {
        role: Role::Witness,
        ready: true,
        required_w: Some(u64::MAX),
        processed: Some(u64::MAX),
        build_ns: Some(u64::MAX),
        withdrawn: Some(u64::MAX),
        stepped_at: Some(u64::MAX),
        clock_verified: true,
        required_g: Some(u64::MAX),
        required_m: Some(u64::MAX),
        readable: u64::MAX,
        key: Some([u8::MAX; 32]),
        versions: Some(Versions {
            content: u32::MAX,
            compute: u32::MAX,
            derivation: u32::MAX,
        }),
        config_hash: Some([u8::MAX; 32]),
        built: true,
        filling: true,
        diverged: true,
        replaying: true,
        halted: true,
        start_check: Some(true),
    };
    let silent = Silent {
        voter: u64::MAX,
        heard_through: u64::MAX,
    };
    let set = || Vec::from_slice(&[u64::MAX; MEMBERS]).unwrap();
    let mut r = Report {
        from: u64::MAX,
        process: u64::MAX,
        seq: u64::MAX,
        sent_at: u64::MAX,
        echo: Some(Echo {
            process: u64::MAX,
            seq: u64::MAX,
            received_at: u64::MAX,
            silent_at: Some(u64::MAX),
        }),
        names: Names::Another,
        silent: Vec::from_iter([silent; 2 * MEMBERS]),
        committed: Some(id(0)),
        config: Config {
            id: Some(id(1)),
            sets: Vec::from_slice(&[set(), set()]).unwrap(),
        },
        unlisted_min: Some((u64::MAX, id(1))),
        unlisted_through: Some(id(2)),
        floor: Some(u64::MAX),
        own,
        revision: Some(u64::MAX),
        departing: Some(crate::depart::Departing {
            class: Some(crate::depart::Class::Unknown),
            gated: true,
            committed: true,
        }),
        ..Report::default()
    };
    for i in 0..LISTED as u64 {
        r.listed
            .push(Listed {
                log_id: id(i),
                apply_ns: u64::MAX,
                retimes: true,
            })
            .unwrap();
    }
    for i in 0..SLACK as u64 {
        r.slack
            .push(Slack {
                log_index: u64::MAX - i,
                slack_ns: i64::MIN,
            })
            .unwrap();
    }
    for i in 0..RUNS as u64 {
        r.status
            .push(Run {
                output: u16::MAX,
                from: u64::MAX - i,
                to: u64::MAX,
                kind: Kind::Withheld,
                digest: u64::MAX,
                rank: u8::MAX,
                silence: Vec::from_slice(&[u64::MAX; 2 * MEMBERS]).unwrap(),
            })
            .unwrap();
    }
    for _ in 0..UNRESOLVED {
        r.unresolved.push(u64::MAX).unwrap();
    }
    for _ in 0..INPUTS {
        r.inputs
            .push(InputRecord {
                input: u16::MAX,
                history_ns: u64::MAX,
                flow: u64::MAX,
                route: u64::MAX,
            })
            .unwrap();
    }
    r.snapshot_index = Some(u64::MAX);
    r.standing = Standing {
        incarnation_seq: u64::MAX,
        group_epoch: Some(u64::MAX),
        vote: Some(Ballot {
            epoch: u64::MAX,
            proposer: u64::MAX,
        }),
        held: true,
        leads: true,
        leader: true,
    };
    for _ in 0..UNITS {
        r.units
            .push(UnitRecord {
                output: u16::MAX,
                unit: u64::MAX,
                hash: u64::MAX,
                fingerprint: u64::MAX,
                whole: true,
            })
            .unwrap();
    }
    let slot = (u64::MAX, u64::MAX, u32::MAX);
    r.fault = Some(Fault {
        stage: Stage::Process,
        at: u64::MAX,
        commands: Some((slot, slot)),
    });
    r.port = Some(PortRecord {
        port: u64::MAX,
        activation: u64::MAX,
        settling: true,
        levels: [3; 4],
        causes: [(); 2].map(|()| cause(&"x".repeat(CAUSE + 1))),
        epoch: u64::MAX,
        counts: [u64::MAX; 3],
        total: PortTotal {
            epoch: u64::MAX,
            transitions: [u64::MAX; 4],
            counts: [u64::MAX; 3],
        },
    });
    for i in 0..HEARD as u64 {
        r.heard
            .push(Heard {
                voter: u64::MAX - i,
                generated_at: u64::MAX,
                own,
            })
            .unwrap();
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every list at capacity and every number at its widest varint, the
    // leader ids of the log ids included: the largest report there is.
    #[test]
    fn a_full_report_fits_one_frame_and_round_trips() {
        let report = full();
        let mut buf = [0; MAX_REPORT];
        let len = encode(&report, u64::MAX, &mut buf).unwrap();
        assert_eq!((len, MAX_REPORT - len), (12_344, 968));
        assert_eq!(decode(&buf[..len]).unwrap(), report);
    }

    #[test]
    fn a_frame_cut_short_or_padded_does_not_decode() {
        let mut buf = [0; MAX_REPORT];
        let len = encode(&full(), 1, &mut buf).unwrap();
        for cut in [0, 3, 4, len / 2, len - 1] {
            assert!(decode(&buf[..cut]).is_err(), "cut at {cut}");
        }
        assert!(decode(&buf[..len + 1]).is_err());
    }

    #[test]
    fn a_list_longer_than_its_capacity_is_refused() {
        // A sender of another build listing more than 64 entries.
        let mut r = full();
        r.listed.clear();
        let mut body = postcard::to_allocvec(&r).unwrap();
        // postcard writes the fields in order, so `listed` starts where the
        // fields before it end.
        let head = (
            r.from,
            r.process,
            r.seq,
            r.sent_at,
            r.echo,
            r.names,
            &r.silent,
            r.committed,
            &r.config,
        );
        let listed_at = postcard::to_allocvec(&head).unwrap().len();
        assert_eq!(body[listed_at], 0, "an empty list's length");
        body[listed_at] = LISTED as u8 + 1;
        let mut frame = (body.len() as u32).to_le_bytes().to_vec();
        frame.extend_from_slice(&0u64.to_le_bytes());
        frame.extend_from_slice(&body);
        assert!(decode(&frame).is_err());
    }
}
