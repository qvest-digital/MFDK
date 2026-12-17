//! openraft's own test suite for log and state machine stores, run against
//! the voter's store.

mod common;

use mfdk_replica::state::StateMachine;
use mfdk_replica::store::{DEFAULT_MAX_STATE, Store, store_bound};
use mfdk_replica::{NodeId, TypeConfig};
use openraft::StorageError;
use openraft::testing::{StoreBuilder, Suite};
use tempfile::TempDir;

use common::Log;

struct Fresh;

impl StoreBuilder<TypeConfig, Store, StateMachine<Log>, TempDir> for Fresh {
    async fn build(&self) -> Result<(TempDir, Store, StateMachine<Log>), StorageError<NodeId>> {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), store_bound(DEFAULT_MAX_STATE)).unwrap();
        let state = StateMachine::new(store.clone(), Log::default()).unwrap();
        Ok((dir, store, state))
    }
}

#[test]
fn the_store_meets_openraft_s_contract() {
    Suite::test_all(Fresh).unwrap();
}
