//! A class-3 donor's copy of its signal state, the core it hands a
//! joiner: the tick thread copies the state's raw field bytes
//! ([`Snapshot`]) between two ticks into a buffer allocated and touched at
//! start, and the control side encodes and sends the core from it.
//!
//! ```text
//! control                                   tick thread
//!   request(horizon): the buffer ------->    at the boundary after tick k0,
//!                                            once tick k0 + 1 starts at or
//!                                            after the horizon: copies the
//!                                            state into the buffer
//!            <------- (k0, next, the bytes or too large), the buffer
//!   copied(): encodes the core from the
//!   buffer; the buffer waits for the next
//!   request
//! ```
//!
//! The buffer travels with the request and the answer, so one core is
//! copied at a time and neither ring of one value ever fills. The tick
//! thread never waits: without a request it may take, [`Copier::copy`]
//! returns at once. The copy's time is bounded by admission
//! (`mfdk_describe::descriptor::Admission::check_copy`), so it makes no
//! tick late.

use std::hint::black_box;
use std::mem;

use mfdk_describe::signal::{self, Snapshot, TooLarge};

use crate::fault::page_size;
use crate::ring::{Consumer, Producer, ring};

/// The buffer, for a copy whose next tick starts at or after `horizon`,
/// TAI ns.
struct Request {
    horizon: u64,
    buf: Box<[u8]>,
}

/// A copy after tick `k0`, whose successor starts at `next`, and the
/// buffer it was made in.
struct Answer {
    k0: u64,
    next: u64,
    copied: Result<usize, TooLarge>,
    buf: Box<[u8]>,
}

/// The control side's end: it asks for copies and encodes them.
pub struct Donor {
    requests: Producer<Request>,
    answers: Consumer<Answer>,
    /// The buffer while no request is out.
    buf: Option<Box<[u8]>>,
}

/// The tick thread's end.
pub struct Copier {
    requests: Consumer<Request>,
    answers: Producer<Answer>,
    /// A request whose horizon no tick boundary has reached yet.
    held: Option<Request>,
}

/// A copy the tick thread made: the signal state after tick `k0`, for a
/// joiner to replay from tick `k0 + 1`, which starts at `next`, TAI ns.
#[derive(Debug, PartialEq, Eq)]
pub struct Copied<'a> {
    pub k0: u64,
    pub next: u64,
    pub bytes: &'a [u8],
}

/// The two ends, with a buffer of `max_bytes`, the component's declared
/// `state.signalMaxBytes`, allocated and every page of it written once.
/// Made at start before the process locks its memory, so the copy takes
/// no page fault on the tick thread.
pub fn donor(max_bytes: usize) -> (Donor, Copier) {
    let mut buf = vec![0u8; max_bytes].into_boxed_slice();
    // Zeroed memory may be mapped without a page behind it; a write
    // through a pointer the compiler cannot see into gives every page
    // one. The buffer need not start on a page: a byte every page from
    // its first, and its last byte, reach every page it spans.
    let last = max_bytes.checked_sub(1);
    for at in (0..max_bytes).step_by(page_size()).chain(last) {
        *black_box(&mut buf[at]) = 0;
    }
    let (requests_tx, requests_rx) = ring(1);
    let (answers_tx, answers_rx) = ring(1);
    let donor = Donor {
        requests: requests_tx,
        answers: answers_rx,
        buf: Some(buf),
    };
    let copier = Copier {
        requests: requests_rx,
        answers: answers_tx,
        held: None,
    };
    (donor, copier)
}

impl Donor {
    /// Asks the tick thread to copy its state at the first tick boundary
    /// whose next tick starts at or after `horizon`, TAI ns. False while a
    /// copy is out: a donor copies one core at a time.
    pub fn request(&mut self, horizon: u64) -> bool {
        let Some(buf) = self.buf.take() else {
            return false;
        };
        if let Err(back) = self.requests.push(Request { horizon, buf }) {
            // Never: the request ring is empty while the buffer is here.
            self.buf = Some(back.buf);
            return false;
        }
        true
    }

    /// The copy asked for, once the tick thread made it, or a state larger
    /// than the buffer, with the bytes its copy needs. The bytes stay
    /// borrowed from the buffer until the next request: the caller encodes
    /// the core from them off RT.
    pub fn copied(&mut self) -> Option<Result<Copied<'_>, TooLarge>> {
        let answer = self.answers.pop()?;
        let buf = self.buf.insert(answer.buf);
        Some(answer.copied.map(|len| Copied {
            k0: answer.k0,
            next: answer.next,
            bytes: &buf[..len],
        }))
    }
}

impl Copier {
    /// At the boundary after tick `k0`, before tick `k0 + 1`, which starts
    /// at `next`, TAI ns: copies `state` when a request is out whose
    /// horizon `next` reaches, and says whether it did. Never waits, and
    /// allocates and frees nothing. A state larger than the buffer is not
    /// copied; the answer says how large it is.
    pub fn copy<S: Snapshot + ?Sized>(&mut self, k0: u64, next: u64, state: &S) -> bool {
        if self.held.is_none() {
            self.held = self.requests.pop();
        }
        let Some(mut request) = self.held.take_if(|r| next >= r.horizon) else {
            return false;
        };
        let copied = signal::copy(state, &mut request.buf);
        let answer = Answer {
            k0,
            next,
            copied,
            buf: request.buf,
        };
        if let Err(answer) = self.answers.push(answer) {
            // Never: one request is out at a time and takes one answer.
            // Forgotten, since dropping it would free on this thread.
            mem::forget(answer);
        }
        true
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    // A copy waits for the first boundary whose next tick reaches the
    // request's horizon, and the buffer comes back for the next request.
    #[test]
    fn the_tick_thread_copies_at_the_first_boundary_the_horizon_admits() {
        let (mut donor, mut copier) = donor(24);
        let state = vec![7u8, 8, 9];
        assert!(!copier.copy(0, 20, &state), "nothing asked");
        assert!(donor.copied().is_none());
        assert!(donor.request(40));
        assert!(!donor.request(40), "one copy at a time");
        assert!(!copier.copy(0, 20, &state));
        assert!(donor.copied().is_none());
        assert!(copier.copy(1, 40, &state));
        let mut core = [3u64.to_ne_bytes(), 3u64.to_ne_bytes()].concat();
        core.extend([7, 8, 9]);
        let copied = donor.copied().unwrap().unwrap();
        assert_eq!((copied.k0, copied.next, copied.bytes), (1, 40, &core[..]));
        assert!(donor.copied().is_none(), "taken once");
        assert!(donor.request(0));
        assert!(copier.copy(5, 120, &state));
        assert_eq!(donor.copied().unwrap().unwrap().k0, 5);
    }

    // A state larger than the declared bound is not copied, and the
    // control side learns how large it is.
    #[test]
    fn a_state_larger_than_the_buffer_is_refused_with_its_size() {
        let (mut donor, mut copier) = donor(8);
        assert!(donor.request(0));
        assert!(copier.copy(0, 1, &[1u32, 2, 3]));
        assert_eq!(donor.copied(), Some(Err(TooLarge { bytes: 12 })));
        assert!(donor.request(0), "the buffer came back");
    }
}
