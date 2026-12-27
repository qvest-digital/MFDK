//! A singleton's control plane: its own leader in a log of one.
//!
//! Commands take the replicated path with no quorum. The leader of
//! [`mfdk_replica::leader`] stamps each against a contact core of one voter,
//! its processed end the start of the tick being run.
//!
//! The journal thread ([`crate::writer`]) alone waits for the disk. It
//! `fdatasync`s each command to the [`Journal`] as received, and only then
//! is the command stamped and applied to the timeline. Its entry, with the
//! stamp, is written behind that, and the command answered once the entry
//! is on disk: one answered applies at the point the answer names, also
//! after a crash or a power loss. The entry of an observation or of a fault
//! verdict is written behind too; a restart that lacks it observes or
//! decides again.
//!
//! A restart replays the journal into the timeline, from its snapshot when
//! it has one, and stamps the commands it holds without a stamp anew, in
//! the order received. A fatal signal in `reduce` is written to a fault
//! record beside the journal, which the restart halts on.
//!
//! The singleton's tick thread runs `process` under a [`Catch`], as a
//! replica's does, and [`Single::caught`] plays the decider's part off RT:
//!
//! ```text
//! tick thread                          reducer thread, each tick
//!   enter the call in the fault record   faults -> Commands::halt(Process)
//!   process; a panic -> faults ring      committed ticks -> processed, and
//! lane                                     the record cleared past its fault
//!   a committed tick -> committed ring   halt intervals -> HaltView
//! ```

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use mfdk_obs::log::{self, events};
use mfdk_replica::admission::to_enable;
use mfdk_replica::contact::{Contact, Timing};
use mfdk_replica::decide::Stage;
use mfdk_replica::entry::{Body, CommandDigest, Decls, Entry, Envelope};
use mfdk_replica::exchange::tai_now;
use mfdk_replica::journal::{self, Journal};
use mfdk_replica::leader::{Forward, Leader};
use mfdk_replica::net::CommandCall;
use mfdk_replica::observe::{Liveness, Observed};
use mfdk_replica::stamp::Lead;
use mfdk_replica::state::State;
use mfdk_replica::timeline::Commands;
use mfdk_rt::fault::{Record, Recorded};
use mfdk_rt::halt::{HaltView, Halts};
use mfdk_rt::ring::{Consumer, Producer, ring};
use mfdk_time::{IndexMath, Rate};
use openraft::{CommittedLeaderId, LogId};
use serde_json::Value;
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

use crate::arrivals::{Seen, own, records};
use crate::catch::{Applied, Catch, Payload};
use crate::exit::Exit;
use crate::replica::api::{self, Alone, Fixed};
use crate::replica::{Live, exit, fault_record};
use crate::writer::{Received, Writer};

/// What a singleton's log starts from.
pub struct Start<'a> {
    pub descriptor: &'a Value,
    /// The timing of a set, whose lead cap the contact core holds, and the
    /// tick rate the stamp starts from.
    pub timing: Timing,
    pub tick_rate: Rate,
    pub tau: u64,
    /// The instance's config hash: a journal of another one is refused.
    pub config_hash: [u8; 32],
    /// The inputs an output takes its geometry from.
    pub followed: Vec<u16>,
    /// The IS-05 commands of the NMOS ports.
    pub is05: Vec<String>,
    pub authenticate: mfdk_api::Authenticate,
    /// The function's own UI, with its policy.
    pub ui: Option<(mfdk_describe::describe::Ui, Option<String>)>,
    /// What the API's view holds beside the state.
    pub fixed: Fixed,
}

pub struct Single {
    /// Takes IS-12 writes to the journal, with the command API served.
    pub is12: Option<api::Is12Submit>,
    pub commands: Live,
    /// The fault record beside the journal, which a fatal signal in a
    /// `reduce` call the reducer thread entered writes before the process
    /// exits.
    pub record: &'static Record,
    /// The fault the record held at start, which the reducer halts the
    /// replayed state on.
    pub recorded: Option<Recorded>,
    writer: Writer,
    /// The index of the last entry applied.
    last: u64,
    liveness: Liveness,
    /// Per input, its IS-05 command.
    receivers: Vec<String>,
    leader: Option<Leader>,
    contact: Contact,
    own: mpsc::Sender<CommandCall>,
    known: Vec<(String, CommandDigest)>,
    decls: Decls,
    /// The index of the last entry on disk.
    applied: Arc<AtomicU64>,
    me: u64,
    lead: (Rate, u64),
    /// The entries from the oldest command whose tick is not yet
    /// processed, by index: what a fault Void looks its command up in.
    log: Vec<(u64, Entry)>,
    /// Whether this is the singleton's first start: its journal and its
    /// snapshot held no records. Only a first start waits for its followed
    /// inputs before it is ready, as a replica's does.
    pub first_start: bool,
    /// The side of the tick thread's catch, once [`Single::catch`] made it.
    side: Option<Side>,
    /// Serves the command API; none without `MFDK_API_LISTEN`.
    runtime: Option<Runtime>,
    /// Where the command API listens, with `MFDK_API_LISTEN` set.
    pub api: Option<std::net::SocketAddr>,
    /// The command API's backend, with `MFDK_API_LISTEN` set.
    pub path: Option<api::Path>,
}

/// What [`Single::caught`] takes from the tick thread and the lane.
struct Side {
    /// The ticks `process` panicked at, with the panics' payloads.
    faults: Consumer<(u64, Payload)>,
    /// The ticks the lane committed, by index.
    committed: Consumer<u64>,
    /// The halt the tick thread reads.
    view: Arc<HaltView>,
    /// The tick of the fault the record held at start, until a tick at or
    /// after it commits; 0 for a fault in no call.
    recorded: Option<u64>,
}

/// Binds the journal in `dir` to the config hash `hash`: written once, then
/// checked at every start.
pub(crate) fn bind(dir: &std::path::Path, hash: &[u8; 32]) -> Result<(), Exit> {
    let file = dir.join("config");
    let io = |e: std::io::Error| Exit::error(format!("journal config {}: {e}", file.display()));
    std::fs::create_dir_all(dir).map_err(io)?;
    match std::fs::read(&file) {
        Ok(found) if found == hash => Ok(()),
        Ok(_) => Err(exit(mfdk_replica::Error::ConfigHash { of: "journal" })),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Synced on both sides of the rename, so a crash leaves no
            // empty config beside a kept journal.
            let tmp = dir.join("config.tmp");
            let mut out = std::fs::File::create(&tmp).map_err(io)?;
            std::io::Write::write_all(&mut out, hash).map_err(io)?;
            out.sync_all().map_err(io)?;
            std::fs::rename(&tmp, &file).map_err(io)?;
            std::fs::File::open(dir)
                .and_then(|d| d.sync_all())
                .map_err(io)
        }
        Err(e) => Err(io(e)),
    }
}

fn at(index: u64) -> LogId<u64> {
    LogId::new(CommittedLeaderId::new(1, 0), index)
}

impl Single {
    /// Opens the journal in `MFDK_STORE` and replays it into the
    /// timeline, opens the fault record there and installs its handler,
    /// then serves the command API when `MFDK_API_LISTEN` is set.
    pub fn start(start: Start<'_>, var: impl Fn(&str) -> Option<String>) -> Result<Single, Exit> {
        let dir =
            PathBuf::from(var("MFDK_STORE").ok_or_else(|| Exit::refused("MFDK_STORE is not set"))?);
        let component = &start.descriptor["components"][0];
        let mut known = crate::replica::command_digests(start.descriptor);
        let mut decls = api::decls(component);
        let receivers = (start.fixed.inputs.iter())
            .map(|(name, _)| crate::routes::command("receiver", name))
            .collect();
        for name in &start.is05 {
            known.insert(name.clone(), mfdk_replica::entry::is05_digest(name));
            decls.insert(name.clone(), crate::nmos::is05_decl(name));
        }
        let mut commands = Commands::new(known.clone(), start.config_hash, decls.clone());
        commands.follow(start.followed.clone());
        bind(&dir, &start.config_hash)?;
        let (record, recorded) = fault_record(&dir)?;
        let (journal, found) = Journal::open(&dir).map_err(|e| {
            let message = format!("journal {}: {e}", dir.display());
            // A journal of another format is refused, as a store's is.
            match e.kind() {
                std::io::ErrorKind::Unsupported => Exit::refused(message),
                _ => Exit::error(message),
            }
        })?;
        let first_start = found == journal::Recovered::default();
        if let Some((index, state)) = &found.snapshot {
            commands.install(state, Some(at(*index))).map_err(exit)?;
        }
        let mut log = Vec::new();
        for (index, body) in &found.retained {
            log.push((*index, Entry::decode(body).map_err(exit)?));
        }
        for (index, body) in &found.entries {
            commands.apply(at(*index), Some(body)).map_err(exit)?;
            log.push((*index, Entry::decode(body).map_err(exit)?));
        }
        let mut replayed = Vec::new();
        for (number, bytes) in found.commands {
            let envelope: Envelope = postcard::from_bytes(&bytes)
                .map_err(|e| Exit::error(format!("journal command {number}: {e}")))?;
            replayed.push(Received {
                number,
                envelope,
                caller: None,
            });
        }
        log::log(
            events::JOURNAL_REPLAYED,
            &format!("journal replayed: {} entries", found.entries.len()),
            serde_json::json!({
                "entries": found.entries.len(),
                "snapshot": found.snapshot.as_ref().map(|(i, _)| i),
            }),
        );
        // No peer to wait for: no window, no clock skew, no hold. The margin
        // counts from a processed end behind the clock; the one here is the
        // start of the tick being reduced.
        let timing = Timing {
            w: 0,
            g: 0,
            d: 0,
            m: 0,
            ..start.timing
        };
        let me = mfdk_replica::draw();
        let (own, calls) = mpsc::channel(1024);
        let last = journal.last();
        let applied = Arc::new(AtomicU64::new(last));
        let writer = Writer::start(journal, replayed, calls, applied.clone(), record)?;
        let mut single = Single {
            is12: None,
            commands: Live::new(commands),
            record,
            recorded,
            applied,
            writer,
            last,
            liveness: Liveness::new(start.tau),
            receivers,
            leader: None,
            contact: Contact::alone(me, timing),
            own,
            known: known.into_iter().collect(),
            decls,
            me,
            lead: (start.tick_rate, timing.lead_min()),
            log,
            first_start,
            side: None,
            runtime: None,
            api: None,
            path: None,
        };
        if let Some(addr) = var("MFDK_API_LISTEN") {
            single.serve(&addr, &start, &var)?;
        }
        Ok(single)
    }

    fn serve(
        &mut self,
        addr: &str,
        start: &Start<'_>,
        var: &impl Fn(&str) -> Option<String>,
    ) -> Result<(), Exit> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("single-api")
            .enable_all()
            .build()
            .map_err(|e| Exit::error(format!("api runtime: {e}")))?;
        let listener = std::net::TcpListener::bind(addr)
            .and_then(|l| l.set_nonblocking(true).map(|()| l))
            .map_err(|e| Exit::refused(format!("MFDK_API_LISTEN {addr}: {e}")))?;
        let _entered = runtime.enter();
        let listener = tokio::net::TcpListener::from_std(listener)
            .map_err(|e| Exit::refused(format!("MFDK_API_LISTEN {addr}: {e}")))?;
        self.api = listener.local_addr().ok();
        let descriptor = start.descriptor;
        let component = &descriptor["components"][0];
        let digest = var("MFDK_DESCRIPTOR_DIGEST");
        let api = api::command_api(descriptor, digest, 0, &start.authenticate, &start.ui)?;
        let types = descriptor["types"].as_object().cloned().unwrap_or_default();
        let served = api::Served::new(
            self.route(),
            self.commands.clone(),
            (&component["state"]["type"], &types),
            (self.decls.clone(), self.known.clone()),
            tai_now,
            start.fixed.clone(),
        )
        .map(|served| Arc::new(served.reporting(crate::obs::get())))
        .map_err(Exit::refused)?;
        self.path = Some(served.path(runtime.handle().clone()));
        self.is12 = Some(served.is12_submit(runtime.handle().clone()));
        served.spawn(&runtime, listener, api);
        self.runtime = Some(runtime);
        Ok(())
    }

    /// The route the command API reaches this log by.
    pub fn route(&self) -> Alone {
        Alone {
            me: self.me,
            own: self.own.clone(),
            applied: self.applied.clone(),
        }
    }

    /// The observations applied so far.
    pub fn observed(&self) -> Observed {
        self.commands.get().observed().clone()
    }

    /// The catch of the tick thread, which reads the commands each tick
    /// applies from `applied`, and where the lane hands over the index of
    /// each tick it committed. A full ring drops the report, and a later
    /// one covers it.
    pub fn catch(&mut self, applied: Consumer<Applied>) -> (Catch, Producer<u64>) {
        let (fault, faults) = ring(4);
        let (committed, reports) = ring(64);
        // A tick the catch skipped is Suspect, which the lane never
        // commits, so only the committed ticks are processed.
        let (skips, _) = ring(1);
        let view = Arc::new(HaltView::default());
        let catch = Catch::new(self.record, view.clone(), (fault, skips), applied);
        let recorded = self.recorded.as_ref();
        self.side = Some(Side {
            faults,
            committed: reports,
            view,
            recorded: recorded.map(|f| f.call.as_ref().map_or(0, |c| c.tick)),
        });
        (catch, committed)
    }

    /// The decider's part for the tick thread, off RT: takes each fault
    /// `process` raised into the commands as a halt, lets the states kept
    /// for each committed tick go and clears the fault record once a tick
    /// at or after its fault committed, then publishes the halt.
    /// `start_of` gives a tick's start from its index.
    pub fn caught(&mut self, start_of: impl Fn(u64) -> Option<u64>) {
        let Some(side) = self.side.as_mut() else {
            return;
        };
        let mut c = self.commands.get();
        let mut taken = None;
        while let Some((at, payload)) = side.faults.pop() {
            drop(payload);
            c.halt(Stage::Process, at, None);
            taken = Some(at);
        }
        while let Some(start) = side.committed.pop().and_then(&start_of) {
            if c.halts(start) {
                continue;
            }
            c.processed(start);
            if side.recorded.is_some_and(|at| start >= at) {
                side.recorded = None;
                self.writer.clear_fault();
            }
        }
        side.view.publish(Halts::new(c.halt_intervals()), taken);
    }

    /// Applies `entry` and returns its record, for the caller to hand to
    /// the journal thread.
    fn apply(&mut self, entry: &Entry) -> Result<journal::Record, Exit> {
        let body = entry
            .encode()
            .map_err(|_| Exit::error("an entry is too large"))?;
        let index = self.last + 1;
        let mut commands = self.commands.get();
        commands.apply(at(index), Some(&body)).map_err(exit)?;
        self.last = index;
        self.contact.note_commit(at(index));
        self.log.push((index, entry.clone()));
        Ok(journal::Record::Entry { index, body })
    }

    /// Applies and hands to the journal the observations of `seen`, taken at `now`, to
    /// apply at `start`: `InputLiveness` once an input's readability held
    /// against its state for the hold, `InputFlow` and `InputHistory` as a
    /// set of one engine enters them. What was seen under another route than
    /// the input reads by at `start` says nothing of it there, and nothing
    /// was seen yet under the route of an activation still to apply at
    /// `start`.
    ///
    /// Ends with the exit of a journal write that failed.
    pub fn observe(&mut self, seen: &[Seen], now: u64, start: u64) -> Result<(), Exit> {
        self.writer.check()?;
        let bodies: Vec<Body> = {
            let commands = self.commands.get();
            let observed = commands.observed();
            let there = |input: u16| {
                let command = self.receivers.get(usize::from(input));
                let route = command.and_then(|c| crate::routes::route_at(observed, c, start));
                let applies = (commands.pending()).any(|(slot, e)| {
                    slot.0 <= start
                        && Some(&e.name) == command
                        && crate::routes::activates(slot.0, &e.args).is_some()
                });
                !applies && route.map_or(0, |r| r.at) == seen[usize::from(input)].route
            };
            let mut bodies: Vec<Body> = (0..)
                .zip(seen)
                .filter_map(|(input, s)| {
                    let live = observed.live_at(input, start);
                    let vote = there(input).then_some(s.readable);
                    let live = self.liveness.observe(input, live, vote, now)?;
                    Some(Body::InputLiveness {
                        input,
                        live,
                        apply_ns: start,
                    })
                })
                .collect();
            let records = records(seen).into_iter().filter(|r| there(r.input));
            let records: Vec<_> = records.map(|r| (0, r)).collect();
            let own = |input, digest| own(seen, input, digest);
            bodies.extend(observed.input_entries(&records, 1, own, start));
            bodies
        };
        let mut records = Vec::new();
        for body in bodies {
            records.push(self.apply(&Entry {
                e_ns: start,
                floor_ns: 0,
                body,
            })?);
        }
        if !records.is_empty() {
            self.writer.write(records, Vec::new());
        }
        Ok(())
    }

    /// One turn of the leader at `now`, the tick starting at `start` being
    /// the one the state is reduced through: stamps the commands that are on
    /// disk, applies the entries, and hands them to the journal thread with
    /// each command's answer. Ends with the exit of a journal write that
    /// failed.
    pub fn turn<M: IndexMath>(&mut self, math: &M, start: u64, now: u64) -> Result<(), Exit> {
        self.writer.check()?;
        if self.writer.due() {
            let commands = self.commands.get();
            // A fault can still fall on a command whose tick is not
            // processed, and its Void needs the command's entry.
            let keep = commands.unprocessed();
            self.writer.compact(commands.encode(), keep);
            self.log.retain(|(i, _)| keep.is_some_and(|k| *i >= k));
        }
        self.contact.set_processed(Some(start), None);
        let mut leader = self.leader.take().unwrap_or_else(|| {
            self.writer.open();
            Leader::new(
                Lead::new(math, self.lead.0, self.lead.1),
                self.decls.clone(),
            )
        });
        let (mut settled, mut callers, mut answers) = (None, BTreeMap::new(), Vec::new());
        // A command its turn comes too late for, as one posted in the
        // start hold before any turn runs: the API answered it
        // `not_applied`, so it must not commit.
        let wait = (api::WAIT - api::UNQUEUE_MARGIN).as_nanos() as u64;
        let stale = now.saturating_sub(wait);
        while let Some(command) = self.writer.received() {
            settled = Some(command.number);
            let Received {
                envelope, caller, ..
            } = command;
            let id = envelope.id;
            let taken = match &caller {
                Some(_) if envelope.received.tai < stale => Err(Forward::NotLeading),
                // Nobody was told of its stamp, and the process died of it:
                // dropped, as a verdict voids one whose stamp is on disk.
                None if self.died_of(id.0) => {
                    let (id, name) = (mfdk_api::id_string(id), &envelope.name);
                    log::log(
                        events::FAULT_COMMAND_DROPPED,
                        &format!(
                            "command {id} ({name}) dropped: the process died in a call that ran on it"
                        ),
                        serde_json::json!({"id": id, "name": name}),
                    );
                    Err(Forward::NotLeading)
                }
                _ => leader.receive(envelope).map_err(Forward::Refused),
            };
            match (taken, caller) {
                (Ok(()), Some(caller)) => drop(callers.insert(id, caller)),
                (Err(why), Some(caller)) => answers.push((caller, Err(why))),
                (_, None) => {}
            }
        }
        let announced = [self.known.as_slice()];
        let enable = to_enable(
            self.commands.get().admission().enabled(),
            announced.iter().copied(),
        );
        let turn = (leader.queued() || !enable.is_empty()).then(|| {
            let commands = self.commands.get();
            let next = self.last + 1;
            let admission = commands.admission();
            leader.turn(math, &mut self.contact, admission, &announced, 1, next, now)
        });
        // Alone the leader always has an estimate, so it stamps or refuses
        // all it took: what `settled` says.
        debug_assert!(!leader.queued());
        let turn = turn.unwrap_or_default();
        for (id, why) in turn.refused {
            answers.extend(callers.remove(&id).map(|c| (c, Err(Forward::Refused(why)))));
        }
        let mut records = Vec::new();
        for entry in turn.entries {
            records.push(self.apply(&entry)?);
            leader.written(self.last, &entry, now);
            if let Body::Commands(commands) = &entry.body {
                for (envelope, stamp) in commands {
                    answers.extend(callers.remove(&envelope.id).map(|c| (c, Ok(*stamp))));
                }
            }
        }
        // A fault of the state on a command: the leader of one decides its
        // Void from its own report, as a lockstep leader does, and the
        // journaled verdict moves every replay past the entry.
        self.contact.set_fault(self.commands.get().fault());
        let (verdicts, _) = leader.faults(math, &mut self.contact, &self.log, |_, _| true, 1, now);
        for entry in verdicts {
            records.push(self.apply(&entry)?);
        }
        records.extend(settled.map(journal::Record::Settled));
        if !records.is_empty() {
            self.writer.write(records, answers);
        }
        self.leader = Some(leader);
        Ok(())
    }

    /// Whether the fault the record held at start is of a call that ran on
    /// the command `id`.
    fn died_of(&self, id: [u8; 16]) -> bool {
        let call = self.recorded.as_ref().and_then(|f| f.call.as_ref());
        call.is_some_and(|c| c.applied.contains(&id))
    }
}

#[cfg(test)]
#[path = "single_lane_test.rs"]
mod lane_test;
