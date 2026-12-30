//! The thread that writes a singleton's journal, so that no tick waits for
//! the disk.
//!
//! ```text
//! API -> calls -> journal thread            reducer thread, each tick
//!                   write + fdatasync
//!                   received ------------->  stamp, apply to the timeline
//!                   write + fdatasync  <---  the entry and its answers
//!        answer <-  answer
//! ```
//!
//! What waits while the disk syncs goes into the next frame together, so a
//! burst costs one sync.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;

use mfdk_obs::log::{self, events};
use mfdk_replica::entry::{Envelope, Stamp};
use mfdk_replica::journal::{Journal, Record};
use mfdk_replica::leader::Forward;
use mfdk_replica::net::CommandCall;
use mfdk_rt::fault;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::exit::Exit;

/// Where a command's stamp or refusal goes, and which.
pub(crate) type Answer = (
    oneshot::Sender<Result<Stamp, Forward>>,
    Result<Stamp, Forward>,
);

/// A command that is on disk under `number`.
pub(crate) struct Received {
    pub number: u64,
    pub envelope: Envelope,
    /// Its caller; none for one replayed from the journal.
    pub caller: Option<oneshot::Sender<Result<Stamp, Forward>>>,
}

enum Job {
    Write(Vec<Record>, Vec<Answer>),
    Compact(Vec<u8>, Option<u64>),
    ClearFault,
    /// The leader takes turns from now on, so commands are taken.
    Open,
}

/// The reducer thread's end. Dropped, it waits until all it handed over is
/// written.
pub(crate) struct Writer {
    jobs: Option<mpsc::UnboundedSender<Job>>,
    received: std::sync::mpsc::Receiver<Received>,
    due: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<(), Exit>>>,
}

impl Writer {
    /// Writes `journal` from now on: the commands of `calls`, and what the
    /// reducer thread hands over. `replayed` holds the commands the journal
    /// held without a stamp, `applied` is kept at the last entry on disk,
    /// and `record` is the fault record [`Writer::clear_fault`] empties.
    pub fn start(
        journal: Journal,
        replayed: Vec<Received>,
        calls: mpsc::Receiver<CommandCall>,
        applied: Arc<AtomicU64>,
        record: &'static fault::Record,
    ) -> Result<Writer, Exit> {
        let failed = |e| Exit::error(format!("journal thread: {e}"));
        let runtime = (tokio::runtime::Builder::new_current_thread().build()).map_err(failed)?;
        let (jobs, taken) = mpsc::unbounded_channel();
        let (to, received) = std::sync::mpsc::channel();
        for command in replayed {
            let _ = to.send(command);
        }
        let due = Arc::new(AtomicBool::new(false));
        let write = Write {
            journal,
            to,
            applied,
            due: due.clone(),
            record,
        };
        let thread = std::thread::Builder::new()
            .name("journal".into())
            .spawn(move || runtime.block_on(write.run(taken, calls)))
            .map_err(failed)?;
        Ok(Writer {
            jobs: Some(jobs),
            received,
            due,
            thread: Some(thread),
        })
    }

    /// The exit of a write that failed.
    pub fn check(&mut self) -> Result<(), Exit> {
        match self.thread.take_if(|t| t.is_finished()) {
            Some(ended) => {
                (ended.join()).unwrap_or_else(|_| Err(Exit::error("the journal thread panicked")))
            }
            None => Ok(()),
        }
    }

    /// The next command that is on disk.
    pub fn received(&self) -> Option<Received> {
        self.received.try_recv().ok()
    }

    /// Writes `records` as one, then gives `answers`.
    pub fn write(&self, records: Vec<Record>, answers: Vec<Answer>) {
        self.send(Job::Write(records, answers));
    }

    /// Whether a compaction is due, said once for each.
    pub fn due(&self) -> bool {
        self.due.swap(false, Ordering::AcqRel)
    }

    /// [`Journal::compact`], `state` being the one after the last entry
    /// handed over.
    pub fn compact(&self, state: Vec<u8>, keep: Option<u64>) {
        self.send(Job::Compact(state, keep));
    }

    /// Empties the fault record once what was handed over before, a verdict
    /// on that fault among it, is on disk.
    pub fn clear_fault(&self) {
        self.send(Job::ClearFault);
    }

    /// Takes commands from now on. One that came before waits off the disk,
    /// so a start that ends before its first turn leaves none behind.
    pub fn open(&self) {
        self.send(Job::Open);
    }

    /// A job a failed thread does not take is lost: the next
    /// [`Writer::check`] ends the process.
    fn send(&self, job: Job) {
        let _ = self.jobs.as_ref().map(|jobs| jobs.send(job));
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.jobs = None;
        let _ = self.thread.take().map(JoinHandle::join);
    }
}

/// What the journal thread owns.
struct Write {
    journal: Journal,
    to: std::sync::mpsc::Sender<Received>,
    applied: Arc<AtomicU64>,
    due: Arc<AtomicBool>,
    record: &'static fault::Record,
}

impl Write {
    async fn run(
        mut self,
        mut jobs: mpsc::UnboundedReceiver<Job>,
        mut calls: mpsc::Receiver<CommandCall>,
    ) -> Result<(), Exit> {
        let (mut asked, mut open) = (false, false);
        loop {
            let (mut job, mut arrived) = (None, Vec::new());
            tokio::select! {
                biased;
                next = jobs.recv() => match next {
                    // What has no stamp by now gets none from a later start,
                    // which could be hours away.
                    None => {
                        let settled = Record::Settled(self.journal.received());
                        return (self.journal.write(&[settled]))
                            .map_err(|e| Exit::error(format!("journal append: {e}")));
                    }
                    some => job = some,
                },
                Some(call) = calls.recv(), if open => arrived.push(call),
            }
            let (mut records, mut answers) = (Vec::new(), Vec::new());
            while let Some(Job::Write(more, theirs)) = job {
                records.extend(more);
                answers.extend(theirs);
                job = jobs.try_recv().ok();
            }
            if open {
                arrived.extend(std::iter::from_fn(|| calls.try_recv().ok()));
            }
            let first = self.journal.received() + 1;
            records.extend((first..).zip(&arrived).map(|(number, call)| {
                let envelope = postcard::to_stdvec(&call.envelope).expect("an envelope encodes");
                Record::Command { number, envelope }
            }));
            if !records.is_empty() {
                (self.journal.write(&records))
                    .map_err(|e| Exit::error(format!("journal append: {e}")))?;
                self.applied.store(self.journal.last(), Ordering::Relaxed);
            }
            for (caller, answer) in answers {
                let _ = caller.send(answer);
            }
            for (number, call) in (first..).zip(arrived) {
                let _ = self.to.send(Received {
                    number,
                    envelope: call.envelope,
                    caller: Some(call.answer),
                });
            }
            match job {
                Some(Job::Compact(state, keep)) => {
                    (self.journal.compact(&state, keep))
                        .map_err(|e| Exit::error(format!("journal compact: {e}")))?;
                    asked = false;
                }
                Some(Job::ClearFault) => {
                    if let Err(e) = self.record.clear() {
                        log::log(
                            events::FAULT_RECORD_NOT_CLEARED,
                            &format!("fault record not cleared: {e}"),
                            Value::Null,
                        );
                    }
                }
                Some(Job::Open) => open = true,
                _ => {}
            }
            if self.journal.due() && !asked {
                asked = true;
                self.due.store(true, Ordering::Release);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::logged::logged;
    use serde_json::json;

    // A fault record that cannot be emptied, as a device cannot, is told,
    // and the journal goes on.
    #[test]
    fn a_fault_record_not_cleared_is_told() {
        if let Some(log) = logged("writer::tests::a_fault_record_not_cleared_is_told") {
            let msg = "fault record not cleared: Invalid argument (os error 22)";
            assert_eq!(log.of("fault.record_not_cleared"), [json!({"msg": msg})]);
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (journal, _) = Journal::open(dir.path()).unwrap();
        let (device, _) = fault::Record::open(std::path::Path::new("/dev/null")).unwrap();
        let (_calls, calls) = mpsc::channel(1);
        let record = Box::leak(Box::new(device));
        let writer = Writer::start(journal, vec![], calls, Arc::default(), record).unwrap();
        writer.clear_fault();
        drop(writer);
    }
}
