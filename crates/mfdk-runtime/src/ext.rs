//! Runs the hooks of the extensions a function registers in `describe`,
//! one at a time, each phase over every extension in registration order
//! and `stop` in reverse, off the real-time threads, and each within its
//! deadline: past it the process exits 78. A start that fails stops the
//! extensions it provisioned.
//!
//! ```text
//! configure -> provision -> contribute -> start -> ... -> drain -> stop
//!                  |             |
//!                  |             +- the staging hook
//!                  +- Absent::MayAppear: exit 75, Absent::Unmet: exit 78
//! ```
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use mfdk_describe::describe::Extension;
use mfdk_describe::ext::{Absent, Hooks, Registry};
use mfdk_obs::log::{events, log};
use serde_json::json;

use crate::exit::{Exit, UNREACHABLE};

/// How long each hook may run.
#[derive(Debug, Clone, Copy)]
pub struct Deadlines {
    pub configure: Duration,
    pub provision: Duration,
    pub contribute: Duration,
    pub start: Duration,
    pub stop: Duration,
}

pub const DEADLINES: Deadlines = Deadlines {
    configure: Duration::from_secs(1),
    provision: Duration::from_secs(30),
    contribute: Duration::from_secs(1),
    start: Duration::from_secs(10),
    stop: Duration::from_secs(5),
};

/// The extensions past their `provision`, which `drain` and `stop` take.
pub struct Started {
    running: Vec<(String, &'static dyn Hooks)>,
    stop: Duration,
    /// One message for each extension drained, and when the budget ends.
    draining: Option<(Receiver<()>, Instant)>,
    /// The thread the drains run on.
    drainer: Option<thread::JoinHandle<()>>,
}

/// Runs `call` on a thread of its own, waiting at most `deadline`.
fn within<T: Send + 'static>(
    ext: &str,
    hook: &str,
    deadline: Duration,
    call: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Exit> {
    let (tx, rx) = sync_channel(1);
    thread::Builder::new()
        .name(format!("mfdk-ext-{hook}"))
        .spawn(move || {
            let _ = tx.send(call());
        })
        .map_err(|e| Exit::error(format!("extension {ext}: {hook}: {e}")))?;
    rx.recv_timeout(deadline).map_err(|e| match e {
        RecvTimeoutError::Timeout => Exit::refused(format!(
            "extension {ext}: {hook} ran past its deadline of {} ms",
            deadline.as_millis()
        )),
        RecvTimeoutError::Disconnected => Exit::error(format!("extension {ext}: {hook} panicked")),
    })
}

fn drain_failed(name: &str, why: &str) {
    log(
        events::EXTENSION_HOOK_DRAIN_FAILED,
        &format!("extension {name}: drain {why}"),
        json!({"extension": name, "reason": why}),
    );
}

/// Configures, provisions and starts each extension of `extensions` with
/// hooks, installing the staging hook one contributes. On an error, the
/// extensions provisioned so far are stopped as the result drops.
pub fn start(extensions: &[Extension], deadlines: &Deadlines) -> Result<Started, Exit> {
    let hooked: Vec<(String, &'static dyn Hooks)> = extensions
        .iter()
        .filter_map(|e| Some((e.name().to_owned(), e.hooks_of()?)))
        .collect();
    // Where an extension's own configuration comes from is not settled:
    // each one checks an empty section.
    for (name, h) in &hooked {
        let h = *h;
        within(name, "configure", deadlines.configure, move || {
            h.configure("{}")
        })?
        .map_err(|e| Exit::refused(format!("extension {name}: configure: {e}")))?;
    }
    let mut started = Started {
        running: Vec::with_capacity(hooked.len()),
        stop: deadlines.stop,
        draining: None,
        drainer: None,
    };
    for (name, h) in hooked {
        within(&name, "provision", deadlines.provision, move || {
            h.provision()
        })?
        .map_err(|a| match a {
            Absent::MayAppear(why) => {
                Exit::new(UNREACHABLE, format!("extension {name}: provision: {why}"))
            }
            Absent::Unmet(why) => Exit::refused(format!("extension {name}: provision: {why}")),
        })?;
        started.running.push((name, h));
    }
    let mut staging = None;
    for (name, h) in &started.running {
        let h = *h;
        let (alloc, refused) = within(name, "contribute", deadlines.contribute, move || {
            let mut r = Registry::default();
            h.contribute(&mut r);
            (r.staging_alloc(), r.refused().map(str::to_owned))
        })?;
        if let Some(why) = refused {
            return Err(Exit::refused(format!(
                "extension {name}: contribute: {why}"
            )));
        }
        if alloc.is_some() && staging.replace(name.clone()).is_some() {
            return Err(Exit::refused(format!(
                "extension {name}: contribute: a second staging allocation hook"
            )));
        }
        if let Some(alloc) = alloc
            && !mfdk_mxl::write::install_staging(alloc)
        {
            return Err(Exit::refused(format!(
                "extension {name}: contribute: the process has a staging allocation hook"
            )));
        }
    }
    for (name, h) in &started.running {
        let h = *h;
        within(name, "start", deadlines.start, move || h.start())?
            .map_err(|e| Exit::refused(format!("extension {name}: start: {e}")))?;
    }
    Ok(started)
}

impl Started {
    /// Drains the extensions in registration order, one at a time, on a
    /// thread beside the hand-over. Each gets what is left of `budget`, and
    /// `stop` waits for them until it ends. Once it has ended, the drains
    /// not yet called are skipped; one still running goes on.
    pub fn drain(&mut self, reason: &str, budget: Duration) {
        if self.running.is_empty() {
            return;
        }
        let until = Instant::now() + budget;
        let hooks: Vec<_> = self.running.iter().map(|(_, h)| *h).collect();
        let (done, drained) = channel();
        let reason = reason.to_owned();
        let spawned = thread::Builder::new()
            .name("mfdk-ext-drain".into())
            .spawn(move || {
                for h in hooks {
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    h.drain(&reason, left);
                    let _ = done.send(());
                }
            });
        match spawned {
            Ok(drainer) => {
                self.draining = Some((drained, until));
                self.drainer = Some(drainer);
            }
            Err(e) => {
                let why = format!("did not start: {e}");
                for (name, _) in &self.running {
                    drain_failed(name, &why);
                }
            }
        }
    }

    /// Waits for the drain until its budget ends, then stops every
    /// extension, the last registered first, and returns the first error.
    pub fn stop(&mut self) -> Result<(), Exit> {
        if let Some((drained, until)) = self.draining.take() {
            for (name, _) in &self.running {
                let left = until.saturating_duration_since(Instant::now());
                match drained.recv_timeout(left) {
                    Ok(()) => continue,
                    Err(RecvTimeoutError::Timeout) => drain_failed(name, "ran past its budget"),
                    Err(RecvTimeoutError::Disconnected) => drain_failed(name, "panicked"),
                }
                break;
            }
        }
        let mut first = None;
        while let Some((name, h)) = self.running.pop() {
            if let Err(e) = within(&name, "stop", self.stop, move || h.stop()) {
                log(
                    events::EXTENSION_HOOK_STOP_FAILED,
                    &e.message,
                    json!({"extension": name, "reason": e.message}),
                );
                first.get_or_insert(e);
            }
        }
        first.map_or(Ok(()), Err)
    }
}

/// A process that ends on an error still stops its extensions.
impl Drop for Started {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::logged::logged;
    use mfdk_describe::ext::{Staging, StagingAlloc};
    use std::sync::Mutex;

    /// What a hook does when it runs.
    #[derive(Clone, Copy, PartialEq)]
    enum Act<'a> {
        Ok,
        Hang(&'a str),
        Absent(&'static str, bool),
        Stage,
        SlowDrain,
        HoldDrain,
    }

    /// Lets a `HoldDrain` drain return.
    static RELEASE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    struct Rec {
        tag: &'static str,
        log: &'static Mutex<Vec<String>>,
        act: Act<'static>,
    }

    struct Zeroed;

    impl StagingAlloc for Zeroed {
        fn alloc(&self, len: usize) -> Option<Staging> {
            Some(Box::new(vec![0u8; len]))
        }
    }

    impl Rec {
        fn note(&self, hook: &str) {
            self.log
                .lock()
                .unwrap()
                .push(format!("{}:{hook}", self.tag));
            if self.act == Act::Hang(hook) {
                thread::sleep(Duration::from_secs(5));
            }
        }
    }

    impl Hooks for Rec {
        fn configure(&self, _: &str) -> Result<(), String> {
            self.note("configure");
            Ok(())
        }
        fn provision(&self) -> Result<(), Absent> {
            self.note("provision");
            match self.act {
                Act::Absent(why, true) => Err(Absent::MayAppear(why.into())),
                Act::Absent(why, false) => Err(Absent::Unmet(why.into())),
                _ => Ok(()),
            }
        }
        fn contribute(&self, r: &mut Registry) {
            self.note("contribute");
            if self.act == Act::Stage {
                r.staging(&Zeroed);
            }
        }
        fn start(&self) -> Result<(), String> {
            self.note("start");
            Ok(())
        }
        fn drain(&self, _: &str, _: Duration) {
            self.note("drain");
            if self.act == Act::SlowDrain {
                thread::sleep(Duration::from_millis(100));
            }
            while self.act == Act::HoldDrain && !RELEASE.load(std::sync::atomic::Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(1));
            }
            self.log
                .lock()
                .unwrap()
                .push(format!("{}:drained", self.tag));
        }
        fn stop(&self) {
            self.note("stop");
        }
    }

    const SHORT: Deadlines = Deadlines {
        configure: Duration::from_millis(500),
        provision: Duration::from_millis(500),
        contribute: Duration::from_millis(500),
        start: Duration::from_millis(500),
        stop: Duration::from_millis(500),
    };

    fn ext(name: &str, hooks: &'static Rec) -> Extension {
        Extension::new(name).hooks(hooks)
    }

    // Each phase runs over every extension in registration order, stop in
    // reverse; an extension without hooks only declares.
    #[test]
    fn hooks_run_in_order_and_stop_in_reverse() {
        static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
        static A: Rec = Rec {
            tag: "a",
            log: &LOG,
            act: Act::Ok,
        };
        static B: Rec = Rec {
            tag: "b",
            log: &LOG,
            act: Act::Ok,
        };
        let exts = [ext("a", &A), Extension::new("plain"), ext("b", &B)];
        let mut started = start(&exts, &SHORT).unwrap();
        started.stop().unwrap();
        let log = LOG.lock().unwrap().clone();
        let want = [
            "a:configure",
            "b:configure",
            "a:provision",
            "b:provision",
            "a:contribute",
            "b:contribute",
            "a:start",
            "b:start",
            "b:stop",
            "a:stop",
        ];
        assert_eq!(log, want);
    }

    // A hook past its deadline ends the start with exit 78 naming it, and
    // the extensions already provisioned are stopped as the start drops:
    // b, whose start hung, but not a, whose provision did.
    #[test]
    fn a_hook_past_its_deadline_exits_78() {
        static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
        static A: Rec = Rec {
            tag: "a",
            log: &LOG,
            act: Act::Hang("provision"),
        };
        let e = start(&[ext("a", &A)], &SHORT).err().unwrap();
        assert_eq!(e.code, 78);
        assert_eq!(
            e.message,
            "extension a: provision ran past its deadline of 500 ms"
        );
        static B: Rec = Rec {
            tag: "b",
            log: &LOG,
            act: Act::Hang("start"),
        };
        let e = start(&[ext("b", &B)], &SHORT).err().unwrap();
        assert_eq!(e.code, 78);
        assert!(e.message.contains("start ran past"), "{}", e.message);
        let log = LOG.lock().unwrap().clone();
        assert!(log.contains(&"b:stop".into()), "{log:?}");
        assert!(!log.contains(&"a:stop".into()), "{log:?}");
    }

    // A start that fails at the second extension stops the first, which
    // holds what it provisioned, so a restart finds the device free.
    #[test]
    fn a_failed_start_stops_what_it_provisioned() {
        static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
        static A: Rec = Rec {
            tag: "a",
            log: &LOG,
            act: Act::Ok,
        };
        static B: Rec = Rec {
            tag: "b",
            log: &LOG,
            act: Act::Absent("no link", false),
        };
        let e = start(&[ext("a", &A), ext("b", &B)], &SHORT).err().unwrap();
        assert_eq!(e.message, "extension b: provision: no link");
        let log = LOG.lock().unwrap().clone();
        let want = [
            "a:configure",
            "b:configure",
            "a:provision",
            "b:provision",
            "a:stop",
        ];
        assert_eq!(log, want);
    }

    // The extensions drain one at a time in registration order, and stop
    // waits for the last drain: no hook of one extension overlaps another.
    #[test]
    fn drains_run_one_at_a_time_and_end_before_stop() {
        static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
        static A: Rec = Rec {
            tag: "a",
            log: &LOG,
            act: Act::SlowDrain,
        };
        static B: Rec = Rec {
            tag: "b",
            log: &LOG,
            act: Act::SlowDrain,
        };
        let mut started = start(&[ext("a", &A), ext("b", &B)], &SHORT).unwrap();
        started.drain("signal", Duration::from_secs(60));
        started.stop().unwrap();
        let log = LOG.lock().unwrap().clone();
        let tail = [
            "a:drain",
            "a:drained",
            "b:drain",
            "b:drained",
            "b:stop",
            "a:stop",
        ];
        assert_eq!(log[log.len() - tail.len()..], tail, "{log:?}");
    }

    // A drain past the budget holds stop up only until the budget ends;
    // then every extension stops, the hung one included.
    #[test]
    fn stop_follows_a_drain_past_its_budget() {
        if let Some(log) = logged("ext::tests::stop_follows_a_drain_past_its_budget") {
            let reason = "ran past its budget";
            let msg = format!("extension a: drain {reason}");
            let failed = json!({"msg": msg, "extension": "a", "reason": reason});
            assert_eq!(log.of("extension_hook.drain_failed"), [failed]);
            return;
        }
        static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
        static A: Rec = Rec {
            tag: "a",
            log: &LOG,
            act: Act::Hang("drain"),
        };
        static B: Rec = Rec {
            tag: "b",
            log: &LOG,
            act: Act::Ok,
        };
        let mut started = start(&[ext("a", &A), ext("b", &B)], &SHORT).unwrap();
        started.drain("signal", Duration::from_millis(200));
        started.stop().unwrap();
        let log = LOG.lock().unwrap().clone();
        assert_eq!(log[log.len() - 3..], ["a:drain", "b:stop", "a:stop"]);
    }

    // Once the budget has ended, the drains not yet called are skipped:
    // b's drain is never called, even after a's returns.
    #[test]
    fn no_drain_is_called_after_the_budget_ends() {
        static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
        static A: Rec = Rec {
            tag: "a",
            log: &LOG,
            act: Act::HoldDrain,
        };
        static B: Rec = Rec {
            tag: "b",
            log: &LOG,
            act: Act::Ok,
        };
        let mut started = start(&[ext("a", &A), ext("b", &B)], &SHORT).unwrap();
        started.drain("signal", Duration::from_millis(200));
        started.stop().unwrap();
        RELEASE.store(true, std::sync::atomic::Ordering::SeqCst);
        started.drainer.take().unwrap().join().unwrap();
        let log = LOG.lock().unwrap().clone();
        assert_eq!(
            log[log.len() - 4..],
            ["a:drain", "b:stop", "a:stop", "a:drained"]
        );
    }

    // A stop past its deadline is the error stop returns, after every
    // other extension has stopped too.
    #[test]
    fn every_extension_stops_after_a_stop_fails() {
        if let Some(log) = logged("ext::tests::every_extension_stops_after_a_stop_fails") {
            let reason = "extension b: stop ran past its deadline of 500 ms";
            let failed = json!({"msg": reason, "extension": "b", "reason": reason});
            assert_eq!(log.of("extension_hook.stop_failed"), [failed]);
            return;
        }
        static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
        static A: Rec = Rec {
            tag: "a",
            log: &LOG,
            act: Act::Ok,
        };
        static B: Rec = Rec {
            tag: "b",
            log: &LOG,
            act: Act::Hang("stop"),
        };
        let mut started = start(&[ext("a", &A), ext("b", &B)], &SHORT).unwrap();
        let e = started.stop().err().unwrap();
        assert_eq!(
            (e.code, e.message.as_str()),
            (78, "extension b: stop ran past its deadline of 500 ms")
        );
        let log = LOG.lock().unwrap().clone();
        assert_eq!(log[log.len() - 2..], ["b:stop", "a:stop"]);
    }

    // A device that may still appear exits 75, so the process restarts; a
    // declaration the node cannot meet exits 78. Neither starts.
    #[test]
    fn an_absent_device_exits_75_or_78() {
        static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
        static LATER: Rec = Rec {
            tag: "l",
            log: &LOG,
            act: Act::Absent("no gpu yet", true),
        };
        static NEVER: Rec = Rec {
            tag: "n",
            log: &LOG,
            act: Act::Absent("no gpu", false),
        };
        let e = start(&[ext("gpu", &LATER)], &SHORT).err().unwrap();
        assert_eq!(
            (e.code, e.message.as_str()),
            (75, "extension gpu: provision: no gpu yet")
        );
        let e = start(&[ext("gpu", &NEVER)], &SHORT).err().unwrap();
        assert_eq!(
            (e.code, e.message.as_str()),
            (78, "extension gpu: provision: no gpu")
        );
        assert!(!LOG.lock().unwrap().iter().any(|l| l.ends_with(":start")));
    }

    // The first staging hook is installed for the process's writers; a
    // second extension contributing one is refused.
    #[test]
    fn one_staging_hook_per_process() {
        static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
        static A: Rec = Rec {
            tag: "a",
            log: &LOG,
            act: Act::Stage,
        };
        static B: Rec = Rec {
            tag: "b",
            log: &LOG,
            act: Act::Stage,
        };
        let e = start(&[ext("a", &A), ext("b", &B)], &SHORT).err().unwrap();
        assert_eq!(e.code, 78);
        assert_eq!(
            e.message,
            "extension b: contribute: a second staging allocation hook"
        );
        assert!(!mfdk_mxl::write::install_staging(&Zeroed));
        let e = start(&[ext("b", &B)], &SHORT).err().unwrap();
        assert_eq!(
            e.message,
            "extension b: contribute: the process has a staging allocation hook"
        );
    }
}
