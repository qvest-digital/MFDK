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
//! <dir>/log         frames: votes, entries, truncations, the purge point
//! <dir>/snapshot    one frame of snapshot metadata, then the state bytes
//! ```

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::ops::RangeBounds;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use openraft::storage::{LogFlushed, LogState, RaftLogStorage};
use openraft::{
    AnyError, BasicNode, Entry, ErrorSubject, ErrorVerb, LogId, OptionalSend, RaftLogReader,
    SnapshotMeta, StorageError, StorageIOError, Vote,
};
use serde::{Deserialize, Serialize};

use crate::wire::{frame, unframe};
use crate::{Error, NodeId, TypeConfig};

/// The one storage format of this build.
const FORMAT: &str = "mfdk-replica-store 1\n";

const FORMAT_FILE: &str = "format";
const LOG_FILE: &str = "log";
const SNAPSHOT_FILE: &str = "snapshot";

/// A function's maximum state size when it declares none: the product
/// state as the state codec encodes it.
pub const DEFAULT_MAX_STATE: u64 = 1 << 20;

/// The bound on the MFDK's own part of a snapshot.
pub const MFDK_STATE_MAX: u64 = 1 << 20;

/// Log bytes past which a snapshot is taken and the log compacted.
pub const COMPACTION_BYTES: u64 = 8 << 20;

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

type Snapshot = (SnapshotMeta<NodeId, BasicNode>, Vec<u8>);

#[derive(Serialize, Deserialize, Clone)]
enum Record {
    Vote(Vote<NodeId>),
    Entry(Entry<TypeConfig>),
    /// Drops every entry from this index on.
    Truncate(u64),
    /// Drops every entry up to and including this one.
    Purged(LogId<NodeId>),
}

/// A voter's store. Clones share it.
#[derive(Clone)]
pub struct Store {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    dir: PathBuf,
    bound: u64,
    log: File,
    log_bytes: u64,
    snapshot_bytes: u64,
    vote: Option<Vote<NodeId>>,
    purged: Option<LogId<NodeId>>,
    entries: BTreeMap<u64, Entry<TypeConfig>>,
    snapshot: Option<Snapshot>,
    full: bool,
    refused: bool,
}

impl Store {
    /// Opens the store in `dir`, creating an empty one if `dir` is empty or
    /// absent. A store of another format, or one whose records do not
    /// decode, is refused and left untouched. A record cut short at the end
    /// of the log was never acknowledged and is dropped.
    pub fn open(dir: &Path, bound: u64) -> Result<Store, Error> {
        fs::create_dir_all(dir)?;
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

        let mut inner = Inner {
            dir: dir.to_path_buf(),
            bound,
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
            refused: false,
        };
        let whole = inner.load_log()?;
        inner.load_snapshot()?;

        // Only a store that reads whole loses its unacknowledged writes: a
        // record cut short at the end of the log, and `.tmp` files cut short
        // before their rename.
        if whole < fs::metadata(dir.join(LOG_FILE))?.len() {
            OpenOptions::new()
                .write(true)
                .open(dir.join(LOG_FILE))?
                .set_len(whole)?;
        }
        for name in [LOG_FILE, SNAPSHOT_FILE] {
            match fs::remove_file(dir.join(format!("{name}.tmp"))) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        Ok(Store {
            inner: Arc::new(Mutex::new(inner)),
        })
    }

    /// Whether the store holds nothing: no vote, no entry, no snapshot.
    pub fn is_empty(&self) -> bool {
        let g = self.lock();
        g.vote.is_none() && g.purged.is_none() && g.entries.is_empty() && g.snapshot.is_none()
    }

    /// Whether a write was refused for the bound. openraft stops at the
    /// refused write; the replica then exits with `store_full`.
    pub fn is_full(&self) -> bool {
        self.lock().full
    }

    /// Whether a snapshot was refused because its state does not decode.
    /// openraft stops at the refused install; the replica then exits 78.
    pub fn is_refused(&self) -> bool {
        self.lock().refused
    }

    pub(crate) fn refuse(&self) {
        self.lock().refused = true;
    }

    /// The bytes the store's files hold.
    pub fn bytes(&self) -> u64 {
        let g = self.lock();
        g.log_bytes + g.snapshot_bytes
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
        meta: &SnapshotMeta<NodeId, BasicNode>,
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
        write_by_rename(&g.dir, SNAPSHOT_FILE, &bytes)?;
        g.snapshot_bytes = bytes.len() as u64;
        g.snapshot = Some((meta.clone(), data.to_vec()));
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Inner {
    fn check(&mut self, needed: u64) -> Result<(), Error> {
        if needed > self.bound {
            self.full = true;
            return Err(Error::StoreFull {
                bound: self.bound,
                needed,
            });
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
            self.replay(record);
            at += used;
        }
        self.log_bytes = at as u64;
        Ok(self.log_bytes)
    }

    fn replay(&mut self, record: Record) {
        match record {
            Record::Vote(vote) => self.vote = Some(vote),
            Record::Entry(entry) => {
                self.entries.insert(entry.log_id.index, entry);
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

    fn append(&mut self, records: &[Record]) -> Result<(), Error> {
        let mut buf = Vec::new();
        for record in records {
            buf.extend(frame(record)?);
        }
        self.check(self.log_bytes + self.snapshot_bytes + buf.len() as u64)?;
        self.log.write_all(&buf)?;
        self.log_bytes += buf.len() as u64;
        Ok(())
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
        for entry in self.entries.values() {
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
            .map(|(_, e)| e.clone())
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
            .map(|e| e.log_id)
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
        let entries: Vec<_> = entries.into_iter().collect();
        let records: Vec<_> = entries.iter().cloned().map(Record::Entry).collect();
        let mut g = self.lock();
        g.append(&records)
            .map_err(|e| storage_error(ErrorSubject::Logs, ErrorVerb::Write, e))?;
        for entry in entries {
            g.entries.insert(entry.log_id.index, entry);
        }
        drop(g);
        callback.log_io_completed(Ok(()));
        Ok(())
    }

    async fn truncate(&mut self, log_id: LogId<NodeId>) -> Result<(), StorageError<NodeId>> {
        let mut g = self.lock();
        g.append(&[Record::Truncate(log_id.index)])
            .map_err(|e| storage_error(ErrorSubject::Logs, ErrorVerb::Delete, e))?;
        g.entries.split_off(&log_id.index);
        Ok(())
    }

    async fn purge(&mut self, log_id: LogId<NodeId>) -> Result<(), StorageError<NodeId>> {
        let mut g = self.lock();
        g.append(&[Record::Purged(log_id)])
            .map_err(|e| storage_error(ErrorSubject::Logs, ErrorVerb::Delete, e))?;
        g.replay(Record::Purged(log_id));
        g.compact()
            .map_err(|e| storage_error(ErrorSubject::Logs, ErrorVerb::Delete, e))
    }
}

#[cfg(test)]
mod tests {
    use openraft::{CommittedLeaderId, EntryPayload};

    use super::*;

    fn entry(index: u64, body: &[u8]) -> Entry<TypeConfig> {
        Entry {
            log_id: LogId::new(CommittedLeaderId::new(1, 0), index),
            payload: EntryPayload::Normal(body.to_vec()),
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
        g.append(records)?;
        for record in records {
            g.replay(record.clone());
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
    fn another_format_is_refused_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("format"), "mfdk-replica-store 2\n").unwrap();
        fs::write(dir.path().join("log"), b"anything").unwrap();
        let before = files(dir.path());

        let err = Store::open(dir.path(), 1 << 20).err().unwrap();
        assert!(matches!(&err, Error::StoreFormat { found } if found == "mfdk-replica-store 2"));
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
}
