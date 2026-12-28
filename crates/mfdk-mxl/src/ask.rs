//! Asks a mount for flows by name.
//!
//! A mount may bring a flow to this node only once a process here looks it
//! up by name, and may hold that lookup for seconds until the flow is
//! there. A directory listing asks for nothing, so a reader that only lists
//! waits forever for such a flow. A mount may also list a flow it brings no
//! data for until a process here opens its ring, so a lookup that finds the
//! flow opens that too.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{Builder, JoinHandle};
use std::time::{Duration, Instant};

/// How long after one lookup of a flow started the next may start.
pub const AGAIN: Duration = Duration::from_secs(5);

/// The lookups of flows a listing does not name, or whose head stands
/// still, each on a thread of its own: at most one per flow at a time, and
/// one per [`AGAIN`]. Whoever asks never waits for one, and finds the flow in
/// a later listing or its head moving.
pub struct Asker {
    lookup: Arc<dyn Fn(&Path) + Send + Sync>,
    asked: BTreeMap<PathBuf, (Instant, JoinHandle<()>)>,
}

impl Default for Asker {
    fn default() -> Self {
        Asker::new(open_ring)
    }
}

/// Looks up the definition `file` of a flow and, where it is there, opens
/// the flow's ring as a reader does: the channels, or the first grain.
fn open_ring(file: &Path) {
    if let (Ok(_), Some(flow)) = (fs::metadata(file), file.parent()) {
        let _ =
            File::open(flow.join("channels")).or_else(|_| File::open(flow.join("grains/data.0")));
    }
}

impl Asker {
    /// Asks by `lookup`, which gets the path of the flow's definition.
    pub fn new(lookup: impl Fn(&Path) + Send + Sync + 'static) -> Self {
        Asker {
            lookup: Arc::new(lookup),
            asked: BTreeMap::new(),
        }
    }

    /// Asks for the flow kept in the directory `flow`, as
    /// [`Domain::flow_path`](crate::domain::Domain::flow_path) names it,
    /// unless that was done within [`AGAIN`] or a lookup of it still waits.
    /// The lookup inherits the caller's scheduling, so a real-time thread
    /// does not ask. A thread the system refuses is tried at the next call.
    pub fn ask(&mut self, flow: PathBuf) {
        self.asked
            .retain(|_, (at, lookup)| at.elapsed() < AGAIN || !lookup.is_finished());
        if self.asked.contains_key(&flow) {
            return;
        }
        let (lookup, file) = (Arc::clone(&self.lookup), flow.join("flow_def.json"));
        // Not joined: it may wait in the kernel past the process's stop.
        let thread = Builder::new()
            .name("flow-lookup".into())
            .spawn(move || lookup(&file));
        if let Ok(thread) = thread {
            self.asked.insert(flow, (Instant::now(), thread));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    // A pipe in place of the ring opens for writing without waiting only
    // while a reader has it open, or waits to: a lookup that does not open
    // the ring leaves the test waiting until its deadline.
    #[test]
    fn a_lookup_opens_the_ring_of_a_flow_that_is_there() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::OpenOptionsExt;
        for (i, ring) in ["channels", "grains/data.0"].into_iter().enumerate() {
            let name = format!("mfdk-ask-{}-{i}", std::process::id());
            let flow = std::env::temp_dir().join(name);
            fs::create_dir_all(flow.join("grains")).unwrap();
            fs::write(flow.join("flow_def.json"), "{}").unwrap();
            let pipe = flow.join(ring);
            let path = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
            // SAFETY: `path` is a string that ends in NUL.
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
            let mut asker = Asker::default();
            asker.ask(flow.clone());
            let mut write = fs::OpenOptions::new();
            write.write(true).custom_flags(libc::O_NONBLOCK);
            let deadline = Instant::now() + Duration::from_secs(20);
            let opened = loop {
                if write.open(&pipe).is_ok() {
                    break true;
                }
                if Instant::now() >= deadline {
                    break false;
                }
                std::thread::sleep(Duration::from_millis(1));
            };
            fs::remove_dir_all(&flow).unwrap();
            assert!(opened, "{ring} was not opened");
        }
    }

    // A lookup a mount holds neither holds the caller nor another flow's,
    // and no second one of the same flow starts beside it.
    #[test]
    fn a_held_lookup_holds_neither_the_caller_nor_another_flow() {
        let (held, hold) = mpsc::channel::<()>();
        let hold = std::sync::Mutex::new(hold);
        let (tx, asked) = mpsc::channel();
        let mut asker = Asker::new(move |file| {
            tx.send(file.to_owned()).unwrap();
            if file.starts_with("/d/a.mxl-flow") {
                let _ = hold.lock().unwrap().recv();
            }
        });
        let wait = Duration::from_secs(20);
        asker.ask("/d/a.mxl-flow".into());
        let first = asked.recv_timeout(wait).unwrap();
        assert_eq!(first, Path::new("/d/a.mxl-flow/flow_def.json"));
        let past = Instant::now().checked_sub(AGAIN).unwrap();
        asker.asked.values_mut().for_each(|(at, _)| *at = past);
        asker.ask("/d/a.mxl-flow".into());
        asker.ask("/d/b.mxl-flow".into());
        let second = asked.recv_timeout(wait).unwrap();
        assert_eq!(second, Path::new("/d/b.mxl-flow/flow_def.json"));
        // Once it ended it is asked for again, and not before AGAIN.
        drop(held);
        let deadline = Instant::now() + wait;
        while !asker.asked.values().all(|(_, thread)| thread.is_finished()) {
            assert!(Instant::now() < deadline, "the lookup did not end");
            std::thread::sleep(Duration::from_millis(1));
        }
        asker.ask("/d/b.mxl-flow".into());
        asker.ask("/d/a.mxl-flow".into());
        let third = asked.recv_timeout(wait).unwrap();
        assert_eq!(third, Path::new("/d/a.mxl-flow/flow_def.json"));
        drop(asker);
        assert!(asked.recv_timeout(wait).is_err(), "asked within AGAIN");
    }
}
