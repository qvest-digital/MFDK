//! openraft's state machine over a [`State`]: applies committed entries in
//! log order, and builds, keeps and installs snapshots in the [`Store`].

use std::io::{self, Cursor, SeekFrom};
use std::pin::Pin;
use std::task::{Context, Poll};

use openraft::storage::{RaftStateMachine, Snapshot};
use openraft::{
    AnyError, Entry, EntryPayload, ErrorSubject, ErrorVerb, LogId, OptionalSend,
    RaftSnapshotBuilder, SnapshotMeta, StorageError, StorageIOError, StoredMembership,
};
use tokio::io::{AsyncRead, AsyncSeek, AsyncWrite, ReadBuf};

use crate::store::Store;
use crate::timeline::Skim;
use crate::{Error, Member, NodeId, TypeConfig};

/// The replicated state above the log.
pub trait State: Send + Sync + 'static {
    /// Applies one committed entry: its body, or `None` for an entry
    /// openraft writes itself, a blank one or a membership change. Entries
    /// come in log order. An error stops the log; the replica then exits
    /// with the error's code, which [`Store::exit_code`] holds.
    fn apply(&mut self, log_id: LogId<NodeId>, body: Option<&[u8]>) -> Result<(), Error>;
    /// Encodes the state for a snapshot.
    fn encode(&self) -> Vec<u8>;
    /// Whether the log above a snapshot of the state leads to the set's
    /// state: a voter puts off its own snapshot while not.
    fn sound(&self) -> bool {
        true
    }
    /// Replaces the state with the one `bytes` encodes.
    fn decode(&mut self, bytes: &[u8]) -> Result<(), Error>;
    /// Replaces the state with a snapshot's, which `bytes` encodes and
    /// `last` is the last entry of: [`State::decode`] unless the state
    /// keeps the index of the entry it applied last.
    fn install(&mut self, bytes: &[u8], _last: Option<LogId<NodeId>>) -> Result<(), Error> {
        self.decode(bytes)
    }
    /// Whether a leader's snapshot is received whole and the store keeps
    /// it as sent. When not, as for the witness, the snapshot is a
    /// [`Commands`](crate::timeline::Commands) one and streams in without
    /// its function state ([`Skim`]), and the store keeps the state's own
    /// encoding of what it took from it.
    const KEEPS_SNAPSHOT: bool = true;
}

/// A snapshot's bytes as openraft writes, seeks and reads them.
pub enum SnapshotBytes {
    /// Every byte, in memory: a snapshot built, held or received whole.
    Whole(Cursor<Vec<u8>>),
    /// A snapshot received without its function state; it is never read.
    Skimmed(Skim),
}

impl SnapshotBytes {
    fn into_bytes(self) -> Result<Vec<u8>, Error> {
        match self {
            SnapshotBytes::Whole(c) => Ok(c.into_inner()),
            SnapshotBytes::Skimmed(s) => s.finish(),
        }
    }
}

impl AsyncRead for SnapshotBytes {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            SnapshotBytes::Whole(c) => Pin::new(c).poll_read(cx, buf),
            SnapshotBytes::Skimmed(_) => {
                Poll::Ready(Err(io::Error::other("a skimmed snapshot is not read")))
            }
        }
    }
}

impl AsyncWrite for SnapshotBytes {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            SnapshotBytes::Whole(c) => Pin::new(c).poll_write(cx, buf),
            SnapshotBytes::Skimmed(s) => {
                s.write(buf);
                Poll::Ready(Ok(buf.len()))
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            SnapshotBytes::Whole(c) => Pin::new(c).poll_flush(cx),
            SnapshotBytes::Skimmed(_) => Poll::Ready(Ok(())),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            SnapshotBytes::Whole(c) => Pin::new(c).poll_shutdown(cx),
            SnapshotBytes::Skimmed(_) => Poll::Ready(Ok(())),
        }
    }
}

impl AsyncSeek for SnapshotBytes {
    fn start_seek(self: Pin<&mut Self>, to: SeekFrom) -> io::Result<()> {
        match (self.get_mut(), to) {
            (SnapshotBytes::Whole(c), to) => Pin::new(c).start_seek(to),
            (SnapshotBytes::Skimmed(s), SeekFrom::Start(to)) => {
                s.seek(to);
                Ok(())
            }
            (SnapshotBytes::Skimmed(_), _) => Err(io::Error::other(
                "a skimmed snapshot seeks from its start only",
            )),
        }
    }

    fn poll_complete(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        match self.get_mut() {
            SnapshotBytes::Whole(c) => Pin::new(c).poll_complete(cx),
            SnapshotBytes::Skimmed(s) => Poll::Ready(Ok(s.position())),
        }
    }
}

/// openraft's state machine: a [`State`] and the store its snapshots go to.
pub struct StateMachine<S> {
    store: Store,
    state: S,
    applied: Option<LogId<NodeId>>,
    membership: StoredMembership<NodeId, Member>,
    built: u64,
}

impl<S: State> StateMachine<S> {
    /// Starts from the store's snapshot, if it holds one, and otherwise from
    /// `state` as given. A stored state that does not decode is refused.
    pub fn new(store: Store, mut state: S) -> Result<Self, Error> {
        let (applied, membership) = match store.snapshot() {
            Some((meta, data)) => {
                state.install(&data, meta.last_log_id)?;
                (meta.last_log_id, meta.last_membership)
            }
            None => (None, StoredMembership::default()),
        };
        Ok(StateMachine {
            store,
            state,
            applied,
            membership,
            built: 0,
        })
    }
}

fn snapshot_error(verb: ErrorVerb, e: Error) -> StorageError<NodeId> {
    StorageIOError::new(ErrorSubject::Snapshot(None), verb, AnyError::new(&e)).into()
}

/// A consistent copy of the state at one applied entry, written to the
/// store off the state machine's task. Without `data` the snapshot is put
/// off: `meta` is the held one's, so openraft takes it for no newer
/// snapshot and purges nothing.
pub struct Builder {
    store: Store,
    meta: SnapshotMeta<NodeId, Member>,
    data: Option<Vec<u8>>,
}

impl RaftSnapshotBuilder<TypeConfig> for Builder {
    async fn build_snapshot(&mut self) -> Result<Snapshot<TypeConfig>, StorageError<NodeId>> {
        let data = self.data.take();
        if let Some(data) = &data {
            self.store
                .save_snapshot(&self.meta, data)
                .map_err(|e| snapshot_error(ErrorVerb::Write, e))?;
        }
        Ok(Snapshot {
            meta: self.meta.clone(),
            snapshot: Box::new(SnapshotBytes::Whole(Cursor::new(data.unwrap_or_default()))),
        })
    }
}

impl<S: State> RaftStateMachine<TypeConfig> for StateMachine<S> {
    type SnapshotBuilder = Builder;

    async fn applied_state(
        &mut self,
    ) -> Result<(Option<LogId<NodeId>>, StoredMembership<NodeId, Member>), StorageError<NodeId>>
    {
        Ok((self.applied, self.membership.clone()))
    }

    async fn apply<I>(&mut self, entries: I) -> Result<Vec<()>, StorageError<NodeId>>
    where
        I: IntoIterator<Item = Entry<TypeConfig>> + OptionalSend,
        I::IntoIter: OptionalSend,
    {
        let mut answers = Vec::new();
        for entry in entries {
            let applied = match &entry.payload {
                EntryPayload::Blank => self.state.apply(entry.log_id, None),
                EntryPayload::Normal(body) => self.state.apply(entry.log_id, Some(body)),
                EntryPayload::Membership(m) => {
                    self.membership = StoredMembership::new(Some(entry.log_id), m.clone());
                    self.state.apply(entry.log_id, None)
                }
            };
            if let Err(e) = applied {
                self.store.stop(e.exit_code(), &e);
                let subject = ErrorSubject::Apply(entry.log_id);
                return Err(
                    StorageIOError::new(subject, ErrorVerb::Write, AnyError::new(&e)).into(),
                );
            }
            // Only once the state holds it: whoever learns of a commit
            // from the observer finds it applied.
            self.store.committed(&entry);
            self.applied = Some(entry.log_id);
            answers.push(());
        }
        Ok(answers)
    }

    /// A snapshot of a state that is not sound is put off until the log
    /// used up its share of the store bound. It stays due, so the next
    /// entry stored asks for it again.
    async fn get_snapshot_builder(&mut self) -> Builder {
        if !self.state.sound() && !self.store.log_share_used() {
            return Builder {
                store: self.store.clone(),
                meta: self.store.snapshot().map(|s| s.0).unwrap_or_default(),
                data: None,
            };
        }
        self.built += 1;
        let id = match self.applied {
            Some(id) => format!("{}-{}-{}", id.leader_id, id.index, self.built),
            None => format!("none-{}", self.built),
        };
        Builder {
            store: self.store.clone(),
            meta: SnapshotMeta {
                last_log_id: self.applied,
                last_membership: self.membership.clone(),
                snapshot_id: id,
            },
            data: Some(self.state.encode()),
        }
    }

    async fn begin_receiving_snapshot(
        &mut self,
    ) -> Result<Box<SnapshotBytes>, StorageError<NodeId>> {
        Ok(Box::new(if S::KEEPS_SNAPSHOT {
            SnapshotBytes::Whole(Cursor::default())
        } else {
            SnapshotBytes::Skimmed(Skim::default())
        }))
    }

    /// Decodes the state before it writes anything, so a snapshot this
    /// build refuses leaves the store as it was, marked refused.
    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMeta<NodeId, Member>,
        snapshot: Box<SnapshotBytes>,
    ) -> Result<(), StorageError<NodeId>> {
        let decoded = snapshot.into_bytes().and_then(|data| {
            self.state.install(&data, meta.last_log_id)?;
            Ok(data)
        });
        let data = match decoded {
            Ok(data) => data,
            Err(e) => {
                self.store.stop(78, &e);
                return Err(snapshot_error(ErrorVerb::Read, e));
            }
        };
        let kept = if S::KEEPS_SNAPSHOT {
            data
        } else {
            self.state.encode()
        };
        self.store
            .save_snapshot(meta, &kept)
            .map_err(|e| snapshot_error(ErrorVerb::Write, e))?;
        self.applied = meta.last_log_id;
        self.membership = meta.last_membership.clone();
        if let Some(last) = meta.last_log_id {
            self.store.installed(last);
        }
        Ok(())
    }

    async fn get_current_snapshot(
        &mut self,
    ) -> Result<Option<Snapshot<TypeConfig>>, StorageError<NodeId>> {
        Ok(self.store.snapshot().map(|(meta, data)| Snapshot {
            meta,
            snapshot: Box::new(SnapshotBytes::Whole(Cursor::new(data))),
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;

    use openraft::{CommittedLeaderId, RaftSnapshotBuilder};

    use super::*;

    /// A state of the entries applied, encoded as their count.
    #[derive(Default)]
    struct Count(u64);

    impl State for Count {
        fn apply(&mut self, _: LogId<NodeId>, body: Option<&[u8]>) -> Result<(), Error> {
            match body {
                Some(b"stop") => Err(Error::Admission("stop".into())),
                Some(_) => {
                    self.0 += 1;
                    Ok(())
                }
                None => Ok(()),
            }
        }

        fn encode(&self) -> Vec<u8> {
            self.0.to_le_bytes().to_vec()
        }

        fn decode(&mut self, bytes: &[u8]) -> Result<(), Error> {
            let bytes = bytes
                .try_into()
                .map_err(|_| Error::StateUndecodable(format!("{} bytes", bytes.len())))?;
            self.0 = u64::from_le_bytes(bytes);
            Ok(())
        }
    }

    fn at(index: u64) -> LogId<NodeId> {
        LogId::new(CommittedLeaderId::new(1, 1), index)
    }

    fn meta(index: u64) -> SnapshotMeta<NodeId, Member> {
        SnapshotMeta {
            last_log_id: Some(at(index)),
            last_membership: Default::default(),
            snapshot_id: format!("at-{index}"),
        }
    }

    fn open(dir: &Path) -> Store {
        Store::open(dir, 1 << 20).unwrap()
    }

    fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let name = e.file_name().to_string_lossy().into_owned();
                (name, fs::read(e.path()).unwrap())
            })
            .collect()
    }

    // openraft builds a snapshot in a task of its own while the state
    // machine goes on, so an install can come between a build's start and
    // its end.
    #[tokio::test]
    async fn a_build_ending_after_an_install_keeps_the_install() {
        let dir = tempfile::tempdir().unwrap();
        let mut sm = StateMachine::new(open(dir.path()), Count::default()).unwrap();
        let entry = Entry::<TypeConfig> {
            log_id: at(1),
            payload: EntryPayload::Normal(b"a".to_vec()),
        };
        sm.apply([entry]).await.unwrap();
        let mut late = sm.get_snapshot_builder().await;

        let installed = Box::new(SnapshotBytes::Whole(Cursor::new(
            50u64.to_le_bytes().to_vec(),
        )));
        sm.install_snapshot(&meta(50), installed).await.unwrap();
        late.build_snapshot().await.unwrap();

        let current = sm.get_current_snapshot().await.unwrap().unwrap();
        assert_eq!(current.meta, meta(50));
        drop((sm, late));
        let mut sm = StateMachine::new(open(dir.path()), Count::default()).unwrap();
        assert_eq!(sm.applied_state().await.unwrap().0, Some(at(50)));
        assert_eq!(sm.state.0, 50);
    }

    // The contact core learns of an install only from the store's
    // observer: an install hands it the snapshot's last entry, a refused
    // one nothing.
    #[tokio::test]
    async fn an_install_hands_the_observer_its_last_entry() {
        use std::sync::{Arc, Mutex};

        use crate::store::Change;

        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path());
        let installed = Arc::new(Mutex::new(Vec::new()));
        store.observe({
            let installed = installed.clone();
            move |change| {
                if let Change::Installed(last) = change {
                    installed.lock().unwrap().push(last);
                }
            }
        });
        let mut sm = StateMachine::new(store, Count::default()).unwrap();
        let state = Box::new(SnapshotBytes::Whole(Cursor::new(
            50u64.to_le_bytes().to_vec(),
        )));
        sm.install_snapshot(&meta(50), state).await.unwrap();
        assert_eq!(*installed.lock().unwrap(), [at(50)]);

        let undecodable = Box::new(SnapshotBytes::Whole(Cursor::new(b"short".to_vec())));
        assert!(sm.install_snapshot(&meta(60), undecodable).await.is_err());
        assert_eq!(*installed.lock().unwrap(), [at(50)]);
    }

    // The log runs before the contact core follows it, so entries can
    // commit in between. The core still takes each once: the rank order,
    // the verdict and the commit index, and none stays unresolved.
    #[tokio::test]
    async fn a_core_that_follows_late_takes_what_was_applied_before() {
        use std::sync::{Arc, Mutex};

        use crate::baseline::Named;
        use crate::contact::{Contact, Timing};
        use crate::entry::Body;
        use crate::observe::Observed;
        use crate::report::Role;

        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path());
        let entry = |index, body| Entry::<TypeConfig> {
            log_id: at(index),
            payload: EntryPayload::Normal(
                crate::entry::Entry {
                    e_ns: 0,
                    floor_ns: 0,
                    body,
                }
                .encode()
                .unwrap(),
            ),
        };
        let named = Named {
            order: vec![2, 1],
            key: [0; 32],
            versions: Default::default(),
        };
        let baseline = entry(
            1,
            Body::Baseline {
                order: named.order.clone(),
                key: named.key,
                versions: named.versions,
                apply_ns: 100,
            },
        );
        let out = |index, out| entry(index, Body::ClockVerdict { voter: 2, out });
        let log = [baseline, out(2, true), out(3, false)];
        let mut sm = StateMachine::new(store.clone(), Count::default()).unwrap();
        store.keep(log.to_vec()).unwrap();
        sm.apply(log[..2].to_vec()).await.unwrap();

        let timing = Timing {
            w: 8,
            g: 6,
            d: 10,
            m: 0,
            cap: 80,
        };
        let mut contact = Contact::new(1, Role::Engine, timing);
        // The state it restored from holds the rank order already, beside
        // three earlier ones: told again, it pushes none of them out.
        let of = |at| Named {
            order: if at == 40 {
                vec![1, 2]
            } else {
                named.order.clone()
            },
            ..named.clone()
        };
        contact.restore(&Observed {
            baselines: [40, 60, 80, 100].map(|at| (at, of(at))).to_vec(),
            ..Default::default()
        });
        let contact = Arc::new(Mutex::new(contact));
        let seen = Arc::new(Mutex::new(Vec::new()));
        store.observe({
            let (contact, seen) = (contact.clone(), seen.clone());
            move |change| {
                if let crate::store::Change::Committed(e) = &change {
                    seen.lock().unwrap().push(e.log_id.index);
                }
                contact.lock().unwrap().follow(change, 200);
            }
        });
        {
            let c = contact.lock().unwrap();
            assert_eq!(c.last_committed(), Some(at(2)), "3 is not committed");
            assert_eq!((c.baseline(100), c.rank(100)), (Some(2), 1));
            assert_eq!(c.baseline(40), Some(1));
            assert!(!c.in_doubt(200, 200));
        }
        sm.apply([log[2].clone()]).await.unwrap();
        assert_eq!(contact.lock().unwrap().last_committed(), Some(at(3)));
        assert_eq!(*seen.lock().unwrap(), [1, 2, 3]);
    }

    // A snapshot installed before the core follows the log is told as an
    // install: its state holds what the log no longer shows.
    #[tokio::test]
    async fn a_late_observer_learns_of_an_earlier_install() {
        use std::sync::{Arc, Mutex};

        use crate::store::Change;

        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path());
        let mut sm = StateMachine::new(store.clone(), Count::default()).unwrap();
        let state = Cursor::new(50u64.to_le_bytes().to_vec());
        sm.install_snapshot(&meta(50), Box::new(SnapshotBytes::Whole(state)))
            .await
            .unwrap();
        let installed = Arc::new(Mutex::new(Vec::new()));
        store.observe({
            let installed = installed.clone();
            move |change| {
                if let Change::Installed(last) = change {
                    installed.lock().unwrap().push(last);
                }
            }
        });
        assert_eq!(*installed.lock().unwrap(), [at(50)]);
    }

    // The observer learns of a commit only once the state holds it: the
    // reducer, which reads the commit from the contact core, then finds
    // the entry's commands filed, and a decision already applied to the
    // commands it decides.
    #[tokio::test]
    async fn the_observer_learns_of_a_commit_after_the_state_applied_it() {
        use std::sync::{Arc, Mutex};

        use crate::entry::{Body, Verdict};
        use crate::store::Change;
        use crate::timeline::Commands;
        use crate::timeline::tests::{body, command, enabled};

        struct Shared(Arc<Mutex<Commands>>);
        impl State for Shared {
            fn apply(&mut self, log_id: LogId<NodeId>, b: Option<&[u8]>) -> Result<(), Error> {
                self.0.lock().unwrap().apply(log_id, b)
            }
            fn encode(&self) -> Vec<u8> {
                self.0.lock().unwrap().encode()
            }
            fn decode(&mut self, bytes: &[u8]) -> Result<(), Error> {
                self.0.lock().unwrap().decode(bytes)
            }
            fn install(&mut self, b: &[u8], last: Option<LogId<NodeId>>) -> Result<(), Error> {
                self.0.lock().unwrap().install(b, last)
            }
        }

        const S: u64 = 1_000_000_000;
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path());
        let commands = Arc::new(Mutex::new(enabled()));
        // What the timeline holds of entries 2 and 3 as each commit is told.
        let seen = Arc::new(Mutex::new(Vec::new()));
        store.observe({
            let (commands, seen) = (commands.clone(), seen.clone());
            move |change| {
                if let Change::Committed(e) = change {
                    let c = commands.lock().unwrap();
                    let of = |i| c.pending_of(i).map(|(s, _)| *s).collect::<Vec<_>>();
                    seen.lock().unwrap().push((e.log_id.index, of(2), of(3)));
                }
            }
        });
        let mut sm = StateMachine::new(store, Shared(commands.clone())).unwrap();
        let entry = |i, b: Vec<u8>| Entry::<TypeConfig> {
            log_id: at(i),
            payload: EntryPayload::Normal(b),
        };
        let cmds = body(Body::Commands(vec![command(1, None, 5 * S)]));
        let restamp = Verdict::Restamp {
            apply_ns: 9 * S,
            count: 1,
        };
        let decide = body(Body::Decide {
            index: 2,
            verdicts: vec![restamp],
        });
        sm.apply([entry(2, cmds), entry(3, decide)]).await.unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            [
                (2, vec![(5 * S, 2, 0)], vec![]),
                (3, vec![], vec![(9 * S, 3, 0)])
            ]
        );
        // The timeline keeps the index it applied last, an install's too.
        assert_eq!(commands.lock().unwrap().applied(), 3);
        let snapshot = commands.lock().unwrap().encode();
        let snapshot = Box::new(SnapshotBytes::Whole(Cursor::new(snapshot)));
        sm.install_snapshot(&meta(9), snapshot).await.unwrap();
        assert_eq!(commands.lock().unwrap().applied(), 9);
    }

    #[tokio::test]
    async fn an_entry_the_state_refuses_stops_the_log_with_its_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path());
        let mut sm = StateMachine::new(store.clone(), Count::default()).unwrap();
        let entry = |i, body: &[u8]| Entry::<TypeConfig> {
            log_id: at(i),
            payload: EntryPayload::Normal(body.to_vec()),
        };
        assert!(sm.apply([entry(1, b"a"), entry(2, b"stop")]).await.is_err());
        assert_eq!(store.exit_code(), Some(70));
        assert_eq!(sm.applied_state().await.unwrap().0, Some(at(1)));
    }

    #[test]
    fn a_stored_state_that_does_not_decode_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        open(dir.path()).save_snapshot(&meta(3), b"short").unwrap();
        let err = StateMachine::new(open(dir.path()), Count::default())
            .err()
            .unwrap();
        assert!(matches!(err, Error::StateUndecodable(_)), "{err:?}");
        assert_eq!(err.exit_code(), 78);
    }

    #[tokio::test]
    async fn a_refused_install_leaves_the_store_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path());
        store.save_snapshot(&meta(3), &3u64.to_le_bytes()).unwrap();
        let mut sm = StateMachine::new(store.clone(), Count::default()).unwrap();
        let before = files(dir.path());

        let undecodable = Box::new(SnapshotBytes::Whole(Cursor::new(b"short".to_vec())));
        assert!(sm.install_snapshot(&meta(9), undecodable).await.is_err());
        assert_eq!(store.exit_code(), Some(78));
        assert_eq!(files(dir.path()), before);
        assert_eq!(sm.applied_state().await.unwrap().0, Some(at(3)));
        assert_eq!(sm.state.0, 3);
    }

    // On receipt, a running replica's log refuses what its build cannot
    // read before any of it reaches the state: an entry that does not
    // decode, or one enabling a command digest the build lacks, stops the
    // log with exit 78 at the entry before it, naming the cause. The
    // timeline's tests refuse the same through `Commands` alone; these
    // run it through the `StateMachine` raft calls.
    #[tokio::test]
    async fn an_entry_the_build_cannot_read_stops_the_log_with_exit_78() {
        use crate::entry::Body;
        use crate::timeline::tests::{body, known};

        let enable = body(Body::EnableCommands(vec![("cut".into(), [1; 32])]));
        let lacking = body(Body::EnableCommands(vec![("cut".into(), [2; 32])]));
        for (refused, cause) in [
            (&b"short"[..], "log entry does not decode"),
            (&lacking, "a digest this build lacks"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = open(dir.path());
            let mut sm = StateMachine::new(store.clone(), known()).unwrap();
            let entry = |i, body: &[u8]| Entry::<TypeConfig> {
                log_id: at(i),
                payload: EntryPayload::Normal(body.to_vec()),
            };
            let refusal = sm.apply([entry(1, &enable), entry(2, refused)]).await;
            let e = refusal.unwrap_err().to_string();
            assert!(e.contains(cause), "{e}");
            let stopped = store.take_stopped().unwrap_err();
            assert_eq!(stopped.exit_code(), 78);
            assert!(stopped.to_string().contains(cause), "{stopped}");
            assert_eq!(sm.applied_state().await.unwrap().0, Some(at(1)));
        }
    }

    // A snapshot of another instance's config hash, one whose state does
    // not decode, and one enabling a command digest the build lacks are
    // each refused on install before anything is written, and the store
    // is marked refused, which stops the replica with exit 78. The error
    // names the cause.
    #[tokio::test]
    async fn a_snapshot_the_build_cannot_read_is_refused_on_install() {
        use crate::timeline::Commands;
        use crate::timeline::tests::{enabled, known};

        let other = Commands::new(
            BTreeMap::from([("cut".into(), [1; 32])]),
            [9; 32],
            Default::default(),
        );
        let lacks = || {
            Commands::new(
                BTreeMap::from([("cut".into(), [2; 32])]),
                [0; 32],
                Default::default(),
            )
        };
        let cases = [
            (known(), other.encode(), "another config hash"),
            (known(), b"short".to_vec(), "state does not decode"),
            (lacks(), enabled().encode(), "a digest this build lacks"),
        ];
        for (own, snapshot, cause) in cases {
            let dir = tempfile::tempdir().unwrap();
            let store = open(dir.path());
            let mut sm = StateMachine::new(store.clone(), own).unwrap();
            let before = files(dir.path());
            let bytes = Box::new(SnapshotBytes::Whole(Cursor::new(snapshot)));
            let refusal = sm.install_snapshot(&meta(9), bytes).await;
            let e = refusal.unwrap_err().to_string();
            assert!(e.contains(cause), "{e}");
            let stopped = store.take_stopped().unwrap_err();
            assert_eq!(stopped.exit_code(), 78);
            assert!(stopped.to_string().contains(cause), "{stopped}");
            assert_eq!(files(dir.path()), before);
        }
    }

    // A command held back past its apply point can still stand, and a
    // decision that did contradict the state leaves it apart: a snapshot of
    // either leads no log to the set's state, so none replaces the one held
    // until the log's share of the store bound is used up.
    #[tokio::test]
    async fn a_state_apart_from_the_log_is_not_snapshotted_until_the_log_is_full() {
        use crate::entry::{Body, Verdict, Void};
        use crate::timeline::tests::{at, body, command, enabled};
        const S: u64 = 1_000_000_000;
        let normal = |index: u64, bytes: Vec<u8>| Entry::<TypeConfig> {
            log_id: at(index),
            payload: EntryPayload::Normal(bytes),
        };
        let one = |id| body(Body::Commands(vec![command(id, None, S)]));
        let decide = |index, verdict| {
            let verdicts = vec![verdict];
            body(Body::Decide { index, verdicts })
        };
        let held_back = |c: &mut crate::timeline::Commands| {
            c.apply(at(2), Some(&one(1))).unwrap();
            c.advance(2 * S, |i| i == 2, |_| vec![]);
        };
        let mut held = enabled();
        held_back(&mut held);
        let mut settled = enabled();
        held_back(&mut settled);
        let void = decide(2, Verdict::Void(Void::Late));
        settled.apply(at(3), Some(&void)).unwrap();
        let mut diverged = enabled();
        held_back(&mut diverged);
        let stands = decide(2, Verdict::Stands);
        diverged.apply(at(3), Some(&stands)).unwrap();
        assert!(diverged.diverged());
        for (state, full, saved) in [
            (held, false, false),
            (settled, false, true),
            (diverged, false, false),
            (enabled(), true, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = open(dir.path());
            let mut sm = StateMachine::new(store.clone(), state).unwrap();
            if full {
                held_back(&mut sm.state);
                store.snapshot_every(1);
                store.keep(vec![normal(1, vec![0])]).unwrap();
            }
            sm.applied = Some(at(3));
            let built = sm.get_snapshot_builder().await.build_snapshot().await;
            assert_eq!(built.unwrap().meta.last_log_id.is_some(), saved);
            assert_eq!(store.snapshot_index(), saved.then_some(3));
        }
    }
}
