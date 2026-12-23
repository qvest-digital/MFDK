// Each test binary uses part of this module.
#![allow(dead_code)]

//! A state for tests: the bodies applied so far, and how often a snapshot
//! replaced them.

use std::sync::{Arc, Mutex, MutexGuard};

use mfdk_replica::state::State;
use mfdk_replica::store::{DEFAULT_MAX_STATE, Store, store_bound};
use mfdk_replica::{Error, NodeId};
use openraft::LogId;

#[derive(Clone, Default)]
pub struct Log(Arc<Mutex<Applied>>);

#[derive(Default)]
pub struct Applied {
    pub bodies: Vec<Vec<u8>>,
    pub decodes: usize,
}

impl Log {
    pub fn get(&self) -> MutexGuard<'_, Applied> {
        self.0.lock().unwrap()
    }

    pub fn bodies(&self) -> Vec<Vec<u8>> {
        self.get().bodies.clone()
    }
}

impl State for Log {
    fn apply(&mut self, _: LogId<NodeId>, body: Option<&[u8]>) -> Result<(), Error> {
        if let Some(body) = body {
            self.get().bodies.push(body.to_vec());
        }
        Ok(())
    }

    fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(&self.get().bodies).unwrap()
    }

    fn decode(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let bodies =
            postcard::from_bytes(bytes).map_err(|e| Error::StateUndecodable(e.to_string()))?;
        let mut applied = self.get();
        applied.bodies = bodies;
        applied.decodes += 1;
        Ok(())
    }
}

/// A state the test reads while a voter runs it.
pub struct Shared<S>(pub Arc<Mutex<S>>);

impl<S> Clone for Shared<S> {
    fn clone(&self) -> Self {
        Shared(self.0.clone())
    }
}

impl<S> Shared<S> {
    pub fn new(state: S) -> Self {
        Shared(Arc::new(Mutex::new(state)))
    }

    pub fn get(&self) -> MutexGuard<'_, S> {
        self.0.lock().unwrap()
    }
}

impl<S: State> State for Shared<S> {
    fn apply(&mut self, log_id: LogId<NodeId>, body: Option<&[u8]>) -> Result<(), Error> {
        self.get().apply(log_id, body)
    }

    fn encode(&self) -> Vec<u8> {
        self.get().encode()
    }

    fn decode(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.get().decode(bytes)
    }
}

/// The store in `dir`, once the last task of a voter stopped on it let go of
/// it.
pub fn reopened(dir: &std::path::Path) -> Store {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match Store::open(dir, store_bound(DEFAULT_MAX_STATE)) {
            Err(Error::StoreInUse) if std::time::Instant::now() < end => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            opened => return opened.unwrap(),
        }
    }
}
