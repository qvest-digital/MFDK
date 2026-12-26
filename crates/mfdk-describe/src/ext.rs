//! The extension seam: the hooks of a runtime extension registered in
//! `describe`, and what it contributes. The runtime calls the hooks off
//! every real-time thread, one at a time, in this order, each within its
//! deadline. Each call may run on a different thread. A hook and any
//! thread it starts keep SIGTERM, SIGINT and SIGHUP blocked, which the
//! runtime waits for itself.
//!
//! ```text
//! configure(section)   validates, no side effects     each extension
//! provision()          allocates, opens devices        in registration
//! contribute(registry) family names, staging hook     order
//! start()              before readiness
//!   ... ticks ...
//! drain(reason, budget) inside the hand-over, in turn  within one budget
//! stop()               in reverse registration order,
//!                      also after a start that fails
//! ```
use std::ops::DerefMut;
use std::time::Duration;

/// A device or resource missing when an extension provisions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Absent {
    /// It may appear later, such as a device a node still brings up: the
    /// process exits 75 and is restarted.
    MayAppear(String),
    /// The declaration cannot be met on this node: the process exits 78.
    /// There is no fallback to another path.
    Unmet(String),
}

/// The hooks of a runtime extension. Each one has a default that does
/// nothing.
pub trait Hooks: Sync {
    /// Checks the extension's configuration section, a JSON object,
    /// changing nothing.
    fn configure(&self, section: &str) -> Result<(), String> {
        let _ = section;
        Ok(())
    }

    /// Allocates, opens devices and starts the extension's own threads,
    /// before the runtime starts any real-time thread.
    fn provision(&self) -> Result<(), Absent> {
        Ok(())
    }

    /// Registers the extension's contributions.
    fn contribute(&self, registry: &mut Registry) {
        let _ = registry;
    }

    /// Runs before the process reports ready.
    fn start(&self) -> Result<(), String> {
        Ok(())
    }

    /// Runs inside the hand-over, within `budget`.
    fn drain(&self, reason: &str, budget: Duration) {
        let _ = (reason, budget);
    }

    /// Runs last, in reverse registration order.
    fn stop(&self) {}
}

/// One staging buffer: host memory a tick of a domain deeper than one
/// renders into before the runtime copies it into the flow.
pub type Staging = Box<dyn DerefMut<Target = [u8]> + Send>;

/// The staging-pool allocation hook, such as one returning pinned host
/// memory a device copies into.
pub trait StagingAlloc: Sync {
    /// `len` zeroed bytes, or `None` when the memory cannot be had.
    fn alloc(&self, len: usize) -> Option<Staging>;
}

/// What an extension contributes, collected by `contribute`.
#[derive(Default)]
pub struct Registry {
    staging: Option<&'static dyn StagingAlloc>,
    refused: Option<String>,
}

impl Registry {
    /// Installs the staging-pool allocation hook. A process has one.
    pub fn staging(&mut self, alloc: &'static dyn StagingAlloc) {
        if self.staging.replace(alloc).is_some() {
            self.refused
                .get_or_insert("a second staging allocation hook".into());
        }
    }

    /// The staging allocation hook, if one was installed.
    pub fn staging_alloc(&self) -> Option<&'static dyn StagingAlloc> {
        self.staging
    }

    /// Why the contributions are refused, if they are.
    pub fn refused(&self) -> Option<&str> {
        self.refused.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Zeroed;

    impl StagingAlloc for Zeroed {
        fn alloc(&self, len: usize) -> Option<Staging> {
            Some(Box::new(vec![0; len]))
        }
    }

    #[test]
    fn a_registry_takes_one_staging_hook() {
        let mut r = Registry::default();
        r.staging(&Zeroed);
        assert!(r.staging_alloc().is_some());
        assert_eq!(r.refused(), None);
        let mut two = Registry::default();
        two.staging(&Zeroed);
        two.staging(&Zeroed);
        assert_eq!(two.refused(), Some("a second staging allocation hook"));
    }
}
