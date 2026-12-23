//! A singleton's log of one: an append-only file that reaches the disk
//! before an entry is acknowledged, and a snapshot that bounds it.
//!
//! ```text
//! <dir>/format             the journal format, FORMAT
//! <dir>/journal            frames: (index, entry bytes, check)
//! <dir>/journal.snapshot   one frame: (index, state bytes, check)
//! ```
//!
//! [`Journal::open`] writes the format of this build into a directory that
//! holds no journal yet, and refuses a journal of any other format, or of
//! none, as [`io::ErrorKind::Unsupported`]: a build reads only its own.
//!
//! [`Journal::append`] writes one frame and `fdatasync`s it before it
//! returns. [`Journal::compact`] writes the snapshot beside the journal,
//! syncs it, renames it over the old one, syncs the directory and only then
//! empties the journal, so a crash at any point leaves a snapshot and a
//! journal that [`Journal::open`] replays to the same state: entries at or
//! below the snapshot's index are not replayed but returned as retained. A
//! compaction keeps the entries from the index its caller names on, those a
//! fault Void may still look up. A frame that is cut short or fails its
//! check is a torn write when it runs to the end of the journal, and cut off
//! at open; before the end it is damage, and open refuses the journal.
//!
//! The thresholds are the replicated store's ([`SNAPSHOT_BYTES`],
//! [`SNAPSHOT_ENTRIES`]).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use xxhash_rust::xxh3::xxh3_64;

use crate::store::{SNAPSHOT_BYTES, SNAPSHOT_ENTRIES};
use crate::wire::{frame, framed, unframe};

const LOG: &str = "journal";
const SNAPSHOT: &str = "journal.snapshot";
const FORMAT_FILE: &str = "format";

/// The one journal format of this build.
pub const FORMAT: &str = "mfdk-singleton-journal 1\n";

#[derive(Serialize, Deserialize)]
struct Record {
    index: u64,
    body: Vec<u8>,
    check: u64,
}

impl Record {
    fn new(index: u64, body: Vec<u8>) -> Record {
        let check = check(index, &body);
        Record { index, body, check }
    }

    fn sound(&self) -> bool {
        self.check == check(self.index, &self.body)
    }
}

fn check(index: u64, body: &[u8]) -> u64 {
    xxh3_64(&[&index.to_le_bytes()[..], body].concat())
}

/// What a journal held when it was opened: the snapshot, and the entries
/// after it in order.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Recovered {
    /// The index the snapshot covers through, and its state bytes.
    pub snapshot: Option<(u64, Vec<u8>)>,
    /// Each entry above the snapshot: its index and bytes.
    pub entries: Vec<(u64, Vec<u8>)>,
    /// Each entry at or below the snapshot the journal still holds, which
    /// the snapshot covers: its index and bytes.
    pub retained: Vec<(u64, Vec<u8>)>,
}

/// The open journal of one singleton.
pub struct Journal {
    dir: PathBuf,
    log: File,
    last: u64,
    bytes: u64,
    entries: u64,
    syncs: u64,
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Checks that the journal in `dir` is of this build's format, and marks
/// a directory that holds none yet with it.
fn check_format(dir: &Path) -> io::Result<()> {
    let refused = |found: &str| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "journal format {found:?} is not readable; this build reads {:?}",
                FORMAT.trim_end()
            ),
        )
    };
    match fs::read(dir.join(FORMAT_FILE)) {
        Ok(found) if found == FORMAT.as_bytes() => Ok(()),
        Ok(found) => Err(refused(String::from_utf8_lossy(&found).trim_end())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if dir.join(LOG).exists() || dir.join(SNAPSHOT).exists() {
                return Err(refused(""));
            }
            let tmp = dir.join(format!("{FORMAT_FILE}.tmp"));
            fs::write(&tmp, FORMAT)?;
            File::open(&tmp)?.sync_all()?;
            fs::rename(&tmp, dir.join(FORMAT_FILE))?;
            sync_dir(dir)
        }
        Err(e) => Err(e),
    }
}

fn read_snapshot(dir: &Path) -> io::Result<Option<(u64, Vec<u8>)>> {
    let bytes = match fs::read(dir.join(SNAPSHOT)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    // The file is renamed into place whole: a snapshot that does not read
    // is damage, not a torn write.
    let unreadable = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "the journal snapshot is unreadable",
        )
    };
    let (record, _) = unframe::<Record>(&bytes).ok_or_else(unreadable)?;
    let record = record.map_err(|_| unreadable())?;
    if !record.sound() {
        return Err(unreadable());
    }
    Ok(Some((record.index, record.body)))
}

impl Journal {
    /// Opens the journal in `dir`, creating it empty, and returns what it
    /// held. A torn frame at the end of the journal is cut off; a bad frame
    /// before the end is [`io::ErrorKind::InvalidData`].
    pub fn open(dir: &Path) -> io::Result<(Journal, Recovered)> {
        fs::create_dir_all(dir)?;
        check_format(dir)?;
        let snapshot = read_snapshot(dir)?;
        let floor = snapshot.as_ref().map_or(0, |(i, _)| *i);
        let path = dir.join(LOG);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        let (mut entries, mut retained, mut at, mut last) = (Vec::new(), Vec::new(), 0, floor);
        let mut above = 0;
        while let Some((record, len)) = unframe::<Record>(&bytes[at..]) {
            let good = record
                .ok()
                .filter(|r| r.sound() && (r.index <= floor || r.index == last + 1));
            let Some(r) = good else {
                // Each append is synced before the next, so only the last
                // frame can be torn.
                if at + len < bytes.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("{}: a damaged entry at byte {at}", path.display()),
                    ));
                }
                break;
            };
            // At or below the snapshot: kept by a compaction, or one that
            // crashed before it rewrote the journal.
            if r.index > floor {
                last = r.index;
                above += len;
                entries.push((r.index, r.body));
            } else {
                retained.push((r.index, r.body));
            }
            at += len;
        }
        let log = OpenOptions::new().create(true).append(true).open(&path)?;
        let mut journal = Journal {
            dir: dir.to_path_buf(),
            log,
            last,
            bytes: above as u64,
            entries: entries.len() as u64,
            syncs: 0,
        };
        if at < bytes.len() {
            journal.log.set_len(at as u64)?;
            journal.sync()?;
        }
        sync_dir(dir)?;
        let found = Recovered {
            snapshot,
            entries,
            retained,
        };
        Ok((journal, found))
    }

    fn sync(&mut self) -> io::Result<()> {
        self.syncs += 1;
        self.log.sync_data()
    }

    /// Appends `body` as the next entry, `fdatasync`ed before it returns,
    /// and returns its index.
    pub fn append(&mut self, body: &[u8]) -> io::Result<u64> {
        let index = self.last + 1;
        let bytes = frame(&Record::new(index, body.to_vec()))?;
        self.log.write_all(&bytes)?;
        self.sync()?;
        self.last = index;
        self.bytes += bytes.len() as u64;
        self.entries += 1;
        Ok(index)
    }

    /// The index of the last entry.
    pub fn last(&self) -> u64 {
        self.last
    }

    /// How many times the journal has synced its data file.
    pub fn syncs(&self) -> u64 {
        self.syncs
    }

    /// Whether the journal holds enough above its snapshot that the next
    /// one is due.
    pub fn due(&self) -> bool {
        self.bytes >= SNAPSHOT_BYTES || self.entries >= SNAPSHOT_ENTRIES
    }

    /// Replaces the snapshot with `state`, the state after the entry
    /// [`Journal::last`], and keeps in the journal only the entries from
    /// index `keep` on; all of them go at `None`.
    pub fn compact(&mut self, state: &[u8], keep: Option<u64>) -> io::Result<()> {
        self.save(state)?;
        let path = self.dir.join(LOG);
        let bytes = match keep {
            Some(_) => fs::read(&path)?,
            None => Vec::new(),
        };
        let mut at = 0;
        while let Some((Ok(r), len)) = unframe::<Record>(&bytes[at..]) {
            if keep.is_some_and(|k| r.index >= k) {
                break;
            }
            at += len;
        }
        if at < bytes.len() {
            let tmp = self.dir.join(format!("{LOG}.tmp"));
            let mut file = File::create(&tmp)?;
            file.write_all(&bytes[at..])?;
            file.sync_all()?;
            fs::rename(&tmp, &path)?;
            sync_dir(&self.dir)?;
            self.log = OpenOptions::new().append(true).open(&path)?;
        } else {
            self.log.set_len(0)?;
            self.sync()?;
        }
        self.bytes = 0;
        self.entries = 0;
        Ok(())
    }

    /// The part of [`Journal::compact`] before the journal is emptied.
    fn save(&self, state: &[u8]) -> io::Result<()> {
        let tmp = self.dir.join(format!("{SNAPSHOT}.tmp"));
        let mut file = File::create(&tmp)?;
        file.write_all(&framed(&Record::new(self.last, state.to_vec()))?)?;
        file.sync_all()?;
        fs::rename(&tmp, self.dir.join(SNAPSHOT))?;
        sync_dir(&self.dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bodies(r: &Recovered) -> Vec<(u64, &[u8])> {
        r.entries.iter().map(|(i, b)| (*i, b.as_slice())).collect()
    }

    #[test]
    fn each_append_is_synced_before_it_returns() {
        let dir = tempfile::tempdir().unwrap();
        let (mut j, _) = Journal::open(dir.path()).unwrap();
        let before = j.syncs();
        assert_eq!(j.append(b"a").unwrap(), 1);
        assert_eq!(j.syncs(), before + 1);
        assert_eq!(j.append(b"b").unwrap(), 2);
        assert_eq!(j.syncs(), before + 2);
    }

    #[test]
    fn a_reopened_journal_replays_its_entries_and_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let (mut j, found) = Journal::open(dir.path()).unwrap();
        assert_eq!(found, Recovered::default());
        j.append(b"a").unwrap();
        j.append(b"b").unwrap();
        drop(j);
        let (mut j, found) = Journal::open(dir.path()).unwrap();
        assert_eq!(bodies(&found), [(1, &b"a"[..]), (2, &b"b"[..])]);
        assert_eq!(j.append(b"c").unwrap(), 3);
    }

    #[test]
    fn a_torn_tail_is_cut_off_and_the_entries_before_it_kept() {
        for tear in [
            |bytes: &mut Vec<u8>| bytes.truncate(bytes.len() - 3),
            |bytes: &mut Vec<u8>| *bytes.last_mut().unwrap() ^= 0xff,
            |bytes: &mut Vec<u8>| bytes.extend_from_slice(&[9, 0, 0, 0, 1]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (mut j, _) = Journal::open(dir.path()).unwrap();
            j.append(b"a").unwrap();
            j.append(b"b").unwrap();
            drop(j);
            let path = dir.path().join(LOG);
            let mut bytes = fs::read(&path).unwrap();
            tear(&mut bytes);
            fs::write(&path, &bytes).unwrap();
            let (mut j, found) = Journal::open(dir.path()).unwrap();
            let kept = found.entries.len();
            assert!(kept == 1 || kept == 2, "{kept}");
            assert_eq!(found.entries[0], (1, b"a".to_vec()));
            assert_eq!(j.append(b"z").unwrap(), kept as u64 + 1);
            drop(j);
            let (_, again) = Journal::open(dir.path()).unwrap();
            assert_eq!(again.entries.len(), kept + 1);
            assert_eq!(again.entries[kept].1, b"z");
        }
    }

    #[test]
    fn a_compacted_journal_replays_the_snapshot_and_the_tail() {
        let dir = tempfile::tempdir().unwrap();
        let (mut j, _) = Journal::open(dir.path()).unwrap();
        j.append(b"a").unwrap();
        j.append(b"b").unwrap();
        j.compact(b"state-2", None).unwrap();
        assert_eq!(fs::metadata(dir.path().join(LOG)).unwrap().len(), 0);
        j.append(b"c").unwrap();
        drop(j);
        let (j, found) = Journal::open(dir.path()).unwrap();
        assert_eq!(found.snapshot, Some((2, b"state-2".to_vec())));
        assert_eq!(bodies(&found), [(3, &b"c"[..])]);
        assert_eq!(j.last(), 3);
    }

    // The state is bounded by what the function declares, not by a frame
    // of the peer channels: the snapshot of a larger one is written and
    // read back.
    #[test]
    fn a_state_larger_than_a_peer_frame_compacts_and_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let (mut j, _) = Journal::open(dir.path()).unwrap();
        j.append(b"a").unwrap();
        let state = vec![7; crate::wire::MAX_FRAME + 1];
        j.compact(&state, None).unwrap();
        drop(j);
        let (_, found) = Journal::open(dir.path()).unwrap();
        assert_eq!(found.snapshot, Some((1, state)));
    }

    #[test]
    fn a_crash_between_the_snapshot_and_the_truncate_replays_each_entry_once() {
        let dir = tempfile::tempdir().unwrap();
        let (mut j, _) = Journal::open(dir.path()).unwrap();
        j.append(b"a").unwrap();
        j.append(b"b").unwrap();
        j.save(b"state-2").unwrap();
        drop(j);
        let (mut j, found) = Journal::open(dir.path()).unwrap();
        assert_eq!(found.snapshot, Some((2, b"state-2".to_vec())));
        assert!(found.entries.is_empty());
        assert_eq!(j.append(b"c").unwrap(), 3);
        drop(j);
        let (_, found) = Journal::open(dir.path()).unwrap();
        assert_eq!(bodies(&found), [(3, &b"c"[..])]);
    }

    #[test]
    fn the_snapshot_thresholds_are_the_replicated_stores() {
        let dir = tempfile::tempdir().unwrap();
        let (mut j, _) = Journal::open(dir.path()).unwrap();
        assert!(!j.due());
        for _ in 0..SNAPSHOT_ENTRIES {
            j.append(b"x").unwrap();
        }
        assert!(j.due());
        j.compact(b"s", None).unwrap();
        assert!(!j.due());
    }

    #[test]
    fn a_damaged_snapshot_refuses_to_open() {
        let dir = tempfile::tempdir().unwrap();
        let (mut j, _) = Journal::open(dir.path()).unwrap();
        j.append(b"a").unwrap();
        j.compact(b"s", None).unwrap();
        drop(j);
        fs::write(dir.path().join(SNAPSHOT), b"junk").unwrap();
        assert!(Journal::open(dir.path()).is_err());
    }

    // A bad frame with sound frames after it is damage, not a torn write:
    // each of those was synced and answered, so open refuses rather than
    // cut them off.
    #[test]
    fn a_damaged_entry_before_the_end_refuses_to_open() {
        let dir = tempfile::tempdir().unwrap();
        let (mut j, _) = Journal::open(dir.path()).unwrap();
        for body in [b"a", b"b", b"c"] {
            j.append(body).unwrap();
        }
        drop(j);
        let path = dir.path().join(LOG);
        let mut bytes = fs::read(&path).unwrap();
        let first = frame(&Record::new(1, b"a".to_vec())).unwrap().len();
        // A byte of the second frame's body.
        bytes[first + first / 2] ^= 0xff;
        fs::write(&path, &bytes).unwrap();
        let e = Journal::open(dir.path()).err().expect("refused");
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        assert_eq!(fs::read(&path).unwrap(), bytes, "nothing was cut");
    }

    // A compaction keeps the entries from the index it is given on; a
    // reopen returns them as retained and replays only what follows.
    #[test]
    fn a_compaction_keeps_the_entries_from_the_index_given() {
        let dir = tempfile::tempdir().unwrap();
        let (mut j, _) = Journal::open(dir.path()).unwrap();
        for body in [b"a", b"b", b"c"] {
            j.append(body).unwrap();
        }
        j.compact(b"s", Some(2)).unwrap();
        j.append(b"d").unwrap();
        drop(j);
        let (j, found) = Journal::open(dir.path()).unwrap();
        assert_eq!(found.snapshot, Some((3, b"s".to_vec())));
        assert_eq!(found.retained, vec![(2, b"b".to_vec()), (3, b"c".to_vec())]);
        assert_eq!(bodies(&found), vec![(4, &b"d"[..])]);
        assert_eq!(j.last(), 4);
    }
}
