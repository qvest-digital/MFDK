//! openraft's state machine over a [`State`]: applies committed entries in
//! log order, and builds, keeps and installs snapshots in the [`Store`].

use std::io::Cursor;

use openraft::storage::{RaftStateMachine, Snapshot};
use openraft::{
    AnyError, BasicNode, Entry, EntryPayload, ErrorSubject, ErrorVerb, LogId, OptionalSend,
    RaftSnapshotBuilder, SnapshotMeta, StorageError, StorageIOError, StoredMembership,
};

use crate::store::Store;
use crate::{Error, NodeId, TypeConfig};

/// The replicated state above the log.
pub trait State: Send + Sync + 'static {
    /// Applies one committed entry: its body, or `None` for an entry
    /// openraft writes itself, a blank one or a membership change. Entries
    /// come in log order. An error stops the log; the replica then exits
    /// with the error's code, which [`Store::exit_code`] holds.
    fn apply(&mut self, log_id: LogId<NodeId>, body: Option<&[u8]>) -> Result<(), Error>;
    /// Encodes the state for a snapshot.
    fn encode(&self) -> Vec<u8>;
    /// Replaces the state with the one `bytes` encodes.
    fn decode(&mut self, bytes: &[u8]) -> Result<(), Error>;
}

/// openraft's state machine: a [`State`] and the store its snapshots go to.
pub struct StateMachine<S> {
    store: Store,
    state: S,
    applied: Option<LogId<NodeId>>,
    membership: StoredMembership<NodeId, BasicNode>,
    built: u64,
}

impl<S: State> StateMachine<S> {
    /// Starts from the store's snapshot, if it holds one, and otherwise from
    /// `state` as given. A stored state that does not decode is refused.
    pub fn new(store: Store, mut state: S) -> Result<Self, Error> {
        let (applied, membership) = match store.snapshot() {
            Some((meta, data)) => {
                state.decode(&data)?;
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
/// store off the state machine's task.
pub struct Builder {
    store: Store,
    meta: SnapshotMeta<NodeId, BasicNode>,
    data: Vec<u8>,
}

impl RaftSnapshotBuilder<TypeConfig> for Builder {
    async fn build_snapshot(&mut self) -> Result<Snapshot<TypeConfig>, StorageError<NodeId>> {
        self.store
            .save_snapshot(&self.meta, &self.data)
            .map_err(|e| snapshot_error(ErrorVerb::Write, e))?;
        Ok(Snapshot {
            meta: self.meta.clone(),
            snapshot: Box::new(Cursor::new(std::mem::take(&mut self.data))),
        })
    }
}

impl<S: State> RaftStateMachine<TypeConfig> for StateMachine<S> {
    type SnapshotBuilder = Builder;

    async fn applied_state(
        &mut self,
    ) -> Result<(Option<LogId<NodeId>>, StoredMembership<NodeId, BasicNode>), StorageError<NodeId>>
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
            self.store.committed(&entry);
            let applied = match entry.payload {
                EntryPayload::Blank => self.state.apply(entry.log_id, None),
                EntryPayload::Normal(body) => self.state.apply(entry.log_id, Some(&body)),
                EntryPayload::Membership(m) => {
                    self.membership = StoredMembership::new(Some(entry.log_id), m);
                    self.state.apply(entry.log_id, None)
                }
            };
            if let Err(e) = applied {
                self.store.stop(&e);
                let subject = ErrorSubject::Apply(entry.log_id);
                return Err(
                    StorageIOError::new(subject, ErrorVerb::Write, AnyError::new(&e)).into(),
                );
            }
            self.applied = Some(entry.log_id);
            answers.push(());
        }
        Ok(answers)
    }

    async fn get_snapshot_builder(&mut self) -> Builder {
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
            data: self.state.encode(),
        }
    }

    async fn begin_receiving_snapshot(
        &mut self,
    ) -> Result<Box<Cursor<Vec<u8>>>, StorageError<NodeId>> {
        Ok(Box::new(Cursor::new(Vec::new())))
    }

    /// Decodes the state before it writes anything, so a snapshot this
    /// build refuses leaves the store as it was, marked refused.
    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMeta<NodeId, BasicNode>,
        snapshot: Box<Cursor<Vec<u8>>>,
    ) -> Result<(), StorageError<NodeId>> {
        let data = snapshot.into_inner();
        if let Err(e) = self.state.decode(&data) {
            self.store.refuse();
            return Err(snapshot_error(ErrorVerb::Read, e));
        }
        self.store
            .save_snapshot(meta, &data)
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
            snapshot: Box::new(Cursor::new(data)),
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

    fn meta(index: u64) -> SnapshotMeta<NodeId, BasicNode> {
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

        let installed = Box::new(Cursor::new(50u64.to_le_bytes().to_vec()));
        sm.install_snapshot(&meta(50), installed).await.unwrap();
        late.build_snapshot().await.unwrap();

        let current = sm.get_current_snapshot().await.unwrap().unwrap();
        assert_eq!(current.meta, meta(50));
        drop(sm);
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
        let state = Box::new(Cursor::new(50u64.to_le_bytes().to_vec()));
        sm.install_snapshot(&meta(50), state).await.unwrap();
        assert_eq!(*installed.lock().unwrap(), [at(50)]);

        let undecodable = Box::new(Cursor::new(b"short".to_vec()));
        assert!(sm.install_snapshot(&meta(60), undecodable).await.is_err());
        assert_eq!(*installed.lock().unwrap(), [at(50)]);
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

        let undecodable = Box::new(Cursor::new(b"short".to_vec()));
        assert!(sm.install_snapshot(&meta(9), undecodable).await.is_err());
        assert!(store.is_refused());
        assert_eq!(files(dir.path()), before);
        assert_eq!(sm.applied_state().await.unwrap().0, Some(at(3)));
        assert_eq!(sm.state.0, 3);
    }
}
