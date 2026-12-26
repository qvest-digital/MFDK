//! The voter's store: its log, vote and snapshot in one directory.
//!
//! The directory is the pod's `emptyDir` with `medium: Memory`. The store
//! therefore survives a container restart and is gone with the pod. A write
//! reaches the files before openraft learns it is done. Nothing is fsynced:
//! the files are memory already. The store does not check that they are;
//! on a disk-backed directory a node reboot can keep a store that lost
//! acknowledged writes.
//!
//! ```text
//! <dir>/format      the storage format, written once
//! <dir>/config      the config hash the store is bound to, written once
//! <dir>/log         frames: votes, entries, truncations, the purge point
//! <dir>/snapshot    one frame of snapshot metadata, then the state bytes
//! <dir>/restart     the restart record, which survives emptying
//! <dir>/epoch       the group epoch the log's records belong to
//! ```
//!
//! The log, vote, snapshot and group epoch are the store's Raft records;
//! a store without them is fresh. The restart record holds the voter's
//! incarnation, the highest epochs it heard, its vote and floor, and
//! whether the pod ever held a group epoch. Each is written before the
//! voter reports it, so a container restart neither lowers a vote nor
//! forgets an epoch.
//!
//! One process at a time runs on a store: it holds an exclusive `flock` on
//! the directory for as long as a clone of its [`Store`] lives, and the
//! kernel releases the lock of a process that dies.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::ops::RangeBounds;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::Notify;

use openraft::storage::{LogFlushed, LogState, RaftLogStorage};
use openraft::{
    AnyError, Entry, EntryPayload, ErrorSubject, ErrorVerb, LogId, OptionalSend, RaftLogReader,
    SnapshotMeta, StorageError, StorageIOError, StoredMembership, Vote,
};
use serde::{Deserialize, Serialize};

use crate::report::Ballot;
use crate::wire::{frame, unframe};
use crate::{Error, Member, NodeId, TypeConfig};

/// The one storage format of this build.
const FORMAT: &str = "mfdk-replica-store 4\n";

const FORMAT_FILE: &str = "format";
const CONFIG_FILE: &str = "config";
const LOG_FILE: &str = "log";
const SNAPSHOT_FILE: &str = "snapshot";
const RESTART_FILE: &str = "restart";
const EPOCH_FILE: &str = "epoch";

/// A function's maximum state size when it declares none: the product
/// state as the state codec encodes it.
pub const DEFAULT_MAX_STATE: u64 = 1 << 20;

/// The bound on the MFDK's own part of a snapshot. The admission caps
/// hold it ([`crate::admission`]), but for the timeline's `connections`,
/// which they do not count: they grow with the ports, not the writes.
pub const MFDK_STATE_MAX: u64 = 1 << 20;

/// The log's share of the store bound: the retained entries, the log
/// above the last snapshot up to [`SNAPSHOT_BYTES`], and 1 MiB that
/// arrives while the next snapshot is built. That 1 MiB also covers the
/// framing of the records, which [`MAX_ENTRY`](crate::entry::MAX_ENTRY)
/// does not count.
pub const COMPACTION_BYTES: u64 = 8 << 20;

/// Log bytes above the last snapshot's last entry past which the next
/// snapshot is due.
pub const SNAPSHOT_BYTES: u64 = 6 << 20;

/// Entries above the last snapshot's last entry past which the next
/// snapshot is due.
pub const SNAPSHOT_ENTRIES: u64 = 4096;

/// Entries the log keeps below a snapshot: at most 1 MiB of entry bodies
/// at [`MAX_ENTRY`](crate::entry::MAX_ENTRY).
pub const RETAINED: u64 = 8;

/// The store bound for a function's maximum state size: two snapshots, one
/// built or received beside the current one, plus the log up to its
/// compaction threshold. The bound counts bytes, and tmpfs charges whole
/// pages for each file. The `emptyDir`'s `sizeLimit` is twice the bound, so
/// kubelet eviction never comes before `store_full`; a write past the bound
/// is refused as `store_full`.
///
/// ```
/// use mfdk_replica::store::{DEFAULT_MAX_STATE, store_bound};
/// assert_eq!(store_bound(DEFAULT_MAX_STATE), 12 << 20);
/// ```
pub const fn store_bound(max_state: u64) -> u64 {
    2 * (max_state + MFDK_STATE_MAX) + COMPACTION_BYTES
}

type Snapshot = (SnapshotMeta<NodeId, Member>, Vec<u8>);

/// A check of an entry's body before the store keeps it.
type Guard = Box<dyn Fn(&[u8]) -> Result<(), Error> + Send>;

/// A change to the stored log, in the order the store makes them.
#[derive(Debug)]
pub enum Change<'a> {
    /// An entry the store held when observing began at or below its
    /// snapshot's last entry: committed and applied already.
    Held(&'a Entry<TypeConfig>),
    /// The log dropped every entry from this index on.
    Truncated(u64),
    /// The store wrote this entry and holds it.
    Stored(&'a Entry<TypeConfig>),
    /// An entry the store held when observing began above its snapshot's
    /// last entry: it may still be uncommitted. One the state machine
    /// applied before follows as [`Change::Committed`].
    Restored(&'a Entry<TypeConfig>),
    /// The log committed this entry, and the state machine applies it now.
    Committed(&'a Entry<TypeConfig>),
    /// The state machine installed a leader's snapshot through this entry.
    /// Every entry at or below it is applied in the snapshot's state or
    /// was overwritten, and the store no longer needs it.
    Installed(LogId<NodeId>),
    /// The newest configuration in the snapshot the store held when
    /// observing began, or the state machine installed: the entries that
    /// brought it are not told.
    Configured(&'a StoredMembership<NodeId, Member>),
    /// The store holds a snapshot through this entry now, built or
    /// installed.
    Saved(LogId<NodeId>),
}

type Observer = Box<dyn Fn(Change<'_>) + Send>;

#[derive(Serialize, Deserialize, Clone)]
enum Record {
    Vote(Vote<NodeId>),
    Entry(Entry<TypeConfig>),
    /// Drops every entry from this index on.
    Truncate(u64),
    /// Drops every entry up to and including this one.
    Purged(LogId<NodeId>),
}

/// A voter's incarnation: the random value its node id hashes, and its
/// start on its own TAI clock, in ns, which orders the incarnations of a
/// slot.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Identity {
    pub incarnation: u64,
    pub seq: u64,
}

/// A vote for another replica's proposal, which bars the voter from
/// every group below its epoch: the ballot and the proposer's slot.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Floor {
    pub ballot: Ballot,
    pub slot: String,
}

/// What survives emptying the store.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct RestartRecord {
    /// `None` once the store was emptied in place: the next start draws a
    /// fresh incarnation.
    pub identity: Option<Identity>,
    /// The highest epoch heard, a vote's included; 0 for none.
    pub heard: u64,
    /// The highest group epoch heard, in a message or a refusal; 0 for
    /// none.
    pub heard_group: u64,
    /// This voter's vote for a new group's epoch.
    pub vote: Option<Ballot>,
    /// The vote for another replica's proposal that bars this voter from
    /// every group of a lower epoch.
    pub floor: Option<Floor>,
    /// The pod has held a group epoch.
    pub held: bool,
    /// The rejoins by exit 75 this store's voters made, by cause.
    pub rejoins: BTreeMap<String, u64>,
    /// The number of the newest process on this store, from 1: raised at
    /// each open, under the store's lock and before the first report.
    pub process: u64,
}

/// A voter's store. Clones share it.
#[derive(Clone)]
pub struct Store {
    inner: Arc<Mutex<Inner>>,
    due: Arc<Notify>,
}

struct Inner {
    dir: PathBuf,
    /// The directory, locked until this is closed.
    _lock: File,
    bound: u64,
    /// The restart record, `None` before the first incarnation is drawn.
    record: Option<RestartRecord>,
    /// The group epoch of the Raft records.
    epoch: Option<u64>,
    log: File,
    log_bytes: u64,
    snapshot_bytes: u64,
    vote: Option<Vote<NodeId>>,
    purged: Option<LogId<NodeId>>,
    /// The held entries by index, each with its framed length in the log.
    entries: BTreeMap<u64, (Entry<TypeConfig>, u64)>,
    snapshot: Option<Snapshot>,
    full: bool,
    /// The exit code and the cause of what this store or its state machine
    /// refused, at which openraft stops.
    stopped: Option<(u8, String)>,
    guard: Option<Guard>,
    observer: Option<Observer>,
    /// The last entry the state machine applied, and that of the last
    /// snapshot it installed, since the store was opened.
    applied: Option<LogId<NodeId>>,
    installed: Option<LogId<NodeId>>,
    /// Log bytes and entries above the last snapshot's last entry.
    since: (u64, u64),
    /// The log bytes past which the next snapshot is due.
    every: u64,
    /// The [`PurgeHold`]s alive, and whether a snapshot came due while
    /// one was.
    holds: u32,
    deferred: bool,
}

impl Store {
    /// Opens the store in `dir`, creating an empty one if `dir` is empty or
    /// absent. A store of another format, or one whose records do not
    /// decode, is refused and left untouched. A record cut short at the end
    /// of the log was never acknowledged and is dropped. A store another
    /// [`Store`] holds open, in this process or another, is refused with
    /// exit 78 and left untouched.
    ///
    /// ```
    /// use mfdk_replica::store::{DEFAULT_MAX_STATE, Store, store_bound};
    /// let dir = tempfile::tempdir().unwrap();
    /// let store = Store::open(dir.path(), store_bound(DEFAULT_MAX_STATE)).unwrap();
    /// assert!(store.is_empty());
    ///
    /// // A directory holding files but no store format is not a store.
    /// let other = tempfile::tempdir().unwrap();
    /// std::fs::write(other.path().join("log"), b"anything").unwrap();
    /// let err = Store::open(other.path(), 1 << 20).err().unwrap();
    /// assert_eq!(err.exit_code(), 78);
    /// ```
    pub fn open(dir: &Path, bound: u64) -> Result<Store, Error> {
        fs::create_dir_all(dir)?;
        let lock = File::open(dir)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(Error::StoreInUse),
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        match fs::read(dir.join(FORMAT_FILE)) {
            Ok(found) if found == FORMAT.as_bytes() => {}
            Ok(found) => {
                let found = String::from_utf8_lossy(&found).trim_end().to_string();
                return Err(Error::StoreFormat { found });
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                for e in fs::read_dir(dir)? {
                    if !e?.file_name().to_string_lossy().ends_with(".tmp") {
                        return Err(Error::StoreFormat {
                            found: String::new(),
                        });
                    }
                }
                write_by_rename(dir, FORMAT_FILE, FORMAT.as_bytes())?;
            }
            Err(e) => return Err(e.into()),
        }

        let record = match fs::read(dir.join(RESTART_FILE)) {
            Ok(bytes) => {
                Some(
                    postcard::from_bytes(&bytes).map_err(|_| Error::StoreUnreadable {
                        file: RESTART_FILE,
                        offset: 0,
                    })?,
                )
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let epoch = match fs::read(dir.join(EPOCH_FILE)) {
            Ok(bytes) => Some(u64::from_le_bytes(bytes.try_into().map_err(|_| {
                Error::StoreUnreadable {
                    file: EPOCH_FILE,
                    offset: 0,
                }
            })?)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let mut inner = Inner {
            dir: dir.to_path_buf(),
            _lock: lock,
            bound,
            record,
            epoch,
            log: OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join(LOG_FILE))?,
            log_bytes: 0,
            snapshot_bytes: 0,
            vote: None,
            purged: None,
            entries: BTreeMap::new(),
            snapshot: None,
            full: false,
            stopped: None,
            guard: None,
            observer: None,
            applied: None,
            installed: None,
            since: (0, 0),
            every: SNAPSHOT_BYTES,
            holds: 0,
            deferred: false,
        };
        let mut whole = inner.load_log()?;
        inner.load_snapshot()?;
        // No state for what the log lacks: the process ended while it emptied
        // the store, or between a snapshot install's purge and its file. The
        // voter may still be in its group, so it comes back as another one.
        if inner.purged > inner.snapshot.as_ref().and_then(|(m, _)| m.last_log_id) {
            inner.empty()?;
            whole = 0;
        }
        // The log since the last snapshot counts towards the next one
        // across a restart; its whole length stands in for its bytes.
        let last = inner.snapshot.as_ref().and_then(|(m, _)| m.last_log_id);
        let above = inner
            .entries
            .range(last.map_or(0, |l| l.index + 1)..)
            .count();
        inner.since = (inner.log_bytes, above as u64);

        // Only a store that reads whole loses its unacknowledged writes: a
        // record cut short at the end of the log, and `.tmp` files cut short
        // before their rename.
        if whole < fs::metadata(dir.join(LOG_FILE))?.len() {
            OpenOptions::new()
                .write(true)
                .open(dir.join(LOG_FILE))?
                .set_len(whole)?;
        }
        // A group epoch without records is one taken or left part way:
        // the store is fresh.
        if inner.is_empty() && inner.epoch.take().is_some() {
            remove(dir, EPOCH_FILE)?;
        }
        for name in [
            LOG_FILE,
            SNAPSHOT_FILE,
            CONFIG_FILE,
            RESTART_FILE,
            EPOCH_FILE,
        ] {
            match fs::remove_file(dir.join(format!("{name}.tmp"))) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        if inner.record.is_some() {
            inner.update(|r| r.process += 1)?;
        }
        Ok(Store {
            inner: Arc::new(Mutex::new(inner)),
            due: Arc::new(Notify::new()),
        })
    }

    /// Binds the store to the instance's config hash `hash`. A store bound
    /// to another is refused, exit 78, and left as it is; an unbound one
    /// is bound now. An in-place edit of a `breaking` value or a family
    /// member therefore stops at the first pod restarted under it, its
    /// store kept.
    ///
    /// ```
    /// use mfdk_replica::store::Store;
    /// let dir = tempfile::tempdir().unwrap();
    /// let store = Store::open(dir.path(), 1 << 20).unwrap();
    /// store.bind_config(&[1; 32]).unwrap();
    /// store.bind_config(&[1; 32]).unwrap();
    /// let edited = store.bind_config(&[2; 32]).unwrap_err();
    /// assert_eq!(edited.exit_code(), 78);
    /// ```
    pub fn bind_config(&self, hash: &[u8; 32]) -> Result<(), Error> {
        let g = self.lock();
        match fs::read(g.dir.join(CONFIG_FILE)) {
            Ok(found) if found == hash => Ok(()),
            Ok(_) => Err(Error::ConfigHash { of: "store" }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Ok(write_by_rename(&g.dir, CONFIG_FILE, hash)?)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Whether the store holds nothing: no vote, no entry, no snapshot.
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// The restart record, `None` before an incarnation was drawn.
    pub fn record(&self) -> Option<RestartRecord> {
        self.lock().record.clone()
    }

    /// The number of the process that opened the store: above that of every
    /// process before it on the store, and 0 before the first incarnation
    /// was drawn.
    pub fn process(&self) -> u64 {
        self.lock().record.as_ref().map_or(0, |r| r.process)
    }

    /// The group epoch the store's Raft records belong to; `None` on a
    /// fresh store.
    pub fn group_epoch(&self) -> Option<u64> {
        self.lock().epoch
    }

    /// Takes `epoch` as the group epoch of the records to come, and
    /// records that the pod held one. A store that holds records of
    /// another epoch is not fresh and takes none: it leaves its group
    /// first ([`Store::leave`]).
    ///
    /// ```
    /// use mfdk_replica::store::{Identity, Store};
    /// let dir = tempfile::tempdir().unwrap();
    /// let store = Store::open(dir.path(), 1 << 20).unwrap();
    /// store.identity(|| Identity { incarnation: 7, seq: 1 }).unwrap();
    /// store.take_epoch(9).unwrap();
    /// assert_eq!(store.group_epoch(), Some(9));
    /// assert!(store.record().unwrap().held);
    /// ```
    pub fn take_epoch(&self, epoch: u64) -> Result<(), Error> {
        let mut g = self.lock();
        match g.epoch {
            Some(e) if e == epoch => return Ok(()),
            Some(e) => {
                let e = format!("the store holds group epoch {e}, not {epoch}");
                return Err(io::Error::other(e).into());
            }
            None => {}
        }
        g.update(|r| {
            r.held = true;
            r.heard = r.heard.max(epoch);
            r.heard_group = r.heard_group.max(epoch);
        })?;
        write_by_rename(&g.dir, EPOCH_FILE, &epoch.to_le_bytes())?;
        g.epoch = Some(epoch);
        Ok(())
    }

    /// Changes the restart record by `f`, written before it returns. The
    /// store must hold a record ([`Store::identity`]).
    pub fn update(&self, f: impl FnOnce(&mut RestartRecord)) -> Result<(), Error> {
        self.lock().update(f)
    }

    /// Whether a write was refused for the bound. openraft stops at the
    /// refused write; the replica then exits with `store_full`.
    pub fn is_full(&self) -> bool {
        self.lock().full
    }

    /// Records that the state machine refused an entry or a snapshot for
    /// `why`, and the code the replica exits with.
    pub(crate) fn stop(&self, code: u8, why: &Error) {
        self.lock().stop(code, why);
    }

    /// The code the replica exits with once openraft stopped: 70 for a
    /// full store, 78 for a refused snapshot or entry, or the code of the
    /// error that stopped the log at apply.
    pub fn exit_code(&self) -> Option<u8> {
        self.lock().stopped.as_ref().map(|(code, _)| *code)
    }

    /// The error the replica exits with once openraft stopped on a write or
    /// apply this store refused. A full store is emptied first, as a
    /// stranded one is: started again on it, the replica would have its
    /// first append refused before any purge could run, so it comes back
    /// as a fresh incarnation with room to append.
    pub fn take_stopped(&self) -> Result<(), Error> {
        let Some((code, why)) = self.lock().stopped.clone() else {
            return Ok(());
        };
        if self.is_full() {
            self.empty()?;
        }
        Err(Error::Stopped { code, why })
    }

    /// The bytes the store's files hold.
    pub fn bytes(&self) -> u64 {
        let g = self.lock();
        g.log_bytes + g.snapshot_bytes
    }

    /// The bytes past which a write is refused.
    pub fn bound(&self) -> u64 {
        self.lock().bound
    }

    pub(crate) fn snapshot(&self) -> Option<Snapshot> {
        self.lock().snapshot.clone()
    }

    /// Writes `meta` and `data` as the snapshot, beside the current one
    /// until it replaces it. A snapshot older than the current one, by its
    /// last log id, is not written: openraft builds a snapshot off the state
    /// machine's task, and a build that ends after a newer install must not
    /// replace it.
    pub(crate) fn save_snapshot(
        &self,
        meta: &SnapshotMeta<NodeId, Member>,
        data: &[u8],
    ) -> Result<(), Error> {
        let mut g = self.lock();
        if g.snapshot
            .as_ref()
            .is_some_and(|(current, _)| meta.last_log_id < current.last_log_id)
        {
            return Ok(());
        }
        let mut bytes = frame(meta)?;
        bytes.extend_from_slice(data);
        let needed = g.log_bytes + g.snapshot_bytes + bytes.len() as u64;
        g.check(needed)?;
        // The log since the snapshot is every entry above its last one:
        // those stored but not applied when the build began, and those
        // stored while it ran.
        let mut since = (0, 0);
        let above = meta.last_log_id.map_or(0, |l| l.index + 1);
        for (_, (_, framed)) in g.entries.range(above..) {
            since.0 += framed;
            since.1 += 1;
        }
        write_by_rename(&g.dir, SNAPSHOT_FILE, &bytes)?;
        g.snapshot_bytes = bytes.len() as u64;
        g.snapshot = Some((meta.clone(), data.to_vec()));
        g.since = since;
        if let (Some(last), Some(f)) = (meta.last_log_id, &g.observer) {
            f(Change::Saved(last));
        }
        Ok(())
    }

    /// Makes the next snapshot due every `bytes` of log instead of
    /// [`SNAPSHOT_BYTES`].
    pub fn snapshot_every(&self, bytes: u64) {
        self.lock().every = bytes;
    }

    /// This voter's incarnation: the one the restart record holds, or
    /// else `draw()`, recorded before it is returned. A store whose record
    /// holds none is emptied first ([`Store::empty`]): nothing tells which
    /// voter acked what it holds. A fresh incarnation keeps the highest
    /// epochs heard and `held`, and starts with no vote and no floor.
    ///
    /// ```
    /// use mfdk_replica::store::{Identity, Store};
    /// let dir = tempfile::tempdir().unwrap();
    /// let store = Store::open(dir.path(), 1 << 20).unwrap();
    /// let first = Identity { incarnation: 7, seq: 1 };
    /// assert_eq!(store.identity(|| first).unwrap(), first);
    /// assert_eq!(store.identity(|| unreachable!()).unwrap(), first);
    /// store.empty().unwrap();
    /// let second = Identity { incarnation: 8, seq: 2 };
    /// assert_eq!(store.identity(|| second).unwrap(), second);
    /// ```
    pub fn identity(&self, draw: impl FnOnce() -> Identity) -> Result<Identity, Error> {
        if let Some(identity) = self.lock().record.as_ref().and_then(|r| r.identity) {
            return Ok(identity);
        }
        self.empty()?;
        let drawn = draw();
        let mut g = self.lock();
        let record = g.record.clone().unwrap_or_default();
        g.write_record(RestartRecord {
            identity: Some(drawn),
            process: record.process.max(1),
            ..record
        })?;
        Ok(drawn)
    }

    /// Empties the store in place, as `store_full` and `log_stranded` do:
    /// its incarnation, vote and floor go from the restart record, then
    /// its group epoch, snapshot, log and Raft vote; the highest epochs
    /// heard and `held` stay, and so do its format and config hash. The
    /// voter exits next, and its next start draws a fresh incarnation, so
    /// it never answers as the voter that acked what the store held.
    pub fn empty(&self) -> Result<(), Error> {
        self.lock().empty()
    }

    /// Empties the store's Raft records for a restart empty: its group
    /// epoch, snapshot, log and Raft vote. The restart record stays whole,
    /// the incarnation included: every message carries the epoch, so the
    /// epoch, not the id, separates the voter from the group it leaves.
    ///
    /// ```
    /// use mfdk_replica::store::{Identity, Store};
    /// let dir = tempfile::tempdir().unwrap();
    /// let store = Store::open(dir.path(), 1 << 20).unwrap();
    /// let id = Identity { incarnation: 7, seq: 1 };
    /// store.identity(|| id).unwrap();
    /// store.take_epoch(9).unwrap();
    /// store.leave().unwrap();
    /// assert_eq!(store.group_epoch(), None);
    /// assert_eq!(store.identity(|| unreachable!()).unwrap(), id);
    /// assert_eq!(store.record().unwrap().heard_group, 9);
    /// ```
    pub fn leave(&self) -> Result<(), Error> {
        self.lock().clear()
    }

    /// Whether the next snapshot is due: [`SNAPSHOT_BYTES`] of log, or
    /// what [`Store::snapshot_every`] set, or [`SNAPSHOT_ENTRIES`] entries
    /// above the last one's last entry.
    pub fn snapshot_due(&self) -> bool {
        self.lock().due()
    }

    /// Whether the log above the last snapshot reached its share of the
    /// store bound: past it no snapshot can be put off.
    pub(crate) fn log_share_used(&self) -> bool {
        let g = self.lock();
        g.since.0 >= g.every
    }

    /// Asks `raft` for a snapshot each time one comes due, until `raft`
    /// shuts down. openraft then purges the log below it, keeping
    /// [`RETAINED`] entries.
    pub async fn snapshot_when_due(&self, raft: crate::Raft) {
        loop {
            self.due.notified().await;
            if raft.trigger().snapshot().await.is_err() {
                return;
            }
        }
    }

    /// Holds this voter's own purges until the hold is dropped: a snapshot
    /// that comes due meanwhile is not asked for, so the log keeps every
    /// entry above the snapshot the store holds. The hold is bounded by
    /// that snapshot: the log share of the store bound has room for the
    /// log up to [`SNAPSHOT_BYTES`] and the entries that arrive while the
    /// snapshot is built, and no more, so its holder ends the hold once
    /// [`PurgeHold::deferred`] says one came due. A snapshot asked for
    /// before the hold still purges, and a leader's snapshot install
    /// replaces the log whatever the hold.
    pub fn hold_purges(&self) -> PurgeHold {
        self.lock().holds += 1;
        PurgeHold(self.clone())
    }

    /// The entry at `index`, if the store holds it.
    pub(crate) fn entry(&self, index: u64) -> Option<Entry<TypeConfig>> {
        self.lock().entries.get(&index).map(|(e, _)| e.clone())
    }

    /// The last entry of the snapshot the store holds.
    pub fn snapshot_index(&self) -> Option<u64> {
        let g = self.lock();
        g.snapshot.as_ref()?.0.last_log_id.map(|l| l.index)
    }

    /// The last entry purged from the log; `None` while the log still
    /// starts at index 1.
    pub fn purged(&self) -> Option<LogId<NodeId>> {
        self.lock().purged
    }

    /// Checks the body of every entry the store holds with `check`, and
    /// from then on the body of every entry before the store keeps it. An
    /// entry that fails is refused, and the replica exits 78 with the
    /// store left as it was.
    pub fn guard(
        &self,
        check: impl Fn(&[u8]) -> Result<(), Error> + Send + 'static,
    ) -> Result<(), Error> {
        let mut g = self.lock();
        for (entry, _) in g.entries.values() {
            if let EntryPayload::Normal(body) = &entry.payload {
                check(body)?;
            }
        }
        g.guard = Some(Box::new(check));
        Ok(())
    }

    /// Calls `f` with the snapshot the store holds, as [`Change::Saved`],
    /// and every entry it holds, as [`Change::Held`] up to the snapshot's
    /// last entry and as [`Change::Restored`] above it, then with every
    /// later change to the log once it is written: a truncation before any
    /// entry that replaces what it dropped, each commit as the state
    /// machine applies it, and each snapshot it saves or installs. A voter
    /// restarted on its store so reports its newest snapshot from the
    /// start, not only after its next one.
    ///
    /// The log runs before anything observes it, so the state machine can
    /// have installed a snapshot or applied entries by then. `f` gets those
    /// too, the last install as [`Change::Installed`] and each held entry
    /// applied above the snapshot as [`Change::Committed`] after its
    /// [`Change::Restored`], under the lock that every commit takes: it
    /// misses none and gets none twice.
    pub fn observe(&self, f: impl Fn(Change<'_>) + Send + 'static) {
        let mut g = self.lock();
        let applied = g.snapshot.as_ref().and_then(|(m, _)| m.last_log_id);
        if let Some(last) = applied {
            f(Change::Saved(last));
        }
        if let Some(last) = g.installed {
            f(Change::Installed(last));
        }
        if let Some((meta, _)) = &g.snapshot {
            f(Change::Configured(&meta.last_membership));
        }
        for (entry, _) in g.entries.values() {
            if applied.is_some_and(|a| entry.log_id.index <= a.index) {
                f(Change::Held(entry));
                continue;
            }
            f(Change::Restored(entry));
            if g.applied.is_some_and(|a| entry.log_id.index <= a.index) {
                f(Change::Committed(entry));
            }
        }
        g.observer = Some(Box::new(f));
    }

    /// Hands the observer an entry the state machine applies.
    pub(crate) fn committed(&self, entry: &Entry<TypeConfig>) {
        let mut g = self.lock();
        g.applied = Some(entry.log_id);
        if let Some(f) = &g.observer {
            f(Change::Committed(entry));
        }
    }

    /// Hands the observer the last entry of a snapshot the state machine
    /// installed.
    pub(crate) fn installed(&self, last: LogId<NodeId>) {
        let mut g = self.lock();
        g.installed = Some(last);
        if let Some(f) = &g.observer {
            f(Change::Installed(last));
            if let Some((meta, _)) = &g.snapshot {
                f(Change::Configured(&meta.last_membership));
            }
        }
    }

    /// Writes `entries` and holds them, and signals a snapshot once due.
    pub(crate) fn keep(&self, entries: Vec<Entry<TypeConfig>>) -> Result<(), Error> {
        let records: Vec<_> = entries.iter().cloned().map(Record::Entry).collect();
        let mut g = self.lock();
        if let Some(check) = &g.guard {
            let refused = entries.iter().find_map(|e| match &e.payload {
                EntryPayload::Normal(body) => check(body).err(),
                _ => None,
            });
            if let Some(e) = refused {
                g.stop(78, &e);
                return Err(e);
            }
        }
        let framed = g.append(&records)?;
        g.since.0 += framed.iter().sum::<u64>();
        g.since.1 += entries.len() as u64;
        for (entry, framed) in entries.into_iter().zip(framed) {
            if let Some(f) = &g.observer {
                f(Change::Stored(&entry));
            }
            g.entries.insert(entry.log_id.index, (entry, framed));
        }
        let due = g.due();
        if due && g.holds > 0 {
            g.deferred = true;
        }
        let ask = due && g.holds == 0;
        drop(g);
        if ask {
            self.due.notify_one();
        }
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A hold on the voter's own purges ([`Store::hold_purges`]), released
/// when dropped, on whatever path its holder ends. The release asks for
/// the snapshot that came due meanwhile.
pub struct PurgeHold(Store);

impl PurgeHold {
    /// Whether a snapshot came due while the hold deferred it, and is due
    /// still: the log has reached the bound the store was sized for, and
    /// the holder ends the hold. A snapshot saved meanwhile, one asked for
    /// before the hold, leaves nothing deferred.
    pub fn deferred(&self) -> bool {
        let g = self.0.lock();
        g.deferred && g.due()
    }
}

impl Drop for PurgeHold {
    fn drop(&mut self) {
        let mut g = self.0.lock();
        g.holds -= 1;
        let ask = g.holds == 0 && g.due();
        if g.holds == 0 {
            g.deferred = false;
        }
        drop(g);
        if ask {
            self.0.due.notify_one();
        }
    }
}

impl Inner {
    /// [`Store::empty`].
    fn empty(&mut self) -> Result<(), Error> {
        if self.record.is_some() {
            self.update(|r| {
                r.identity = None;
                r.vote = None;
                r.floor = None;
            })?;
        }
        self.clear()
    }

    /// Removes the Raft records, the group epoch last: an epoch found
    /// without records at the next open is dropped there. The snapshot goes
    /// first: a purged log without one is emptied at the next open too, while
    /// a snapshot without the log would run on in its group with the vote and
    /// the entries above it forgotten.
    fn clear(&mut self) -> Result<(), Error> {
        remove(&self.dir, SNAPSHOT_FILE)?;
        self.log.set_len(0)?;
        self.log_bytes = 0;
        self.snapshot_bytes = 0;
        self.vote = None;
        self.purged = None;
        self.entries.clear();
        self.snapshot = None;
        self.since = (0, 0);
        (self.applied, self.installed) = (None, None);
        remove(&self.dir, EPOCH_FILE)?;
        self.epoch = None;
        Ok(())
    }

    fn write_record(&mut self, record: RestartRecord) -> Result<(), Error> {
        if self.record.as_ref() != Some(&record) {
            let bytes = postcard::to_stdvec(&record).map_err(io::Error::other)?;
            write_by_rename(&self.dir, RESTART_FILE, &bytes)?;
            self.record = Some(record);
        }
        Ok(())
    }

    fn update(&mut self, f: impl FnOnce(&mut RestartRecord)) -> Result<(), Error> {
        let mut record = self
            .record
            .clone()
            .ok_or_else(|| io::Error::other("the store holds no restart record"))?;
        f(&mut record);
        self.write_record(record)
    }

    fn is_empty(&self) -> bool {
        self.vote.is_none()
            && self.purged.is_none()
            && self.entries.is_empty()
            && self.snapshot.is_none()
    }

    fn due(&self) -> bool {
        let (bytes, entries) = self.since;
        bytes >= self.every || entries >= SNAPSHOT_ENTRIES
    }

    /// Keeps the first refusal, which stops openraft; a full store
    /// replaces it, as its exit is the one that empties the store.
    fn stop(&mut self, code: u8, why: &Error) {
        self.stopped.get_or_insert_with(|| (code, why.to_string()));
    }

    fn check(&mut self, needed: u64) -> Result<(), Error> {
        if needed > self.bound {
            self.full = true;
            let e = Error::StoreFull {
                bound: self.bound,
                needed,
            };
            self.stopped = Some((e.exit_code(), e.to_string()));
            return Err(e);
        }
        Ok(())
    }

    /// Replays the log and returns the length of its whole records.
    fn load_log(&mut self) -> Result<u64, Error> {
        let buf = fs::read(self.dir.join(LOG_FILE))?;
        let mut at = 0;
        while let Some((record, used)) = unframe::<Record>(&buf[at..]) {
            let record = record.map_err(|_| Error::StoreUnreadable {
                file: LOG_FILE,
                offset: at as u64,
            })?;
            self.replay(record, used as u64);
            at += used;
        }
        self.log_bytes = at as u64;
        Ok(self.log_bytes)
    }

    /// Replays `record`, `framed` bytes long in the log.
    fn replay(&mut self, record: Record, framed: u64) {
        match record {
            Record::Vote(vote) => self.vote = Some(vote),
            Record::Entry(entry) => {
                self.entries.insert(entry.log_id.index, (entry, framed));
            }
            Record::Truncate(index) => {
                self.entries.split_off(&index);
            }
            Record::Purged(id) => {
                self.entries = self.entries.split_off(&(id.index + 1));
                self.purged = Some(id);
            }
        }
    }

    fn load_snapshot(&mut self) -> Result<(), Error> {
        let buf = match fs::read(self.dir.join(SNAPSHOT_FILE)) {
            Ok(buf) => buf,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let unreadable = Error::StoreUnreadable {
            file: SNAPSHOT_FILE,
            offset: 0,
        };
        let Some((Ok(meta), used)) = unframe(&buf) else {
            return Err(unreadable);
        };
        self.snapshot_bytes = buf.len() as u64;
        self.snapshot = Some((meta, buf[used..].to_vec()));
        Ok(())
    }

    /// Writes `records` and returns each one's framed length.
    fn append(&mut self, records: &[Record]) -> Result<Vec<u64>, Error> {
        let mut buf = Vec::new();
        let mut framed = Vec::with_capacity(records.len());
        for record in records {
            let bytes = frame(record)?;
            framed.push(bytes.len() as u64);
            buf.extend(bytes);
        }
        self.check(self.log_bytes + self.snapshot_bytes + buf.len() as u64)?;
        self.log.write_all(&buf)?;
        self.log_bytes += buf.len() as u64;
        Ok(framed)
    }

    /// Writes the log anew with only what it still holds, beside the old
    /// one until it replaces it. Skipped when the copy would not fit in the
    /// bound: the log is then only longer than it needs to be.
    fn compact(&mut self) -> Result<(), Error> {
        let mut buf = Vec::new();
        if let Some(vote) = self.vote {
            buf.extend(frame(&Record::Vote(vote))?);
        }
        if let Some(id) = self.purged {
            buf.extend(frame(&Record::Purged(id))?);
        }
        for (entry, _) in self.entries.values() {
            buf.extend(frame(&Record::Entry(entry.clone()))?);
        }
        if self.log_bytes + self.snapshot_bytes + buf.len() as u64 > self.bound {
            return Ok(());
        }
        write_by_rename(&self.dir, LOG_FILE, &buf)?;
        self.log = OpenOptions::new()
            .append(true)
            .open(self.dir.join(LOG_FILE))?;
        self.log_bytes = buf.len() as u64;
        Ok(())
    }
}

fn remove(dir: &Path, name: &str) -> io::Result<()> {
    match fs::remove_file(dir.join(name)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn write_by_rename(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let tmp = dir.join(format!("{name}.tmp"));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, dir.join(name))
}

fn storage_error(subject: ErrorSubject<NodeId>, verb: ErrorVerb, e: Error) -> StorageError<NodeId> {
    StorageIOError::new(subject, verb, AnyError::new(&e)).into()
}

impl RaftLogReader<TypeConfig> for Store {
    async fn try_get_log_entries<RB: RangeBounds<u64> + Clone + Debug + OptionalSend>(
        &mut self,
        range: RB,
    ) -> Result<Vec<Entry<TypeConfig>>, StorageError<NodeId>> {
        Ok(self
            .lock()
            .entries
            .range(range)
            .map(|(_, (e, _))| e.clone())
            .collect())
    }
}

impl RaftLogStorage<TypeConfig> for Store {
    type LogReader = Store;

    async fn get_log_state(&mut self) -> Result<LogState<TypeConfig>, StorageError<NodeId>> {
        let g = self.lock();
        let last = g
            .entries
            .values()
            .next_back()
            .map(|(e, _)| e.log_id)
            .or(g.purged);
        Ok(LogState {
            last_purged_log_id: g.purged,
            last_log_id: last,
        })
    }

    async fn get_log_reader(&mut self) -> Store {
        self.clone()
    }

    async fn save_vote(&mut self, vote: &Vote<NodeId>) -> Result<(), StorageError<NodeId>> {
        let mut g = self.lock();
        g.append(&[Record::Vote(*vote)])
            .map_err(|e| storage_error(ErrorSubject::Vote, ErrorVerb::Write, e))?;
        g.vote = Some(*vote);
        Ok(())
    }

    async fn read_vote(&mut self) -> Result<Option<Vote<NodeId>>, StorageError<NodeId>> {
        Ok(self.lock().vote)
    }

    async fn append<I>(
        &mut self,
        entries: I,
        callback: LogFlushed<TypeConfig>,
    ) -> Result<(), StorageError<NodeId>>
    where
        I: IntoIterator<Item = Entry<TypeConfig>> + OptionalSend,
        I::IntoIter: OptionalSend,
    {
        self.keep(entries.into_iter().collect())
            .map_err(|e| storage_error(ErrorSubject::Logs, ErrorVerb::Write, e))?;
        callback.log_io_completed(Ok(()));
        Ok(())
    }

    async fn truncate(&mut self, log_id: LogId<NodeId>) -> Result<(), StorageError<NodeId>> {
        let mut g = self.lock();
        g.append(&[Record::Truncate(log_id.index)])
            .map_err(|e| storage_error(ErrorSubject::Logs, ErrorVerb::Delete, e))?;
        g.entries.split_off(&log_id.index);
        if let Some(f) = &g.observer {
            f(Change::Truncated(log_id.index));
        }
        Ok(())
    }

    async fn purge(&mut self, log_id: LogId<NodeId>) -> Result<(), StorageError<NodeId>> {
        let mut g = self.lock();
        g.append(&[Record::Purged(log_id)])
            .map_err(|e| storage_error(ErrorSubject::Logs, ErrorVerb::Delete, e))?;
        g.replay(Record::Purged(log_id), 0);
        g.compact()
            .map_err(|e| storage_error(ErrorSubject::Logs, ErrorVerb::Delete, e))
    }
}

#[cfg(test)]
mod tests {
    use openraft::CommittedLeaderId;

    use super::*;

    fn entry(index: u64, body: &[u8]) -> Entry<TypeConfig> {
        Entry {
            log_id: LogId::new(CommittedLeaderId::new(1, 0), index),
            payload: EntryPayload::Normal(body.to_vec()),
        }
    }

    fn snapshot_meta(index: u64) -> SnapshotMeta<NodeId, Member> {
        SnapshotMeta {
            last_log_id: Some(entry(index, b"").log_id),
            snapshot_id: format!("at-{index}"),
            ..Default::default()
        }
    }

    fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (
                    e.file_name().to_string_lossy().into_owned(),
                    fs::read(e.path()).unwrap(),
                )
            })
            .collect()
    }

    /// Writes `records` and holds them, as the store's trait methods do.
    fn put(store: &Store, records: &[Record]) -> Result<(), Error> {
        let mut g = store.lock();
        let framed = g.append(records)?;
        for (record, framed) in records.iter().zip(framed) {
            g.replay(record.clone(), framed);
        }
        Ok(())
    }

    #[test]
    fn the_default_bound_is_twelve_mib() {
        assert_eq!(store_bound(DEFAULT_MAX_STATE), 12 << 20);
    }

    #[test]
    fn a_new_directory_opens_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("store"), 1 << 20).unwrap();
        assert!(store.is_empty());
        assert_eq!(
            fs::read(dir.path().join("store/format")).unwrap(),
            FORMAT.as_bytes()
        );
    }

    #[test]
    fn reopening_keeps_vote_entries_and_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        let vote = Vote::new(2, 1);
        put(
            &store,
            &[
                Record::Vote(vote),
                Record::Entry(entry(1, b"a")),
                Record::Entry(entry(2, b"b")),
            ],
        )
        .unwrap();
        let meta = SnapshotMeta {
            snapshot_id: "s".into(),
            ..Default::default()
        };
        store.save_snapshot(&meta, b"state").unwrap();
        drop(store);

        let store = Store::open(dir.path(), 1 << 20).unwrap();
        let g = store.lock();
        assert_eq!(g.vote, Some(vote));
        assert_eq!(g.entries.keys().copied().collect::<Vec<_>>(), [1, 2]);
        assert_eq!(g.snapshot, Some((meta, b"state".to_vec())));
    }

    #[test]
    fn a_store_bound_to_another_config_hash_is_refused_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        store.bind_config(&[1; 32]).unwrap();
        put(&store, &[Record::Entry(entry(1, b"a"))]).unwrap();
        drop(store);
        let before = files(dir.path());

        let store = Store::open(dir.path(), 1 << 20).unwrap();
        let err = store.bind_config(&[2; 32]).unwrap_err();
        assert!(matches!(err, Error::ConfigHash { of: "store" }), "{err:?}");
        assert_eq!(err.exit_code(), 78);
        assert_eq!(files(dir.path()), before);
        store.bind_config(&[1; 32]).unwrap();
    }

    // The format before the restart record is another format.
    #[test]
    fn another_format_is_refused_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("format"), "mfdk-replica-store 1\n").unwrap();
        fs::write(dir.path().join("log"), b"anything").unwrap();
        let before = files(dir.path());

        let err = Store::open(dir.path(), 1 << 20).err().unwrap();
        assert!(matches!(&err, Error::StoreFormat { found } if found == "mfdk-replica-store 1"));
        assert_eq!(err.exit_code(), 78);
        assert_eq!(files(dir.path()), before);
    }

    #[test]
    fn files_without_a_format_are_refused_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("log"), b"anything").unwrap();
        let before = files(dir.path());
        assert!(matches!(
            Store::open(dir.path(), 1 << 20),
            Err(Error::StoreFormat { .. })
        ));
        assert_eq!(files(dir.path()), before);
    }

    #[test]
    fn an_undecodable_record_is_refused_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        put(&store, &[Record::Entry(entry(1, b"a"))]).unwrap();
        drop(store);
        // A whole frame whose body names no record kind.
        let mut log = fs::read(dir.path().join("log")).unwrap();
        let first = log.len() as u64;
        log.extend([2, 0, 0, 0, 0xff, 0xff]);
        fs::write(dir.path().join("log"), &log).unwrap();
        let before = files(dir.path());

        let err = Store::open(dir.path(), 1 << 20).err().unwrap();
        assert!(matches!(err, Error::StoreUnreadable { file: "log", offset } if offset == first));
        assert_eq!(err.exit_code(), 78);
        assert_eq!(files(dir.path()), before);
    }

    #[test]
    fn a_record_cut_short_ends_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        put(&store, &[Record::Entry(entry(1, b"a"))]).unwrap();
        drop(store);
        let whole = fs::read(dir.path().join("log")).unwrap();
        let torn = frame(&Record::Entry(entry(2, b"b"))).unwrap();
        let mut log = whole.clone();
        log.extend(&torn[..torn.len() - 1]);
        fs::write(dir.path().join("log"), &log).unwrap();

        let store = Store::open(dir.path(), 1 << 20).unwrap();
        assert_eq!(
            store.lock().entries.keys().copied().collect::<Vec<_>>(),
            [1]
        );
        assert_eq!(fs::read(dir.path().join("log")).unwrap(), whole);
        put(&store, &[Record::Entry(entry(2, b"b"))]).unwrap();
        drop(store);
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        assert_eq!(
            store.lock().entries.keys().copied().collect::<Vec<_>>(),
            [1, 2]
        );
    }

    #[test]
    fn a_write_past_the_bound_is_refused_whole() {
        let dir = tempfile::tempdir().unwrap();
        let one = frame(&Record::Entry(entry(1, &[0; 100]))).unwrap().len() as u64;
        let store = Store::open(dir.path(), 2 * one).unwrap();
        put(&store, &[Record::Entry(entry(1, &[0; 100]))]).unwrap();
        assert!(!store.is_full());

        let err = put(
            &store,
            &[
                Record::Entry(entry(2, &[0; 100])),
                Record::Entry(entry(3, &[0; 100])),
            ],
        )
        .unwrap_err();
        assert!(matches!(err, Error::StoreFull { needed, .. } if needed == 3 * one));
        assert_eq!(err.exit_code(), 70);
        assert!(store.is_full());
        assert_eq!(store.bytes(), one);
        assert_eq!(fs::metadata(dir.path().join("log")).unwrap().len(), one);
    }

    #[test]
    fn a_snapshot_counts_against_the_bound() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 1000).unwrap();
        let meta = SnapshotMeta::default();
        store.save_snapshot(&meta, &[0; 400]).unwrap();
        // The new snapshot is written beside the current one.
        assert!(matches!(
            store.save_snapshot(&meta, &[0; 600]),
            Err(Error::StoreFull { .. })
        ));
        store.save_snapshot(&meta, &[0; 500]).unwrap();
        assert!(store.bytes() < 600);
    }

    #[test]
    fn an_older_snapshot_never_replaces_a_newer_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        let at = |index| SnapshotMeta {
            last_log_id: Some(entry(index, b"").log_id),
            ..Default::default()
        };
        store.save_snapshot(&at(50), b"newer").unwrap();
        store.save_snapshot(&at(1), b"older").unwrap();
        assert_eq!(store.snapshot(), Some((at(50), b"newer".to_vec())));
        drop(store);
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        assert_eq!(store.snapshot(), Some((at(50), b"newer".to_vec())));
    }

    #[tokio::test]
    async fn a_purge_gives_bytes_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path(), 1 << 20).unwrap();
        let records: Vec<_> = (1..=100)
            .map(|i| Record::Entry(entry(i, &[0; 100])))
            .collect();
        put(&store, &records).unwrap();
        let before = store.bytes();

        let upto = entry(90, b"").log_id;
        let meta = SnapshotMeta {
            last_log_id: Some(upto),
            ..Default::default()
        };
        store.save_snapshot(&meta, b"").unwrap();
        store.purge(upto).await.unwrap();
        assert!(
            store.bytes() < before / 5,
            "{} of {before} bytes left",
            store.bytes()
        );
        drop(store);

        let mut store = Store::open(dir.path(), 1 << 20).unwrap();
        let state = store.get_log_state().await.unwrap();
        assert_eq!(state.last_purged_log_id, Some(upto));
        assert_eq!(state.last_log_id.map(|id| id.index), Some(100));
        assert_eq!(store.lock().entries.keys().next(), Some(&91));
    }

    // The snapshot is older than what the log lacks: one received was not
    // written before the process ended.
    #[tokio::test]
    async fn a_log_purged_past_its_snapshot_opens_empty_as_another_voter() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path(), 1 << 20).unwrap();
        let me = |incarnation| Identity {
            incarnation,
            seq: incarnation,
        };
        store.identity(|| me(1)).unwrap();
        let records: Vec<_> = (1..=9).map(|i| Record::Entry(entry(i, b""))).collect();
        put(&store, &records).unwrap();
        let meta = SnapshotMeta {
            last_log_id: Some(entry(3, b"").log_id),
            ..Default::default()
        };
        store.save_snapshot(&meta, b"").unwrap();
        store.purge(entry(3, b"").log_id).await.unwrap();
        drop(store);
        let mut store = Store::open(dir.path(), 1 << 20).unwrap();
        assert_eq!(store.snapshot_index(), Some(3), "a whole store stays");
        assert_eq!(store.identity(|| unreachable!()).unwrap(), me(1));

        store.purge(entry(6, b"").log_id).await.unwrap();
        drop(store);
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        assert_eq!((store.purged(), store.snapshot_index()), (None, None));
        assert_eq!(store.identity(|| me(2)).unwrap(), me(2));
    }

    #[tokio::test]
    async fn a_purge_near_the_bound_keeps_the_log_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let records: Vec<_> = (1..=100)
            .map(|i| Record::Entry(entry(i, &[0; 100])))
            .collect();
        let size: u64 = records.iter().map(|r| frame(r).unwrap().len() as u64).sum();
        // Room for the log and a purge record, not for a copy beside it.
        let mut store = Store::open(dir.path(), size + 100).unwrap();
        put(&store, &records).unwrap();

        let upto = entry(50, b"").log_id;
        let meta = SnapshotMeta {
            last_log_id: Some(upto),
            ..Default::default()
        };
        store.save_snapshot(&meta, b"").unwrap();
        store.purge(upto).await.unwrap();
        assert!(!store.is_full());
        assert!(store.bytes() > size, "nothing was given back");
        drop(store);

        let mut store = Store::open(dir.path(), size + 100).unwrap();
        let state = store.get_log_state().await.unwrap();
        assert_eq!(state.last_purged_log_id, Some(upto));
        assert_eq!(store.lock().entries.keys().next(), Some(&51));
    }

    #[tokio::test]
    async fn a_truncation_is_observed_before_the_entries_that_replace_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path(), 1 << 20).unwrap();
        store.keep(vec![entry(1, b"a"), entry(2, b"b")]).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        store.observe({
            let seen = seen.clone();
            move |c| {
                seen.lock().unwrap().push(match c {
                    Change::Truncated(i) => (i, None),
                    Change::Held(e) => (e.log_id.index, Some(0)),
                    Change::Stored(e) | Change::Restored(e) => {
                        (e.log_id.index, Some(e.log_id.leader_id.term))
                    }
                    Change::Committed(e) => (e.log_id.index, Some(u64::MAX)),
                    Change::Installed(l) => (l.index, Some(u64::MAX - 1)),
                    Change::Saved(l) => (l.index, Some(u64::MAX - 2)),
                    Change::Configured(_) => return,
                })
            }
        });
        store.truncate(entry(2, b"").log_id).await.unwrap();
        let mut replacing = entry(2, b"c");
        replacing.log_id.leader_id.term = 2;
        store.keep(vec![replacing]).unwrap();
        let stored = [(1, Some(1)), (2, Some(1))];
        assert_eq!(
            *seen.lock().unwrap(),
            [stored[0], stored[1], (2, None), (2, Some(2))]
        );
    }

    // After a restart an entry above the snapshot may still be
    // uncommitted, so the contact core must list it as stored; one at or
    // below it is applied already. The snapshot the store kept is
    // reported from the start: a witness purges only below the snapshot
    // each engine reports, and one reporting none holds every purge.
    #[test]
    fn a_restart_observes_the_kept_snapshot_and_the_entries_above_it_as_restored() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        store.keep(vec![entry(1, b"a"), entry(2, b"b")]).unwrap();
        store.save_snapshot(&snapshot_meta(1), b"state").unwrap();
        drop(store);
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        store.observe({
            let seen = seen.clone();
            move |c| {
                seen.lock().unwrap().push(match c {
                    Change::Saved(l) => (l.index, "saved"),
                    Change::Configured(_) => return,
                    Change::Held(e) => (e.log_id.index, "held"),
                    Change::Restored(e) => (e.log_id.index, "restored"),
                    _ => (0, "other"),
                })
            }
        });
        store.committed(&entry(2, b"b"));
        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            [(1, "saved"), (1, "held"), (2, "restored"), (0, "other")]
        );
    }

    #[test]
    fn a_guard_refuses_a_held_entry_at_start_and_a_new_one_before_writing_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        store.keep(vec![entry(1, b"ok"), entry(2, b"bad")]).unwrap();
        let check = |b: &[u8]| match b {
            b"bad" => Err(Error::UnknownDigest {
                command: "cut".into(),
            }),
            _ => Ok(()),
        };
        assert_eq!(store.guard(check).unwrap_err().exit_code(), 78);

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        store.guard(check).unwrap();
        store.keep(vec![entry(1, b"ok")]).unwrap();
        let before = files(dir.path());
        assert!(store.keep(vec![entry(2, b"ok"), entry(3, b"bad")]).is_err());
        assert_eq!(store.exit_code(), Some(78));
        assert_eq!(files(dir.path()), before);
    }

    #[test]
    fn an_entry_using_a_digest_the_build_lacks_is_never_stored() {
        use crate::entry::{Body, Entry as Log};
        let enable = |digest| {
            let body = Body::EnableCommands(vec![("cut".into(), [digest; 32])]);
            let bytes = Log {
                e_ns: 0,
                floor_ns: 0,
                body,
            }
            .encode()
            .unwrap();
            entry(1, &bytes)
        };
        let known = BTreeMap::from([("cut".to_string(), [1; 32])]);
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        crate::timeline::guard(&store, known.clone()).unwrap();
        store.keep(vec![enable(1)]).unwrap();
        assert!(store.keep(vec![enable(2)]).is_err());
        let err = store.take_stopped().unwrap_err();
        assert_eq!(err.exit_code(), 78);
        assert_eq!(
            err.to_string(),
            "the log stopped on a refused write: \
             the log enables or uses cut under a digest this build lacks"
        );
        // At start, over what the store holds.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        store.keep(vec![enable(2)]).unwrap();
        let err = crate::timeline::guard(&store, known).unwrap_err();
        assert_eq!(err.exit_code(), 78);
    }

    // A held store asks for no snapshot as one comes due, and says the
    // hold deferred it; dropping the hold, on whatever path, asks for it.
    #[tokio::test(start_paused = true)]
    async fn a_hold_defers_the_snapshot_due_until_it_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 64 << 20).unwrap();
        let asked = || {
            let notified = store.due.notified();
            async { tokio::time::timeout(std::time::Duration::from_secs(1), notified).await }
        };
        let hold = store.hold_purges();
        let entries: Vec<_> = (1..SNAPSHOT_ENTRIES).map(|i| entry(i, b"")).collect();
        store.keep(entries).unwrap();
        assert!(!hold.deferred(), "nothing due yet");
        store.keep(vec![entry(SNAPSHOT_ENTRIES, b"")]).unwrap();
        assert!(hold.deferred());
        assert!(asked().await.is_err(), "no snapshot while held");
        drop(hold);
        assert!(asked().await.is_ok(), "the deferred snapshot once dropped");
        assert_eq!(store.entry(1).unwrap().log_id.index, 1);

        // Unheld, a due store asks at once, and a new hold starts clean.
        store.keep(vec![entry(SNAPSHOT_ENTRIES + 1, b"")]).unwrap();
        assert!(asked().await.is_ok());
        assert!(!store.hold_purges().deferred());
    }

    // A snapshot asked for before a hold and saved while it lasts leaves
    // nothing deferred, though a keep came while it was due.
    #[test]
    fn a_snapshot_saved_while_held_leaves_nothing_deferred() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 64 << 20).unwrap();
        let entries: Vec<_> = (1..=SNAPSHOT_ENTRIES).map(|i| entry(i, b"")).collect();
        store.keep(entries).unwrap();
        let hold = store.hold_purges();
        store.keep(vec![entry(SNAPSHOT_ENTRIES + 1, b"")]).unwrap();
        assert!(hold.deferred());
        store
            .save_snapshot(&snapshot_meta(SNAPSHOT_ENTRIES), b"")
            .unwrap();
        assert!(!hold.deferred());
    }

    #[test]
    fn a_snapshot_comes_due_by_bytes_or_by_entries_and_a_save_resets_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 64 << 20).unwrap();
        let big: Vec<_> = (1..=48).map(|i| entry(i, &[0; 128 << 10])).collect();
        store.keep(big[..47].to_vec()).unwrap();
        assert!(!store.snapshot_due(), "47 x 128 KiB is below 6 MiB");
        store.keep(big[47..].to_vec()).unwrap();
        assert!(store.snapshot_due());
        let meta = SnapshotMeta {
            last_log_id: Some(big[47].log_id),
            ..Default::default()
        };
        store.save_snapshot(&meta, b"state").unwrap();
        assert!(!store.snapshot_due());

        let small: Vec<_> = (49..49 + SNAPSHOT_ENTRIES)
            .map(|i| entry(i, b"a"))
            .collect();
        store.keep(small[1..].to_vec()).unwrap();
        assert!(!store.snapshot_due());
        store.keep(small[..1].to_vec()).unwrap();
        assert!(store.snapshot_due());
    }

    #[test]
    fn the_log_since_the_last_snapshot_counts_across_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 64 << 20).unwrap();
        let big: Vec<_> = (1..=48).map(|i| entry(i, &[0; 128 << 10])).collect();
        store.keep(big[..47].to_vec()).unwrap();
        drop(store);
        let store = Store::open(dir.path(), 64 << 20).unwrap();
        assert!(!store.snapshot_due());
        store.keep(big[47..].to_vec()).unwrap();
        assert!(store.snapshot_due());
    }

    // A snapshot counts the log above it from each held entry's framed
    // length, kept when the entry was written or read back.
    #[test]
    fn each_held_entry_keeps_its_framed_length() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        store
            .keep(
                (1..=3)
                    .map(|i| entry(i, &vec![0; 100 * i as usize]))
                    .collect(),
            )
            .unwrap();
        let framed = |store: &Store| {
            let g = store.lock();
            for (entry, framed) in g.entries.values() {
                let bytes = frame(&Record::Entry(entry.clone())).unwrap();
                assert_eq!(*framed, bytes.len() as u64);
            }
            g.entries.len()
        };
        assert_eq!(framed(&store), 3);
        drop(store);
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        assert_eq!(framed(&store), 3);
        let meta = SnapshotMeta {
            last_log_id: Some(entry(1, b"").log_id),
            ..Default::default()
        };
        store.save_snapshot(&meta, b"state").unwrap();
        let above: u64 = store.lock().entries.range(2..).map(|(_, (_, n))| n).sum();
        assert_eq!(store.lock().since, (above, 2));
    }

    // openraft takes a snapshot's last entry when the build starts, saves
    // it once built while the log goes on, then purges below it keeping
    // RETAINED entries. Entries stored above that last entry count
    // towards the next snapshot, so the log stays within its share.
    #[tokio::test]
    async fn the_log_stays_within_its_share_across_slow_snapshot_builds() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path(), store_bound(DEFAULT_MAX_STATE)).unwrap();
        let body = vec![0; (128 << 10) - 64];
        let (mut last, mut most) = (0, 0);
        let keep = |last: &mut u64, most: &mut u64, store: &Store| {
            *last += 1;
            store.keep(vec![entry(*last, &body)]).unwrap();
            *most = (*most).max(store.lock().log_bytes);
        };
        for _ in 0..3 {
            while !store.snapshot_due() {
                keep(&mut last, &mut most, &store);
            }
            let built = entry(last, b"").log_id;
            // 896 KiB arrive while the snapshot is built.
            for _ in 0..7 {
                keep(&mut last, &mut most, &store);
            }
            let meta = SnapshotMeta {
                last_log_id: Some(built),
                ..Default::default()
            };
            store.save_snapshot(&meta, b"state").unwrap();
            let below = entry(built.index - RETAINED, b"").log_id;
            store.purge(below).await.unwrap();
        }
        assert!(most <= COMPACTION_BYTES, "{most} bytes of log");
    }

    #[tokio::test]
    async fn a_truncation_survives_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path(), 1 << 20).unwrap();
        put(
            &store,
            &[Record::Entry(entry(1, b"a")), Record::Entry(entry(2, b"b"))],
        )
        .unwrap();
        store.truncate(entry(2, b"").log_id).await.unwrap();
        drop(store);

        let store = Store::open(dir.path(), 1 << 20).unwrap();
        assert_eq!(
            store.lock().entries.keys().copied().collect::<Vec<_>>(),
            [1]
        );
    }

    // A store emptied in place keeps no record of what it acked and draws
    // a fresh incarnation; one of a witness snapshots at its own trigger
    // and tells the observer each snapshot it saved.
    #[test]
    fn an_emptied_store_draws_a_fresh_incarnation_and_saves_report_their_entry() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 4 << 20).unwrap();
        let id = |incarnation| Identity {
            incarnation,
            seq: 1,
        };
        assert_eq!(store.identity(|| id(1)).unwrap(), id(1));
        store.snapshot_every(1 << 10);
        store.keep(vec![entry(1, &[0; 600])]).unwrap();
        assert!(!store.snapshot_due());
        store.keep(vec![entry(2, &[0; 600])]).unwrap();
        assert!(store.snapshot_due(), "past 1 KiB of log");
        let saved = Arc::new(Mutex::new(Vec::new()));
        store.observe({
            let saved = saved.clone();
            move |c| {
                if let Change::Saved(l) = c {
                    saved.lock().unwrap().push(l.index);
                }
            }
        });
        store.save_snapshot(&snapshot_meta(2), b"").unwrap();
        assert_eq!(*saved.lock().unwrap(), [2]);
        assert_eq!(store.snapshot_index(), Some(2));

        store.empty().unwrap();
        assert!(store.is_empty());
        drop(store);
        let store = Store::open(dir.path(), 4 << 20).unwrap();
        assert!(store.is_empty(), "nothing comes back after a restart");
        assert_eq!(store.identity(|| id(2)).unwrap(), id(2));
    }

    // The restart record survives every emptying. A restart empty keeps
    // the incarnation, vote and floor; an emptying in place draws a fresh
    // incarnation with no vote and no floor; both keep the epochs heard
    // and that the pod held a group epoch, across a reopen.
    #[test]
    fn the_restart_record_survives_emptying() {
        use crate::report::Ballot;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        let id = |incarnation| Identity {
            incarnation,
            seq: incarnation,
        };
        store.identity(|| id(1)).unwrap();
        store.take_epoch(9).unwrap();
        store.keep(vec![entry(1, b"a")]).unwrap();
        let ballot = Ballot {
            epoch: 20,
            proposer: 4,
        };
        let floor = Floor {
            ballot,
            slot: "1".into(),
        };
        store
            .update(|r| {
                r.vote = Some(ballot);
                r.floor = Some(floor.clone());
                r.heard = 20;
            })
            .unwrap();
        store.leave().unwrap();
        drop(store);
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        assert!(store.is_empty() && store.group_epoch().is_none());
        let kept = RestartRecord {
            identity: Some(id(1)),
            heard: 20,
            heard_group: 9,
            vote: Some(ballot),
            floor: Some(floor),
            held: true,
            rejoins: BTreeMap::new(),
            process: 2,
        };
        assert_eq!(store.record(), Some(kept.clone()));

        store.empty().unwrap();
        drop(store);
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        assert_eq!(store.identity(|| id(2)).unwrap(), id(2));
        let fresh = RestartRecord {
            identity: Some(id(2)),
            vote: None,
            floor: None,
            process: 3,
            ..kept
        };
        assert_eq!(store.record(), Some(fresh));
    }

    // Each open is a process of its own number, above every one before it, an
    // emptying in between included.
    #[test]
    fn each_open_raises_the_process_number() {
        let dir = tempfile::tempdir().unwrap();
        for (process, empties) in [(1, false), (2, true), (3, false), (4, false)] {
            let store = Store::open(dir.path(), 1 << 20).unwrap();
            store.identity(crate::fresh).unwrap();
            assert_eq!(store.process(), process);
            if empties {
                store.empty().unwrap();
            }
        }
    }

    // A second process on a running voter's store would raise the number and
    // write the log beside it: it is refused before it reads or writes.
    #[test]
    fn a_store_held_open_is_refused_and_left_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        store.identity(crate::fresh).unwrap();
        let clone = store.clone();
        drop(store);
        let before = files(dir.path());
        let e = Store::open(dir.path(), 1 << 20).err().unwrap();
        assert!(matches!(e, Error::StoreInUse), "{e}");
        assert_eq!(e.exit_code(), 78);
        assert_eq!(files(dir.path()), before);
        drop(clone);
        assert_eq!(Store::open(dir.path(), 1 << 20).unwrap().process(), 2);
    }

    // Records without the group epoch are a store that took an epoch and
    // stored nothing, or left part way: an epoch alone is dropped at open,
    // so the store is fresh.
    #[test]
    fn an_epoch_without_records_is_dropped_at_open() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        store
            .identity(|| Identity {
                incarnation: 1,
                seq: 1,
            })
            .unwrap();
        store.take_epoch(9).unwrap();
        assert_eq!(store.group_epoch(), Some(9));
        drop(store);
        let store = Store::open(dir.path(), 1 << 20).unwrap();
        assert_eq!(store.group_epoch(), None);
        assert!(!dir.path().join(EPOCH_FILE).exists());
    }

    // A restart record that cannot be read is refused, exit 78, and kept:
    // taken for none, it would lower a vote or forget an epoch.
    #[test]
    fn an_unreadable_restart_record_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        drop(Store::open(dir.path(), 1 << 20).unwrap());
        std::fs::write(dir.path().join(RESTART_FILE), [0xff; 3]).unwrap();
        let e = Store::open(dir.path(), 1 << 20).err().unwrap();
        assert_eq!(e.exit_code(), 78, "{e}");
        assert!(dir.path().join(RESTART_FILE).exists());
    }
}
