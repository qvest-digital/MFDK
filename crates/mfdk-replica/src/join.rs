//! Class-3 joins: the core transfer, the replay's command order and its
//! speed.
//!
//! A class-3 component carries content from tick to tick in its signal
//! state, the `self` of `process`, which no snapshot holds. A replica that
//! joins or resyncs takes that state, its core, from a donor and replays
//! the ticks since:
//!
//! ```text
//! joiner                                       donor
//!   seed: the snapshot it holds, or the
//!   initial state; hold its own purges
//!   CoreRequest { horizon }  ---------------->  copies its core after a
//!                                               tick k0 whose successor
//!                            <----------------  starts at or after horizon
//!   CoreHead { k0, next, compute version, len }, then the bytes in chunks
//!   replay k0 + 1, k0 + 2, ...: commands from
//!   the seed and the log, inputs from history
//!   hand-off at the first tick boundary h at
//!   which the replay holds the signal state
//!   after h - 1; drop the replay, which
//!   releases the purges; shadow
//!
//!   a failure drops the replay too, releasing the purges; one that
//!   retries seeds again when Attempts::failed says
//! ```
//!
//! The core is the function's signal state as the function encodes it:
//! bytes to the MFDK, versioned by the function's `COMPUTE_VERSION`. The
//! replay's copy of the product state is its own and never becomes live:
//! the live reducer applied the log as usual and runs ahead of the tick,
//! so at the hand-off only the signal state moves.

use std::io;
use std::sync::Mutex;
use std::time::Duration;

use openraft::EntryPayload;
use serde::{Deserialize, Serialize};

use crate::Error;
use crate::admission::Admitted;
use crate::decide::Stage;
use crate::entry::{CommandId, Envelope};
use crate::state::State;
use crate::store::{PurgeHold, Store};
use crate::timeline::{Commands, Reduced, Slot};

/// The largest core any donor sends, in bytes: the transport ceiling,
/// above the component's declared largest signal state, which bounds a
/// core below it. A core travels in chunks of
/// [`SNAPSHOT_CHUNK`](crate::wire::SNAPSHOT_CHUNK), and the joiner holds
/// it whole before it decodes it; a larger one is refused for good.
pub const CORE_MAX: usize = 256 << 20;

/// A joiner's request for a donor's core.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoreRequest {
    /// The joiner's seed horizon, TAI ns: the last tick boundary its seed
    /// state was reduced through.
    pub horizon: u64,
}

impl CoreRequest {
    /// Whether a donor may copy its core after the tick before the one
    /// starting at `next`: the seed then holds no command of a tick the
    /// replay computes. A donor whose newest tick is too early waits for a
    /// later one.
    ///
    /// ```
    /// use mfdk_replica::join::CoreRequest;
    /// let request = CoreRequest { horizon: 40 };
    /// assert!(!request.admits(20));
    /// assert!(request.admits(40));
    /// ```
    pub fn admits(&self, next: u64) -> bool {
        next >= self.horizon
    }
}

/// A donor's signal state after tick `k0`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Core {
    pub k0: u64,
    /// The start of tick `k0 + 1`, TAI ns: the first tick the joiner
    /// replays.
    pub next: u64,
    /// The `COMPUTE_VERSION` of the donor's build, which versions the
    /// encoding.
    pub compute_version: u32,
    /// The signal state as the function encodes it.
    pub bytes: Vec<u8>,
}

/// The first answer to a core request: the core without its bytes, and
/// how many bytes follow in chunks.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoreHead {
    pub k0: u64,
    pub next: u64,
    pub compute_version: u32,
    pub len: u64,
}

impl Core {
    /// Whether a joiner built under `compute_version` takes this core. A
    /// core of another version is refused for good: the joiner rebuilds
    /// from its product state, as it does for one that does not decode.
    pub fn check(&self, compute_version: u32) -> Result<(), Failed> {
        if self.compute_version == compute_version {
            Ok(())
        } else {
            Err(Failed::Refused)
        }
    }

    pub(crate) fn head(&self) -> CoreHead {
        CoreHead {
            k0: self.k0,
            next: self.next,
            compute_version: self.compute_version,
            len: self.bytes.len() as u64,
        }
    }
}

/// Why a donor sent no core.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoreRefused {
    /// It holds no signal state the request admits: it is joining itself,
    /// runs no class-3 component, or copied a tick before the request's
    /// horizon.
    NotBuilt,
    /// The encoded core is `bytes` long, more than the component's
    /// declared largest signal state or [`CORE_MAX`].
    TooLarge { bytes: u64 },
}

/// Why a join attempt ended without a hand-off. Every attempt ends by
/// dropping its [`Replay`], which releases the purges it held.
#[derive(Debug)]
pub enum Failed {
    /// The replay runs too slowly to finish while its first inputs stay in
    /// the history ([`Budget::judge`]), or read an input index the history
    /// no longer holds. Reported as `replay_too_slow`; the joiner stays
    /// running and unready.
    TooSlow,
    /// A snapshot install replaced the log under the replay: the caller
    /// raises it on [`Change::Installed`](crate::store::Change::Installed).
    Installed,
    /// The store lacks this entry, which the replay needs.
    MissingEntry(u64),
    /// A snapshot of the joiner's own came due while the replay held its
    /// purges ([`PurgeHold::deferred`]). The next attempt seeds from it
    /// as soon as the store saved it ([`Retry::Saved`]).
    SnapshotDue,
    /// A decision the log committed contradicts a command the replay took
    /// or held back: its copy left the committed timeline.
    Diverged,
    /// The donor holds no core the request admits yet. The next attempt
    /// asks the donor [`Contact::donor`](crate::contact::Contact::donor)
    /// names then.
    NoCore,
    /// The core did not arrive: the donor was unreachable, or the
    /// connection dropped or broke the answers' order mid-core, as the io
    /// error of the core call says.
    Transfer(io::Error),
    /// The donor's core is this many bytes, more than the component's
    /// declared largest signal state or [`CORE_MAX`]: refused for good, and
    /// the joiner rebuilds as for [`Failed::Refused`].
    TooLarge(u64),
    /// The core is of another `COMPUTE_VERSION` or does not decode:
    /// refused for good, and the joiner rebuilds from its product state.
    Refused,
    /// The replay computed tick `tick` without the denormal mode, or its
    /// `process` changed the mode: the state would differ from the set's.
    Fpenv { tick: u64 },
    /// The copy faulted in `stage` of the tick at boundary `at`: `reduce`
    /// or `process` panicked there, or `derive` erred. The set may not
    /// share the fault, so the next attempt takes a core past it.
    Fault { stage: Stage, at: u64 },
    /// Tick `tick` reads input `input` apart from the set: the replica
    /// cannot judge the input's committed flow, or reads a flow of
    /// another digest. The replay did not run the tick.
    Apart { tick: u64, input: usize },
    /// The copy refused an entry the live state refuses too: the replica
    /// exits with the error's code.
    Exit(Error),
}

impl Failed {
    /// Whether the joiner tries again ([`Attempts::failed`]). It does not
    /// for a core it refused for good, nor for an exit.
    ///
    /// ```
    /// use std::io;
    /// use mfdk_replica::join::{CoreRefused, Failed};
    /// assert!(Failed::from(CoreRefused::NotBuilt).retries());
    /// assert!(!Failed::from(CoreRefused::TooLarge { bytes: 1 << 30 }).retries());
    /// let dropped = io::Error::from(io::ErrorKind::ConnectionAborted);
    /// assert!(Failed::from(dropped).retries());
    /// assert!(Failed::Fpenv { tick: 3 }.retries());
    /// ```
    pub fn retries(&self) -> bool {
        !matches!(
            self,
            Failed::TooLarge(_) | Failed::Refused | Failed::Exit(_)
        )
    }
}

impl From<CoreRefused> for Failed {
    fn from(refused: CoreRefused) -> Failed {
        match refused {
            CoreRefused::NotBuilt => Failed::NoCore,
            CoreRefused::TooLarge { bytes } => Failed::TooLarge(bytes),
        }
    }
}

impl From<io::Error> for Failed {
    fn from(e: io::Error) -> Failed {
        Failed::Transfer(e)
    }
}

/// How long a joiner waits after its `failures`-th failure that backs off,
/// the first being 1: 1 s, doubling, up to 30 s.
///
/// ```
/// use std::time::Duration;
/// use mfdk_replica::join::retry_after;
/// assert_eq!(retry_after(1), Duration::from_secs(1));
/// assert_eq!(retry_after(3), Duration::from_secs(4));
/// assert_eq!(retry_after(40), Duration::from_secs(30));
/// ```
pub fn retry_after(failures: u32) -> Duration {
    let doubled = 1u64 << failures.saturating_sub(1).min(5);
    Duration::from_secs(doubled.min(30))
}

/// When a joiner seeds again after a failed attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retry {
    /// As soon as the store saved the snapshot that came due, which
    /// [`Store::snapshot_due`] turning false shows, with no wait: the next
    /// attempt then has the log's whole snapshot period.
    Saved,
    /// After this wait. After a [`Failed::SnapshotDue`], also not before
    /// the store saved the snapshot that came due, as for
    /// [`Retry::Saved`]: no attempt seeds while [`Store::snapshot_due`] is
    /// true, since it would fail at its first append, its core requested
    /// for nothing.
    After(Duration),
    /// Never: the joiner rebuilds, or exits with the error's code.
    Never,
}

/// The failed attempts of one join, from its first attempt to its
/// hand-off: when the next one seeds, and whether the joiner reports
/// `replay_too_slow`. The hand-off ends the join; the next join starts
/// with new `Attempts`.
#[derive(Clone, Copy, Debug)]
pub struct Attempts {
    /// The [`Budget::history`] every attempt of the join keeps within.
    history: u64,
    /// The failures that backed off.
    backoffs: u32,
    /// How long the attempts in a row that each ended
    /// [`Failed::SnapshotDue`] ran, each from its core request to its end,
    /// ns: a wait between two of them counts toward none.
    cut: Option<u64>,
    too_slow: bool,
}

impl Attempts {
    /// The attempts of a join whose replay reads inputs that stay readable
    /// for `history` ns, as [`Budget::history`].
    pub fn new(history: u64) -> Attempts {
        Attempts {
            history,
            backoffs: 0,
            cut: None,
            too_slow: false,
        }
    }

    /// Takes `history` ns as [`Budget::history`] from the next failure on:
    /// an input whose flow opened since the join began bounds it then.
    pub fn set_history(&mut self, history: u64) {
        self.history = history;
    }

    /// Records an attempt that asked for its core at `requested` and ended
    /// in `failed` at `now`, TAI ns, and says when the next one seeds. A
    /// snapshot that came due counts toward no backoff, so a steady
    /// snapshot period shorter than the backoff cannot starve the join:
    /// the next attempt seeds as soon as the store saved it. While the
    /// joiner reports `replay_too_slow` ([`Attempts::too_slow`]), a
    /// snapshot end backs off too, like every other failure that retries,
    /// so each attempt costs its donor a core copy at most once a wait,
    /// once per 30 s when the backoff reached its cap. Each failure that
    /// backs off waits [`retry_after`] the failures that backed off so far,
    /// and a [`Failed::SnapshotDue`] that backs off also waits for the
    /// save ([`Retry::After`]).
    ///
    /// ```
    /// use std::time::Duration;
    /// use mfdk_replica::join::{Attempts, Failed, Retry};
    /// const S: u64 = 1_000_000_000;
    /// let mut attempts = Attempts::new(2 * S);
    /// let wait = |s| Retry::After(Duration::from_secs(s));
    /// assert_eq!(attempts.failed(&Failed::NoCore, 0, S), wait(1));
    /// assert_eq!(attempts.failed(&Failed::SnapshotDue, 2 * S, 3 * S), Retry::Saved);
    /// assert_eq!(attempts.failed(&Failed::TooSlow, 3 * S, 4 * S), wait(2));
    /// assert_eq!(attempts.failed(&Failed::SnapshotDue, 6 * S, 7 * S), wait(4));
    /// assert_eq!(attempts.failed(&Failed::Refused, 11 * S, 12 * S), Retry::Never);
    /// ```
    pub fn failed(&mut self, failed: &Failed, requested: u64, now: u64) -> Retry {
        if !failed.retries() {
            return Retry::Never;
        }
        let judged = match failed {
            Failed::SnapshotDue => {
                let ran = self.cut.unwrap_or(0) + now.saturating_sub(requested);
                self.cut = Some(ran);
                ran > self.history
            }
            other => {
                self.cut = None;
                matches!(other, Failed::TooSlow)
            }
        };
        self.too_slow |= judged;
        if !self.too_slow && matches!(failed, Failed::SnapshotDue) {
            return Retry::Saved;
        }
        self.backoffs += 1;
        Retry::After(retry_after(self.backoffs))
    }

    /// Records that the running attempt's replay was judged to keep its
    /// budget ([`Pace::Keeping`]): a measurement passed, so the joiner no
    /// longer reports `replay_too_slow`, and its next snapshot end seeds as
    /// soon as the store saved the snapshot. A run of snapshot ends keeps
    /// the time it ran.
    pub fn kept(&mut self) {
        self.too_slow = false;
    }

    /// Whether the joiner reports `replay_too_slow`: from an attempt judged
    /// too slow ([`Failed::TooSlow`]), or from the end of a run of attempts
    /// in a row that each ended [`Failed::SnapshotDue`] and that together
    /// ran longer than the history, the bound [`Budget::judge`] holds one
    /// attempt to: the replay does not finish within the log's snapshot
    /// period. It reports so until a later replay keeps its budget
    /// ([`Attempts::kept`]) or the hand-off; a failure that measured
    /// nothing ends no report. Otherwise a joiner that has not handed off
    /// reports join progress, its state not built.
    ///
    /// ```
    /// use mfdk_replica::join::{Attempts, Failed};
    /// const S: u64 = 1_000_000_000;
    /// let mut attempts = Attempts::new(2 * S);
    /// attempts.failed(&Failed::SnapshotDue, 0, S);
    /// attempts.failed(&Failed::SnapshotDue, S, 2 * S);
    /// assert!(!attempts.too_slow(), "two seconds of history");
    /// attempts.failed(&Failed::SnapshotDue, 2 * S, 3 * S);
    /// assert!(attempts.too_slow());
    /// attempts.failed(&Failed::NoCore, 4 * S, 5 * S);
    /// assert!(attempts.too_slow(), "no replay ran");
    /// attempts.kept();
    /// assert!(!attempts.too_slow());
    /// ```
    pub fn too_slow(&self) -> bool {
        self.too_slow
    }
}

/// The replay ticks and the replayed input judged before a first verdict:
/// a cold first tick weighs at most an eighth, and 50 ms of input outlasts
/// a scheduler slice at the shortest ticks.
pub const JUDGE_TICKS: u64 = 8;
pub const JUDGE_INPUT_NS: u64 = 50_000_000;

/// The join budget of one attempt, in ns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    /// From the core request to the first replayed tick: the donor's
    /// copy, the transfer and the decode.
    pub prepared: u64,
    /// How far the live tick ran ahead of the replay's first tick when the
    /// replay started.
    pub lag: u64,
    /// How long an input index stays readable: the input history less the
    /// read window.
    pub history: u64,
}

/// A verdict of [`Budget::judge`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pace {
    /// Too little replayed to judge.
    Judging,
    /// The replay finishes within the budget at the speed measured.
    Keeping,
    /// It does not: the attempt fails as `replay_too_slow`.
    TooSlow,
}

impl Budget {
    /// Judges a replay that replayed `ticks` ticks holding `input` ns of
    /// input in `wall` ns since it started. Its speed is `input / wall`. At
    /// or below real time it never catches up; faster, it catches the lag
    /// up in `lag / (speed - 1)`, and it keeps the budget while that and
    /// the preparation stay within the history:
    /// `prepared + lag x wall / (input - wall) <= history`. A dip in speed
    /// therefore fails the attempt only while the budget is missed.
    ///
    /// ```
    /// use mfdk_replica::join::{Budget, Pace};
    /// const MS: u64 = 1_000_000;
    /// let budget = Budget { prepared: 100 * MS, lag: 200 * MS, history: 500 * MS };
    /// assert_eq!(budget.judge(4, 80 * MS, 40 * MS), Pace::Judging);
    /// // Twice real time: 100 + 200 = 300 ms within 500 ms.
    /// assert_eq!(budget.judge(10, 100 * MS, 50 * MS), Pace::Keeping);
    /// // 1.5 times: 100 + 400 = 500 ms, still within.
    /// assert_eq!(budget.judge(10, 150 * MS, 100 * MS), Pace::Keeping);
    /// // 1.25 times: 100 + 800 ms, past it.
    /// assert_eq!(budget.judge(10, 125 * MS, 100 * MS), Pace::TooSlow);
    /// ```
    pub fn judge(&self, ticks: u64, input: u64, wall: u64) -> Pace {
        if ticks < JUDGE_TICKS || input < JUDGE_INPUT_NS {
            return Pace::Judging;
        }
        let gain = u128::from(input.saturating_sub(wall));
        if gain == 0 {
            return Pace::TooSlow;
        }
        let catch_up = (u128::from(self.lag) * u128::from(wall)).div_ceil(gain);
        if u128::from(self.prepared) + catch_up <= u128::from(self.history) {
            Pace::Keeping
        } else {
            Pace::TooSlow
        }
    }
}

/// One join attempt's copy of the command log: the seed's state and every
/// committed entry above it, taken out tick by tick in apply order with
/// the log's restamps and voids, as the live reducer takes them. Its
/// product state is the replay's own and never becomes live. It holds the
/// voter's own purges while it lives.
pub struct Replay {
    commands: Commands,
    horizon: u64,
    /// The index of the last entry applied to the copy.
    applied: u64,
    hold: PurgeHold,
}

impl Replay {
    /// Holds the purges of `store` and seeds a replay from it into
    /// `empty`, the empty command log of this build and instance: the
    /// snapshot the store holds, received or its own, else the initial
    /// state while the log still starts at the first index. `None`, the
    /// hold released, when neither holds or the snapshot's state diverged:
    /// the joiner waits for a snapshot. A snapshot this build refuses is
    /// refused here as at start.
    pub fn seed(store: &Store, mut empty: Commands) -> Result<Option<Replay>, Error> {
        let hold = store.hold_purges();
        let (horizon, applied) = match store.snapshot() {
            Some((meta, data)) => {
                empty.decode(&data)?;
                if empty.diverged() {
                    return Ok(None);
                }
                let last = meta.last_log_id.map_or(0, |l| l.index);
                (empty.product().0, last)
            }
            None if store.purged().is_none() => (0, 0),
            None => return Ok(None),
        };
        Ok(Some(Replay {
            commands: empty,
            horizon,
            applied,
            hold,
        }))
    }

    /// The committed observations through the copy's last applied entry.
    pub fn observed(&self) -> &crate::observe::Observed {
        self.commands.observed()
    }

    /// The core request this seed makes.
    pub fn request(&self) -> CoreRequest {
        CoreRequest {
            horizon: self.horizon,
        }
    }

    /// Applies the entries `store` holds above the last one applied, in
    /// log order, through index `through`, the last the log committed.
    /// Never call it from the store's observer. Fails once a snapshot of
    /// the voter's own came due while held, so the hold ends within the
    /// store's bound; on an entry the store lacks; and on a decision that
    /// contradicts what the copy took ([`Commands::diverged`]).
    pub fn catch_up(&mut self, store: &Store, through: u64) -> Result<(), Failed> {
        if self.hold.deferred() {
            return Err(Failed::SnapshotDue);
        }
        self.apply_through(store, through)
    }

    fn apply_through(&mut self, store: &Store, through: u64) -> Result<(), Failed> {
        while self.applied < through {
            let next = self.applied + 1;
            let entry = store.entry(next).ok_or(Failed::MissingEntry(next))?;
            let body = match &entry.payload {
                EntryPayload::Normal(body) => Some(&body[..]),
                _ => None,
            };
            self.commands
                .apply(entry.log_id, body)
                .map_err(Failed::Exit)?;
            self.applied = next;
            if self.commands.diverged() {
                return Err(Failed::Diverged);
            }
        }
        Ok(())
    }

    /// Takes out the commands of the tick starting at `start` and hands
    /// them to `reduce`, as [`Commands::advance`] does. `None`, taking
    /// nothing:
    /// - while the live reducer has not reduced through `start` (`live`,
    ///   the first value of its [`Commands::product`]);
    /// - while an entry holding a command due by then is `unresolved`, as
    ///   [`Contact::unresolved_anywhere`](crate::contact::Contact::unresolved_anywhere)
    ///   lists it: the replay applies what the log decided, so it waits
    ///   for the decision;
    /// - while the copy has not applied through `committed`, the index
    ///   the live timeline applied last, read with `live` under the
    ///   timeline's lock ([`Commands::applied`]): every command the live
    ///   reducer took came from an entry up to it, so the copy holds them
    ///   before it takes anything: [`Replay::catch_up`], then again.
    pub fn advance<R: Into<Reduced>>(
        &mut self,
        start: u64,
        live: u64,
        unresolved: impl Fn(u64) -> bool,
        committed: impl FnOnce() -> u64,
        reduce: impl FnOnce(&[(Slot, Envelope)]) -> R,
    ) -> Option<Vec<(Slot, Envelope)>> {
        if start > live
            || self.commands.due_through(start).any(|s| unresolved(s.1))
            || self.applied < committed()
        {
            return None;
        }
        Some(self.commands.advance(start, |_| false, reduce))
    }

    /// Takes that `process` ran the tick at boundary `start` on the
    /// replay, one the copy does not halt, as the decider takes it from
    /// the tick thread. A fault there fails the attempt instead
    /// ([`Failed::Fault`]).
    pub fn ran(&mut self, start: u64) {
        self.commands.processed(start);
    }

    /// What became of each command in the copy since the last call, in
    /// the order it was recorded ([`Commands::take_outcomes`]).
    pub fn take_outcomes(&mut self) -> Vec<(u64, CommandId, Admitted)> {
        self.commands.take_outcomes()
    }

    /// The tick boundaries the copy's commands halt at
    /// ([`Commands::halt_intervals`]), as a tick thread reads them.
    pub fn halt_intervals(&self) -> [Option<(u64, u64)>; 2] {
        self.commands.halt_intervals()
    }

    /// The tick boundary the copy's product state was last recorded at, and
    /// that state as the function encoded it.
    pub fn product(&self) -> (u64, &[u8]) {
        self.commands.product()
    }

    /// How often the copy's product state was replaced
    /// ([`Commands::resets`]).
    pub fn resets(&self) -> u64 {
        self.commands.resets()
    }

    /// The id of the last command the copy's state applied
    /// ([`Commands::last`]).
    pub fn last(&self) -> Option<CommandId> {
        self.commands.last()
    }

    /// The last entry applied to the copy.
    pub fn applied(&self) -> u64 {
        self.applied
    }
}

/// Computes the timeline of `live`, which a decision contradicted, again
/// from `store`: its snapshot, then its log up to the entry `live` applied
/// last, where each decision comes before the reducer takes what it
/// decides. False, `live` left as it is, when it is contradicted no
/// longer, or the store leads to no sound one: its snapshot was taken past
/// the apply point of a command decided after it, or its log no longer
/// reaches back to it. `live` is locked for the swap alone, not for the
/// replay. A snapshot put off while `live` is contradicted stays due
/// ([`crate::state::State::sound`]) and ends no replay here.
pub fn recompute(store: &Store, live: &Mutex<Commands>) -> Result<bool, Error> {
    let lock = || live.lock().unwrap_or_else(|e| e.into_inner());
    let empty = lock().emptied();
    let Some(mut replay) = Replay::seed(store, empty)? else {
        return Ok(false);
    };
    loop {
        let applied = lock().applied();
        match replay.apply_through(store, applied) {
            Ok(()) => {}
            Err(Failed::Exit(e)) => return Err(e),
            Err(_) => return Ok(false),
        }
        let mut live = lock();
        if !live.diverged() {
            return Ok(false);
        }
        if live.applied() == replay.applied {
            live.retake(replay.commands);
            return Ok(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use openraft::storage::RaftLogStorage;
    use openraft::{Entry, SnapshotMeta};
    use tempfile::TempDir;

    use super::*;
    use crate::TypeConfig;
    use crate::entry::{Body, Verdict, Void};
    use crate::store::{RETAINED, SNAPSHOT_ENTRIES, store_bound};
    use crate::timeline::tests::{at, body, command, enabled, known};

    const S: u64 = 1_000_000_000;

    fn normal(index: u64, bytes: Vec<u8>) -> Entry<TypeConfig> {
        Entry {
            log_id: at(index),
            payload: EntryPayload::Normal(bytes),
        }
    }

    fn seeded(r: &Replay) -> (u64, u64) {
        (r.applied, r.horizon)
    }

    use crate::timeline::tests::ids;
    fn decide(index: u64, verdicts: Vec<Verdict>) -> Vec<u8> {
        body(Body::Decide { index, verdicts })
    }

    fn save(store: &Store, c: &Commands, last: u64) {
        let meta = SnapshotMeta {
            last_log_id: Some(at(last)),
            ..Default::default()
        };
        store.save_snapshot(&meta, &c.encode()).unwrap();
    }

    /// A store holding `entries`, and a snapshot of `seed` through its
    /// last entry when given.
    fn store(entries: Vec<Entry<TypeConfig>>, seed: Option<(&Commands, u64)>) -> (TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 64 << 20).unwrap();
        store.keep(entries).unwrap();
        if let Some((c, last)) = seed {
            save(&store, c, last);
        }
        (dir, store)
    }

    // The seed is the snapshot the store holds, with its reduced horizon;
    // without one, the initial state while the log starts at index 1.
    #[tokio::test]
    async fn the_seed_is_the_snapshot_held_or_the_initial_state() {
        let mut c = enabled();
        c.advance(3 * S, |_| false, |_| b"three".to_vec());
        let (_d1, held) = store(vec![], Some((&c, 1)));
        let replay = Replay::seed(&held, known()).unwrap().unwrap();
        assert_eq!(seeded(&replay), (1, 3 * S));
        assert_eq!(replay.request(), CoreRequest { horizon: 3 * S });
        assert_eq!(replay.product(), (3 * S, &b"three"[..]));

        let (_d2, fresh) = store(vec![normal(1, vec![])], None);
        let replay = Replay::seed(&fresh, known()).unwrap().unwrap();
        assert_eq!(seeded(&replay), (0, 0));

        let (_d3, mut purged) = store(vec![normal(1, vec![]), normal(2, vec![])], None);
        purged.purge(at(1)).await.unwrap();
        assert!(Replay::seed(&purged, known()).unwrap().is_none());

        let mut other = Commands::new(BTreeMap::new(), [7; 32], Default::default());
        other.advance(S, |_| false, |_| vec![]);
        let (_d4, foreign) = store(vec![], Some((&other, 1)));
        let err = Replay::seed(&foreign, known()).err().unwrap();
        assert_eq!(err.exit_code(), 78);
    }

    // A snapshot whose state left the committed timeline seeds nothing.
    #[test]
    fn a_diverged_snapshot_is_no_seed() {
        let mut c = enabled();
        let one = body(Body::Commands(vec![command(1, None, 2 * S)]));
        c.apply(at(2), Some(&one)).unwrap();
        c.advance(2 * S, |_| false, |_| vec![]);
        let restamp = Verdict::Restamp {
            apply_ns: 3 * S,
            count: 1,
        };
        c.apply(at(3), Some(&decide(2, vec![restamp]))).unwrap();
        assert!(c.diverged());
        let (_d, s) = store(vec![], Some((&c, 3)));
        assert!(Replay::seed(&s, known()).unwrap().is_none());
    }

    // Command 1 applied, command 2 was held back; the leader voids 1 and
    // lets 2 stand, so the timeline is contradicted twice. Computed again
    // it applies 2 alone, still holds back 3, which no decision came for,
    // and says of 1 what the log says. A snapshot from before the commands
    // leads there too; one taken once 1 applied leads nowhere, and the
    // timeline stays as it was.
    #[test]
    fn a_contradicted_timeline_comes_again_from_the_store() {
        let entries = || {
            let one = |id| body(Body::Commands(vec![command(id, None, S)]));
            let enable = Body::EnableCommands(vec![("cut".into(), [1; 32])]);
            vec![
                normal(1, body(enable)),
                normal(2, one(1)),
                normal(3, one(2)),
                normal(4, decide(2, vec![Verdict::Void(Void::Late)])),
                normal(5, decide(3, vec![Verdict::Stands])),
                normal(6, one(3)),
                normal(7, body(Body::Commands(vec![command(4, None, 2 * S)]))),
            ]
        };
        let reduce = |due: &[(Slot, Envelope)]| ids(due);
        let apply = |c: &mut Commands, e: &Entry<TypeConfig>| {
            let EntryPayload::Normal(b) = &e.payload else {
                unreachable!()
            };
            c.apply(e.log_id, Some(b)).unwrap();
        };
        for (snapshot, sound) in [(None, true), (Some(1), true), (Some(3), false)] {
            let mut live = known();
            let mut seed = None;
            for e in entries() {
                let index = e.log_id.index;
                if index == 4 {
                    live.advance(2 * S, |i| i == 3, reduce);
                    live.processed(2 * S);
                }
                apply(&mut live, &e);
                if snapshot == Some(index) {
                    let mut c = known();
                    entries()[..index as usize]
                        .iter()
                        .for_each(|e| apply(&mut c, e));
                    if index == 3 {
                        c.advance(2 * S, |i| i == 3, reduce);
                    }
                    seed = Some((c, index));
                }
            }
            assert!(live.diverged());
            let (_dir, store) = store(entries(), seed.as_ref().map(|(c, i)| (c, *i)));
            let before = (live.resets(), live.applied());
            let live = Mutex::new(live);
            assert_eq!(recompute(&store, &live).unwrap(), sound, "{snapshot:?}");
            assert!(!recompute(&store, &live).unwrap(), "once");
            let mut live = live.into_inner().unwrap();
            assert_eq!(live.diverged(), !sound);
            if !sound {
                assert_eq!(live.product(), (2 * S, &[1][..]));
                assert_eq!((live.resets(), live.applied()), before);
                continue;
            }
            assert_eq!((live.resets(), live.applied()), (before.0 + 1, before.1));
            let outcomes = live.take_outcomes().len();
            assert_eq!((outcomes, live.take_settled().len()), (4, 1), "kept once");
            live.keep_changes();
            live.advance(S, |i| i == 6, reduce);
            live.advance(2 * S, |i| i == 6, reduce);
            assert_eq!(live.take_changes().len(), 1, "of a state passed again");
            assert_eq!(live.product(), (2 * S, &[4][..]));
            assert!(live.observed().held_back.contains_key(&6));
            assert_eq!(live.unprocessed(), Some(6), "a processed tick is kept");
            let fate = |id| live.record_of(CommandId([id; 16])).unwrap().fate;
            assert!(matches!(fate(1), Some(crate::timeline::Fate::Refused(_))));
            assert_eq!(fate(2), Some(crate::timeline::Fate::Applied));
        }
    }

    // The log goes on while the timeline is computed again: entries reach
    // the store and the live timeline, and the snapshot put off since the
    // decision is due. The replay takes them all.
    #[test]
    fn a_timeline_is_computed_again_while_the_log_goes_on() {
        let one = |id, at| body(Body::Commands(vec![command(id, None, at)]));
        let enable = Body::EnableCommands(vec![("cut".into(), [1; 32])]);
        let void = decide(2, vec![Verdict::Void(Void::Late)]);
        let mut entries = vec![normal(1, body(enable)), normal(2, one(1, S))];
        entries.push(normal(3, void));
        entries.extend((4..4_000).map(|i| normal(i, vec![])));
        for e in &mut entries[3..] {
            e.payload = EntryPayload::Blank;
        }
        let apply = |c: &mut Commands, e: &Entry<TypeConfig>| {
            let bytes = match &e.payload {
                EntryPayload::Normal(b) => Some(&b[..]),
                _ => None,
            };
            c.apply(e.log_id, bytes).unwrap();
        };
        let mut live = known();
        apply(&mut live, &entries[0]);
        apply(&mut live, &entries[1]);
        live.advance(S, |_| false, ids);
        entries[2..].iter().for_each(|e| apply(&mut live, e));
        assert!(live.diverged());
        let (_dir, store) = store(entries, None);
        store.snapshot_every(1);
        let live = Mutex::new(live);
        let _core = store.hold_purges();
        std::thread::scope(|s| {
            s.spawn(|| {
                for i in 4_000..4_200 {
                    let e = normal(i, one((i - 4_000) as u8 + 2, 2 * S));
                    store.keep(vec![e.clone()]).unwrap();
                    apply(&mut live.lock().unwrap(), &e);
                }
            });
            while store.entry(4_001).is_none() {
                std::thread::yield_now();
            }
            assert!(recompute(&store, &live).unwrap());
        });
        let mut live = live.into_inner().unwrap();
        assert_eq!(live.applied(), 4_199);
        live.advance(2 * S, |_| false, ids);
        let all: Vec<u8> = (0..200).map(|i| i + 2).collect();
        assert_eq!(live.product().1, all, "every command but the voided one");
    }

    // The copy takes commands in apply order, not log order, and follows
    // a restamp and a void decided after the commands were logged.
    #[tokio::test]
    async fn the_replay_takes_commands_in_apply_order_with_the_logs_decisions() {
        let seed = enabled();
        let late = body(Body::Commands(vec![command(1, None, 4 * S)]));
        let early = body(Body::Commands(vec![command(2, None, 2 * S)]));
        let moved = body(Body::Commands(vec![command(3, None, 2 * S)]));
        let voided = body(Body::Commands(vec![command(4, None, 3 * S)]));
        let restamp = Verdict::Restamp {
            apply_ns: 5 * S,
            count: 1,
        };
        let log = vec![
            normal(1, vec![]),
            normal(2, late),
            normal(3, early),
            normal(4, moved),
            normal(5, voided),
            normal(6, decide(4, vec![restamp])),
            normal(7, decide(5, vec![Verdict::Void(Void::Late)])),
        ];
        let (_d, s) = store(log, Some((&seed, 1)));
        let mut replay = Replay::seed(&s, known()).unwrap().unwrap();
        replay.catch_up(&s, 7).unwrap();
        let mut taken = vec![];
        for t in 1..=5 {
            let due = replay.advance(t * S, u64::MAX, |_| false, || 7, |_| vec![t as u8]);
            taken.push(ids(&due.unwrap()));
        }
        assert_eq!(taken, [vec![], vec![2], vec![], vec![1], vec![3]]);
        assert_eq!(replay.product(), (5 * S, &[5u8][..]));
    }

    // The replay never runs ahead of the live reducer, and waits on an
    // entry the log has not decided.
    #[tokio::test]
    async fn the_replay_waits_for_the_live_reducer_and_for_decisions() {
        let seed = enabled();
        let one = body(Body::Commands(vec![command(1, None, 2 * S)]));
        let (_d, s) = store(vec![normal(1, vec![]), normal(2, one)], Some((&seed, 1)));
        let mut replay = Replay::seed(&s, known()).unwrap().unwrap();
        replay.catch_up(&s, 2).unwrap();
        let unresolved = |i| i == 2;
        assert!(
            replay
                .advance(2 * S, S, |_| false, || 2, |_| vec![])
                .is_none()
        );
        assert!(
            replay
                .advance(2 * S, 2 * S, unresolved, || 2, |_| vec![])
                .is_none()
        );
        assert!(
            replay
                .advance(S, 2 * S, unresolved, || 2, |_| vec![])
                .is_some()
        );
        let due = replay.advance(2 * S, 2 * S, |_| false, || 2, |_| vec![]);
        assert_eq!(ids(&due.unwrap()), [1]);
    }

    // The contact core stops listing an entry as unresolved once the
    // decision on it commits. The copy that has not applied that decision
    // yet takes nothing until it has, so the command moves with the
    // restamp and is not taken at its old slot.
    #[tokio::test]
    async fn the_replay_takes_nothing_before_it_applied_what_the_log_committed() {
        let seed = enabled();
        let one = body(Body::Commands(vec![command(1, None, 2 * S)]));
        let restamp = Verdict::Restamp {
            apply_ns: 3 * S,
            count: 1,
        };
        let log = vec![
            normal(1, vec![]),
            normal(2, one),
            normal(3, decide(2, vec![restamp])),
        ];
        let (_d, s) = store(log, Some((&seed, 1)));
        let mut replay = Replay::seed(&s, known()).unwrap().unwrap();
        replay.catch_up(&s, 2).unwrap();
        let settled = |_| false;
        assert!(
            replay
                .advance(2 * S, 2 * S, settled, || 3, |_| vec![])
                .is_none()
        );
        replay.catch_up(&s, 3).unwrap();
        let due = replay.advance(2 * S, 2 * S, settled, || 3, |_| vec![]);
        assert!(ids(&due.unwrap()).is_empty());
        let due = replay.advance(3 * S, 3 * S, settled, || 3, |_| vec![]);
        assert_eq!(ids(&due.unwrap()), [1]);
    }

    // A decision that restamps a command the copy already took fails the
    // attempt: the copy is off the committed timeline.
    #[tokio::test]
    async fn a_decision_against_a_command_taken_fails_the_attempt() {
        let seed = enabled();
        let one = body(Body::Commands(vec![command(1, None, 2 * S)]));
        let (_d, s) = store(vec![normal(1, vec![]), normal(2, one)], Some((&seed, 1)));
        let mut replay = Replay::seed(&s, known()).unwrap().unwrap();
        replay.catch_up(&s, 2).unwrap();
        let due = replay.advance(2 * S, 2 * S, |_| false, || 2, |_| vec![]);
        assert_eq!(ids(&due.unwrap()), [1]);
        let restamp = Verdict::Restamp {
            apply_ns: 3 * S,
            count: 1,
        };
        s.keep(vec![normal(3, decide(2, vec![restamp]))]).unwrap();
        let failed = replay.catch_up(&s, 3);
        assert!(matches!(failed, Err(Failed::Diverged)), "{failed:?}");
        assert!(failed.unwrap_err().retries());
    }

    // An entry the store no longer holds fails the attempt.
    #[tokio::test]
    async fn a_missing_entry_fails_the_attempt() {
        let seed = enabled();
        let one = body(Body::Commands(vec![command(1, None, 2 * S)]));
        let log = vec![normal(1, vec![]), normal(2, one), normal(3, vec![])];
        let (_d, mut s) = store(log, Some((&seed, 1)));
        let mut replay = Replay::seed(&s, known()).unwrap().unwrap();
        replay.catch_up(&s, 2).unwrap();
        s.purge(at(3)).await.unwrap();
        assert!(matches!(
            replay.catch_up(&s, 3),
            Err(Failed::MissingEntry(3))
        ));
        assert_eq!(replay.applied(), 2);
    }

    // A replay holds the store's own purges while it lives, and ends its
    // attempt once a snapshot comes due, here by bytes. Attempt after
    // attempt, each one too slow, the store takes that snapshot between
    // them, as openraft does when asked, and never fills: an attempt that
    // went on to SNAPSHOT_ENTRIES of these entries would outgrow the
    // log's share.
    #[tokio::test]
    async fn the_purge_hold_ends_with_the_attempt_and_never_fills_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path(), store_bound(1 << 10)).unwrap();
        save(&s, &enabled(), 0);
        let mut large = command(1, None, 2 * S);
        large.0.args = vec![0; 60 << 10];
        let large = body(Body::Commands(vec![large]));
        let mut last = 0;
        for attempt in 0..4 {
            let mut replay = Replay::seed(&s, known()).unwrap().unwrap();
            let first = last;
            while last - first < SNAPSHOT_ENTRIES {
                last += 1;
                s.keep(vec![normal(last, large.clone())]).unwrap();
                if let Err(failed) = replay.catch_up(&s, last) {
                    assert!(matches!(failed, Failed::SnapshotDue), "{failed:?}");
                    break;
                }
            }
            assert!(last - first < SNAPSHOT_ENTRIES, "attempt {attempt}");
            assert!(s.snapshot_due(), "attempt {attempt}");
            drop(replay);
            let mut c = enabled();
            c.advance(last, |_| false, |_| vec![]);
            save(&s, &c, last);
            RaftLogStorage::purge(&mut s.clone(), at(last - RETAINED))
                .await
                .unwrap();
            assert!(!s.is_full(), "attempt {attempt}");
        }
    }

    // A run of attempts cut short by snapshots reports join progress and
    // counts toward no backoff until it outlasts the history; a replay
    // judged too slow reports at once.
    #[test]
    fn a_run_of_snapshot_ends_is_too_slow_once_it_outlasts_the_history() {
        let wait = |s| Retry::After(Duration::from_secs(s));
        let mut attempts = Attempts::new(2 * S);
        for k in 0..2 {
            let retry = attempts.failed(&Failed::SnapshotDue, k * S, (k + 1) * S);
            assert_eq!(retry, Retry::Saved);
            assert!(!attempts.too_slow(), "after {k} s");
        }
        assert_eq!(attempts.failed(&Failed::SnapshotDue, 2 * S, 3 * S), wait(1));
        assert!(attempts.too_slow());
        // Another failure ends the run: the next one starts afresh.
        let mut attempts = Attempts::new(2 * S);
        assert_eq!(attempts.failed(&Failed::SnapshotDue, 0, S), Retry::Saved);
        assert_eq!(attempts.failed(&Failed::NoCore, S, 2 * S), wait(1));
        assert_eq!(
            attempts.failed(&Failed::SnapshotDue, 3 * S, 4 * S + S / 2),
            Retry::Saved
        );
        assert!(!attempts.too_slow(), "1.5 s, the run from 3 s");
        assert_eq!(attempts.failed(&Failed::TooSlow, 5 * S, 6 * S), wait(2));
        assert!(attempts.too_slow());
        // A join whose inputs opened only after it began is bounded once
        // they did.
        let mut attempts = Attempts::new(u64::MAX);
        attempts.set_history(2 * S);
        for k in 0..2 {
            attempts.failed(&Failed::SnapshotDue, k * S, (k + 1) * S);
        }
        attempts.failed(&Failed::SnapshotDue, 2 * S, 3 * S);
        assert!(attempts.too_slow());
    }

    // A joiner that reports replay_too_slow backs off before every
    // attempt, whatever ended the last one, so its donor copies at most
    // one core a wait. It reports it until a replay keeps its budget,
    // which no failure that ran no measurement shows; a snapshot end then
    // seeds again at once. A run of snapshot ends counts the time its
    // attempts ran, not the waits between them.
    #[test]
    fn a_joiner_backs_off_before_every_attempt_while_it_reports_too_slow() {
        let mut attempts = Attempts::new(2 * S);
        let mut at = 0;
        // Each attempt runs 200 ms, far within the history, and the next
        // one asks a minute later.
        let mut fail = |attempts: &mut Attempts, failed: Failed| {
            let retry = attempts.failed(&failed, at, at + S / 5);
            at += 60 * S;
            retry
        };
        let waits = |backoffs| Retry::After(retry_after(backoffs));
        assert_eq!(fail(&mut attempts, Failed::TooSlow), waits(1));
        let dropped = io::Error::from(io::ErrorKind::ConnectionAborted);
        let others = [
            Failed::NoCore,
            Failed::Transfer(dropped),
            Failed::Installed,
            Failed::MissingEntry(7),
            Failed::Diverged,
            Failed::Fpenv { tick: 3 },
            Failed::Fault {
                stage: Stage::Process,
                at: 3,
            },
            Failed::Apart { tick: 3, input: 0 },
        ];
        for (n, failed) in others.into_iter().enumerate() {
            let name = format!("{failed:?}");
            let backoffs = 2 * n as u32 + 2;
            assert_eq!(fail(&mut attempts, failed), waits(backoffs), "{name}");
            assert!(attempts.too_slow(), "{name} ran no measurement");
            assert_eq!(
                fail(&mut attempts, Failed::SnapshotDue),
                waits(backoffs + 1),
                "a snapshot after {name}"
            );
            assert!(attempts.too_slow(), "a snapshot after {name}");
        }
        // A replay that keeps its budget ends the report and the backoff
        // on a snapshot end.
        attempts.kept();
        assert!(!attempts.too_slow());
        assert_eq!(fail(&mut attempts, Failed::SnapshotDue), Retry::Saved);
        assert!(!attempts.too_slow(), "two cuts of 200 ms, minutes apart");
        assert_eq!(fail(&mut attempts, Failed::NoCore), waits(18));
        assert!(!attempts.too_slow());
    }

    // A joiner at the backoff's cap that speeds up hands off: snapshots
    // come due every 8 s and an attempt needs 4 s, so a seed 30 s after
    // each cut would land 2 s before the next snapshot, every time. Once
    // a replay keeps its budget, a snapshot end seeds at once, and the
    // next attempt has the whole period.
    #[test]
    fn a_joiner_that_speeds_up_is_not_held_out_of_phase_with_the_snapshots() {
        const PERIOD: u64 = 8 * S;
        const NEEDS: u64 = 4 * S;
        let mut attempts = Attempts::new(5 * S);
        let mut at = 0;
        while retry_after(attempts.backoffs + 1) < retry_after(u32::MAX) {
            let Retry::After(wait) = attempts.failed(&Failed::TooSlow, at, at + S) else {
                panic!("a replay too slow retries");
            };
            at += S + wait.as_nanos() as u64;
        }
        // The first fast attempt seeds 2 s before a snapshot comes due.
        at = (at / PERIOD + 1) * PERIOD - 2 * S;
        for _ in 0..10 {
            let due = (at / PERIOD + 1) * PERIOD;
            if at + NEEDS <= due {
                return;
            }
            attempts.kept();
            at = match attempts.failed(&Failed::SnapshotDue, at, due) {
                Retry::Saved => due,
                Retry::After(wait) => due + wait.as_nanos() as u64,
                Retry::Never => panic!("a snapshot end retries"),
            };
        }
        panic!("cut by every snapshot, at {at}");
    }

    #[test]
    fn a_core_of_another_compute_version_is_refused_for_good() {
        let core = Core {
            k0: 9,
            next: 10 * S,
            compute_version: 2,
            bytes: vec![1],
        };
        assert!(core.check(2).is_ok());
        let refused = core.check(3).unwrap_err();
        assert!(matches!(refused, Failed::Refused));
        assert!(!refused.retries());
    }

    #[test]
    fn a_replay_at_or_below_real_time_is_too_slow_once_judged() {
        let budget = Budget {
            prepared: 0,
            lag: 0,
            history: u64::MAX,
        };
        let ms = 1_000_000;
        assert_eq!(budget.judge(7, 900 * ms, 1), Pace::Judging);
        assert_eq!(budget.judge(100, 49 * ms, 1), Pace::Judging);
        assert_eq!(budget.judge(8, 50 * ms, 50 * ms), Pace::TooSlow);
        assert_eq!(budget.judge(8, 50 * ms, 50 * ms - 1), Pace::Keeping);
        let wide = Budget {
            prepared: u64::MAX,
            lag: u64::MAX,
            history: u64::MAX,
        };
        assert_eq!(wide.judge(8, u64::MAX, 1), Pace::TooSlow);
    }

    #[test]
    fn retries_back_off_from_one_second_to_thirty() {
        let waits: Vec<u64> = (0..8).map(|n| retry_after(n).as_secs()).collect();
        assert_eq!(waits, [1, 1, 2, 4, 8, 16, 30, 30]);
        assert_eq!(retry_after(u32::MAX).as_secs(), 30);
    }
}
