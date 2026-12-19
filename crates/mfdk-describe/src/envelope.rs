//! The event envelope: the events of one tick in one data grain.
//!
//! A replicated event output writes one data grain per tick, empty when the
//! tick has no events, so the merge compares and selects it like any data
//! grain. Little-endian layout:
//!
//! ```text
//! 0      4       5        6       8
//! +------+-------+--------+-------+--------+---------+--------+-----
//! | MFEV | ver 1 | 0      | count | len 0  | event 0 | len 1  | ...  zeros
//! +------+-------+--------+-------+--------+---------+--------+-----
//!   magic          reserved  u16     u16      len 0 bytes
//! ```
//!
//! An envelope of `capacity` events of at most `maxEventBytes` takes
//! [`ENVELOPE_HEADER_BYTES`] + capacity x ([`EVENT_HEADER_BYTES`] +
//! maxEventBytes) bytes; the descriptor refuses an event output where that
//! exceeds its `maxBytes`. Neither side allocates.

use std::fmt;

pub use crate::describe::{ENVELOPE_HEADER_BYTES, EVENT_HEADER_BYTES};

const MAGIC: &[u8; 4] = b"MFEV";
const VERSION: u8 = 1;
const HEADER: usize = ENVELOPE_HEADER_BYTES as usize;
const EVENT_HEADER: usize = EVENT_HEADER_BYTES as usize;

/// Why bytes are not an envelope, or why an event does not fit one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvelopeError {
    /// The grain does not start with the envelope's magic, or carries a
    /// version this build does not read.
    NotAnEnvelope,
    /// An event runs past the end of the grain.
    Truncated { event: u16 },
    /// The envelope holds `capacity` events already.
    Full,
    /// The event is longer than the output's `maxEventBytes`.
    TooLong { len: usize, max: usize },
}

impl fmt::Display for EnvelopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EnvelopeError::NotAnEnvelope => write!(f, "not an event envelope"),
            EnvelopeError::Truncated { event } => write!(f, "event {event} runs past the grain"),
            EnvelopeError::Full => write!(f, "the envelope is full"),
            EnvelopeError::TooLong { len, max } => {
                write!(f, "an event of {len} bytes exceeds {max}")
            }
        }
    }
}

impl std::error::Error for EnvelopeError {}

/// The events of one envelope, checked whole when it is read.
#[derive(Debug, Clone, Copy)]
pub struct Envelope<'a> {
    count: u16,
    body: &'a [u8],
}

impl<'a> Envelope<'a> {
    /// Reads the envelope at the start of `grain`.
    pub fn read(grain: &'a [u8]) -> Result<Self, EnvelopeError> {
        if grain.len() < HEADER || &grain[..4] != MAGIC || grain[4] != VERSION {
            return Err(EnvelopeError::NotAnEnvelope);
        }
        let count = u16::from_le_bytes([grain[6], grain[7]]);
        let mut at = HEADER;
        for event in 0..count {
            let len = grain
                .get(at..at + EVENT_HEADER)
                .map(|b| usize::from(u16::from_le_bytes([b[0], b[1]])))
                .ok_or(EnvelopeError::Truncated { event })?;
            at += EVENT_HEADER + len;
            if at > grain.len() {
                return Err(EnvelopeError::Truncated { event });
            }
        }
        Ok(Envelope {
            count,
            body: &grain[HEADER..at],
        })
    }

    pub fn len(&self) -> usize {
        usize::from(self.count)
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Each event's payload bytes, in the order they were pushed.
    pub fn events(&self) -> impl Iterator<Item = &'a [u8]> + 'a {
        let mut rest = self.body;
        (0..self.count).map(move |_| {
            let len = usize::from(u16::from_le_bytes([rest[0], rest[1]]));
            let event = &rest[EVENT_HEADER..EVENT_HEADER + len];
            rest = &rest[EVENT_HEADER + len..];
            event
        })
    }
}

/// Writes the events of one tick into an output grain. Starting one writes
/// an empty envelope, so a tick without events still carries one.
#[derive(Debug)]
pub struct EnvelopeWriter<'a> {
    grain: &'a mut [u8],
    at: usize,
    count: u16,
    capacity: u16,
    max_event_bytes: usize,
}

impl<'a> EnvelopeWriter<'a> {
    /// Starts an envelope in `grain`, which the runtime has zeroed, for an
    /// output declared with `capacity` events of at most `max_event_bytes`.
    ///
    /// Panics if `grain` is shorter than that envelope; the descriptor
    /// refuses an output whose envelope exceeds its `maxBytes`.
    ///
    /// ```
    /// use mfdk_describe::envelope::{Envelope, EnvelopeWriter};
    /// let mut grain = [0u8; 64];
    /// let mut tally = EnvelopeWriter::start(&mut grain, 4, 8);
    /// tally.push(b"cam 1").unwrap();
    /// let events: Vec<&[u8]> = Envelope::read(&grain).unwrap().events().collect();
    /// assert_eq!(events, [b"cam 1"]);
    /// ```
    pub fn start(grain: &'a mut [u8], capacity: u16, max_event_bytes: u16) -> Self {
        let max_event_bytes = usize::from(max_event_bytes);
        let bytes = usize::from(capacity)
            .checked_mul(EVENT_HEADER + max_event_bytes)
            .and_then(|events| events.checked_add(HEADER));
        assert!(
            bytes.is_some_and(|bytes| bytes <= grain.len()),
            "the grain holds no envelope of {capacity} events of {max_event_bytes} bytes"
        );
        grain[..4].copy_from_slice(MAGIC);
        grain[4] = VERSION;
        grain[5] = 0;
        grain[6..8].copy_from_slice(&0u16.to_le_bytes());
        EnvelopeWriter {
            grain,
            at: HEADER,
            count: 0,
            capacity,
            max_event_bytes,
        }
    }

    /// A writer of no grain, which refuses every event as full.
    pub(crate) fn none() -> EnvelopeWriter<'static> {
        EnvelopeWriter {
            grain: &mut [],
            at: HEADER,
            count: 0,
            capacity: 0,
            max_event_bytes: 0,
        }
    }

    /// Appends one event.
    pub fn push(&mut self, event: &[u8]) -> Result<(), EnvelopeError> {
        if self.count == self.capacity {
            return Err(EnvelopeError::Full);
        }
        if event.len() > self.max_event_bytes {
            return Err(EnvelopeError::TooLong {
                len: event.len(),
                max: self.max_event_bytes,
            });
        }
        let len = event.len() as u16;
        self.grain[self.at..self.at + EVENT_HEADER].copy_from_slice(&len.to_le_bytes());
        self.at += EVENT_HEADER;
        self.grain[self.at..self.at + event.len()].copy_from_slice(event);
        self.at += event.len();
        self.count += 1;
        self.grain[6..8].copy_from_slice(&self.count.to_le_bytes());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_round_trip_in_order() {
        let mut grain = [0u8; 4096];
        let mut w = EnvelopeWriter::start(&mut grain, 3, 16);
        w.push(b"one").unwrap();
        w.push(b"").unwrap();
        w.push(&[7; 16]).unwrap();
        let e = Envelope::read(&grain).unwrap();
        assert_eq!(e.len(), 3);
        let events: Vec<&[u8]> = e.events().collect();
        assert_eq!(events, [&b"one"[..], &b""[..], &[7; 16][..]]);
    }

    #[test]
    fn the_layout_is_the_published_one() {
        let mut grain = [0u8; 16];
        let mut w = EnvelopeWriter::start(&mut grain, 1, 6);
        w.push(&[0xaa, 0xbb]).unwrap();
        assert_eq!(
            grain,
            [
                b'M', b'F', b'E', b'V', 1, 0, 1, 0, 2, 0, 0xaa, 0xbb, 0, 0, 0, 0
            ]
        );
    }

    #[test]
    fn a_started_envelope_without_events_is_an_empty_envelope() {
        let mut grain = [0u8; 8];
        EnvelopeWriter::start(&mut grain, 0, 0);
        let e = Envelope::read(&grain).unwrap();
        assert!(e.is_empty());
        assert_eq!(e.events().count(), 0);
    }

    #[test]
    fn a_zeroed_grain_and_another_version_are_not_envelopes() {
        assert_eq!(
            Envelope::read(&[0; 4096]).unwrap_err(),
            EnvelopeError::NotAnEnvelope
        );
        let mut grain = [0u8; 8];
        EnvelopeWriter::start(&mut grain, 0, 0);
        grain[4] = 2;
        assert_eq!(
            Envelope::read(&grain).unwrap_err(),
            EnvelopeError::NotAnEnvelope
        );
        assert_eq!(
            Envelope::read(b"MFEV").unwrap_err(),
            EnvelopeError::NotAnEnvelope
        );
    }

    #[test]
    fn an_event_past_the_grain_is_refused_on_read() {
        let mut grain = [0u8; 32];
        let mut w = EnvelopeWriter::start(&mut grain, 2, 10);
        w.push(&[1; 10]).unwrap();
        // The count claims a second event the bytes do not hold.
        grain[6] = 2;
        grain[20..22].copy_from_slice(&100u16.to_le_bytes());
        assert_eq!(
            Envelope::read(&grain).unwrap_err(),
            EnvelopeError::Truncated { event: 1 }
        );
        assert_eq!(
            Envelope::read(&grain[..9]).unwrap_err(),
            EnvelopeError::Truncated { event: 0 }
        );
    }

    #[test]
    fn capacity_and_event_length_bound_a_writer() {
        let mut grain = [0u8; 4096];
        let mut w = EnvelopeWriter::start(&mut grain, 1, 4);
        assert_eq!(
            w.push(b"12345").unwrap_err(),
            EnvelopeError::TooLong { len: 5, max: 4 }
        );
        w.push(b"1234").unwrap();
        assert_eq!(w.push(b"").unwrap_err(), EnvelopeError::Full);
    }

    #[test]
    #[should_panic(expected = "holds no envelope")]
    fn a_grain_shorter_than_the_declared_envelope_panics() {
        // 8 + 2 x (2 + 10) = 32.
        let mut grain = [0u8; 31];
        EnvelopeWriter::start(&mut grain, 2, 10);
    }

    #[test]
    fn the_largest_declared_envelope_fills_a_grain_exactly() {
        // 8 + 64 x (2 + 61) = 4040; 8 + 1 x (2 + 4086) = 4096.
        let mut grain = [0u8; 4096];
        let mut w = EnvelopeWriter::start(&mut grain, 1, 4086);
        w.push(&[9; 4086]).unwrap();
        let events: Vec<&[u8]> = Envelope::read(&grain).unwrap().events().collect();
        assert_eq!(events, [&[9; 4086][..]]);
    }
}
