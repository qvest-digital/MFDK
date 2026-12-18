//! A class-3 replica's side of a join off the tick thread: the donor's
//! answers to core requests (`docs/concepts/joins.md`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use mfdk_replica::join::{Core, CoreRefused};
use mfdk_replica::net::CoreCall;
use mfdk_rt::donor::Donor;

use crate::exit::{self, Exit};
use tokio::sync::mpsc::Receiver;
use tokio::sync::mpsc::error::TryRecvError;

/// How often the donor looks for a request, and for the tick thread's
/// copy while one is out.
const POLL: Duration = Duration::from_millis(1);

/// Answers the core requests `calls` brings, one at a time, until `stop`:
/// refused as not built while `built` is false, else with the copy the
/// tick thread makes through `donor` at the first tick boundary the
/// request's horizon admits, encoded under `compute_version`, or refused
/// as too large for a state above the declared size. A copy asked for is
/// taken even when its joiner gave up, so the buffer is back for the next
/// request.
pub fn donate(
    calls: &mut Receiver<CoreCall>,
    donor: &mut Donor,
    compute_version: u32,
    built: &AtomicBool,
    stop: &AtomicBool,
) {
    while !stop.load(Ordering::Acquire) {
        let call = match calls.try_recv() {
            Ok(call) => call,
            Err(TryRecvError::Empty) => {
                thread::sleep(POLL);
                continue;
            }
            Err(TryRecvError::Disconnected) => return,
        };
        if !built.load(Ordering::Acquire) {
            let _ = call.answer.send(Err(CoreRefused::NotBuilt));
            continue;
        }
        // The last call's copy was taken before it was answered, so the
        // buffer is back. A donor that finds it out broke that invariant:
        // its thread ends with exit 70, which the process ends with.
        if !donor.request(call.request.horizon) {
            let broken = Exit::new(exit::INVARIANT, "a donor copies one core at a time");
            std::panic::panic_any(broken);
        }
        let answer = loop {
            if stop.load(Ordering::Acquire) {
                return;
            }
            if let Some(copied) = donor.copied() {
                break match copied {
                    Ok(c) => Ok(Core {
                        k0: c.k0,
                        next: c.next,
                        compute_version,
                        bytes: c.bytes.to_vec(),
                    }),
                    Err(e) => Err(CoreRefused::TooLarge { bytes: e.bytes }),
                };
            }
            thread::sleep(POLL);
        };
        let _ = call.answer.send(answer);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use mfdk_replica::join::CoreRequest;
    use mfdk_rt::donor::{Copier, donor};
    use tokio::sync::{mpsc, oneshot};

    use super::*;

    /// A donor thread over `max` bytes, `built` or not, with the tick
    /// thread's end of its copies.
    fn running(max: usize, built: bool, test: impl FnOnce(&mpsc::Sender<CoreCall>, &mut Copier)) {
        let (mut d, mut copier) = donor(max);
        let (cores, mut calls) = mpsc::channel(1);
        let (built, stop) = (AtomicBool::new(built), AtomicBool::new(false));
        thread::scope(|s| {
            s.spawn(|| donate(&mut calls, &mut d, 7, &built, &stop));
            // Set on the way out, also of a failed test, so the scope ends.
            let _stop = Stopping(&stop);
            test(&cores, &mut copier);
        });
    }

    struct Stopping<'a>(&'a AtomicBool);

    impl Drop for Stopping<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    /// Asks for a core with the horizon of tick `k0 + 1`'s start, 10 ns a
    /// tick, and runs the boundary after tick `k0`, copying `state`, until
    /// the answer comes.
    fn ask(
        cores: &mpsc::Sender<CoreCall>,
        copier: &mut Copier,
        k0: u64,
        state: &Vec<u32>,
    ) -> Result<Core, CoreRefused> {
        let next = (k0 + 1) * 10;
        let (answer, mut rx) = oneshot::channel();
        let request = CoreRequest { horizon: next };
        cores.blocking_send(CoreCall { request, answer }).unwrap();
        let stuck = Instant::now() + Duration::from_secs(30);
        loop {
            assert!(Instant::now() < stuck, "no answer");
            copier.copy(k0, next, state);
            match rx.try_recv() {
                Ok(answer) => return answer,
                Err(oneshot::error::TryRecvError::Empty) => thread::sleep(POLL),
                Err(e) => panic!("{e}"),
            }
        }
    }

    // The core is the tick thread's copy at the boundary the request
    // admits, under the donor's compute version; the next request is
    // answered again, on the same buffer.
    #[test]
    fn a_core_is_the_copy_at_the_requested_horizon() {
        running(64, true, |cores, copier| {
            let state = vec![3, 1, 4];
            let core = ask(cores, copier, 2, &state).unwrap();
            assert_eq!((core.k0, core.next, core.compute_version), (2, 30, 7));
            let mut restored: Vec<u32> = Vec::new();
            mfdk_describe::signal::restore(&mut restored, &core.bytes).unwrap();
            assert_eq!(restored, state);
            assert!(ask(cores, copier, 0, &state).is_ok());
        });
    }

    // A donor copies one core at a time, and the last call's copy was
    // taken before it was answered. A donor that finds its buffer out on a
    // request broke that invariant, and its thread ends with exit 70.
    #[test]
    fn a_donor_whose_buffer_is_out_ends_with_exit_70() {
        let (mut d, _copier) = donor(64);
        assert!(d.request(10));
        let (cores, mut calls) = mpsc::channel(1);
        let (built, stop) = (AtomicBool::new(true), AtomicBool::new(false));
        let (answer, _answered) = oneshot::channel();
        let request = CoreRequest { horizon: 10 };
        cores.blocking_send(CoreCall { request, answer }).unwrap();
        let ended = thread::scope(|s| {
            let h = s.spawn(|| donate(&mut calls, &mut d, 7, &built, &stop));
            // The deadline only ends a stuck test.
            let deadline = Instant::now() + Duration::from_secs(30);
            while !h.is_finished() && Instant::now() < deadline {
                thread::sleep(POLL);
            }
            stop.store(true, Ordering::Release);
            h.join()
        });
        let exit = ended.unwrap_err().downcast::<Exit>().unwrap();
        assert_eq!(exit.code, exit::INVARIANT);
    }

    // A replica whose state is not the set's has no core to give.
    #[test]
    fn a_replica_not_built_refuses() {
        running(64, false, |cores, copier| {
            let refused = ask(cores, copier, 0, &vec![1]);
            assert!(matches!(refused, Err(CoreRefused::NotBuilt)), "{refused:?}");
        });
    }

    // A state above the declared size is refused with its size, and the
    // donor answers the next request.
    #[test]
    fn a_state_above_the_declared_size_is_refused_as_too_large() {
        running(32, true, |cores, copier| {
            let large = vec![0u32; 64];
            let refused = ask(cores, copier, 0, &large);
            assert!(matches!(refused, Err(CoreRefused::TooLarge { bytes }) if bytes > 32));
            let again = ask(cores, copier, 0, &vec![1]);
            assert!(again.is_ok(), "{again:?}");
        });
    }
}
