// Each test binary uses part of this module.
#![allow(dead_code)]

//! A state for tests: the bodies applied so far, and how often a snapshot
//! replaced them.

use std::sync::{Arc, Mutex, MutexGuard};

use mfdk_replica::state::State;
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
