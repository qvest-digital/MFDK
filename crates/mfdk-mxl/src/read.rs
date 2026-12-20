//! Readers of input flows by index, never "latest", and never blocking.
//!
//! A read first polls the flow's head, a copy of its shared runtime header,
//! and calls libmxl for the payload only once the head has reached the
//! index: a libmxl read that answers TOO_EARLY runs a validity probe that
//! allocates and calls `stat()`. A TOO_EARLY after a positive poll, a head
//! that moved backwards, is a failed read without a retry. A grain the
//! head has reached but whose slices are not yet complete is read again
//! until the tick is due.
//!
//! A view borrows the reader, but its bytes are its index's only until a
//! writer opens the slot for a later index, `grainCount` grains on, or
//! writes the same ring positions, a ring on: it is read within its tick.

use mfdk_time::rtsan;
use std::ops::Range;
use std::ptr;

use mfdk_time::{IndexMath, Rate};
use mxl_sys::{
    MXL_ERR_FLOW_INVALID, MXL_ERR_OUT_OF_RANGE_TOO_EARLY, MXL_ERR_OUT_OF_RANGE_TOO_LATE,
    MXL_GRAIN_FLAG_INVALID, MXL_STATUS_OK, mxlFlowConfigInfo, mxlFlowReader, mxlFlowRuntimeInfo,
    mxlGrainInfo, mxlStatus, mxlWrappedMultiBufferSlice,
};

use crate::domain::Domain;
use crate::flow::Format;

/// Why a read of an index failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The head has not reached the index. Polling goes on until the tick
    /// is due; at the due time it is [`Failure::Late`].
    TooEarly,
    /// The head had not reached the index when the tick was due.
    Late,
    /// libmxl answered TOO_EARLY after the head had reached the index.
    HeadBackwards,
    /// The index has aged out of the ring.
    TooLate,
    /// The slot holds another index.
    Stale { found: u64 },
    /// The grain is flagged INVALID: an upstream withhold or the merge's
    /// placeholder.
    Invalid,
    /// Fewer valid slices than the format needs. Polling goes on until the
    /// tick is due, since an upstream may commit a grain slice by slice.
    Partial { valid: u16, total: u16 },
    /// The slot header's `grainSize`, which its writer sets, does not fit
    /// the flow's slot: other than the slot's size for video, more than it
    /// for data. The payload is not read.
    Malformed { size: u32 },
    /// The flow's data file was replaced; the reader is evicted.
    FlowInvalid,
    /// The sample range is not one libmxl places in the ring: it holds no
    /// sample, or it ends past [`sample_count`]'s bound. libmxl is not
    /// called.
    BadRange { start: u64, end: u64 },
    /// Another libmxl status.
    Mxl(mxlStatus),
}

/// The bytes of one grain an input read.
#[derive(Debug, Clone, Copy)]
pub struct GrainView<'r> {
    pub index: u64,
    pub payload: &'r [u8],
}

/// The samples of one range an input read: per channel two fragments, at
/// `stride` bytes from one channel to the next. The second fragment is
/// empty unless the range wraps around the ring.
#[derive(Debug, Clone, Copy)]
pub struct SampleView<'r> {
    slices: mxlWrappedMultiBufferSlice,
    reader: std::marker::PhantomData<&'r ()>,
}

impl<'r> SampleView<'r> {
    pub fn channels(&self) -> usize {
        self.slices.count
    }

    pub fn channel(&self, channel: usize) -> [&'r [u8]; 2] {
        assert!(channel < self.slices.count, "no channel {channel}");
        let offset = channel * self.slices.stride;
        let [f0, f1] = self.slices.base.fragments;
        // SAFETY: `samples` asked libmxl for at least one sample, ending
        // within `sample_count`'s bound, where libmxl's ring offsets do not
        // wrap, and libmxl hands out at most half the ring, so both
        // fragments of channel 0 lie inside its ring. `Domain::reader`
        // checked that the mapped file is every channel's ring of 32-bit
        // samples, so the stride is one ring and `offset` stays below the
        // file's length, at most 4 x `u32::MAX` bytes. The mapping lives
        // while the reader does. The bytes are the range's until a writer
        // reaches it again, so a view is read within its tick.
        unsafe {
            [
                std::slice::from_raw_parts(f0.pointer.cast::<u8>().add(offset), f0.size),
                std::slice::from_raw_parts(f1.pointer.cast::<u8>().add(offset), f1.size),
            ]
        }
    }
}

impl Reader<'_, '_> {
    /// The payload bytes of each grain slot of a discrete flow.
    pub fn slot(&self) -> u32 {
        self.slot
    }

    /// The indices the flow's ring holds: the grains of a discrete flow,
    /// the samples of each channel of an audio flow.
    pub fn ring(&self) -> u64 {
        self.ring
    }
}

impl mfdk_describe::tick::Samples for SampleView<'_> {
    fn channels(&self) -> usize {
        SampleView::channels(self)
    }

    fn channel(&self, channel: usize) -> [&[u8]; 2] {
        SampleView::channel(self, channel)
    }
}

/// A reader of one input flow.
pub struct Reader<'d, 'l> {
    domain: &'d Domain<'l>,
    raw: mxlFlowReader,
    format: Format,
    /// The payload bytes of each grain slot of a discrete flow, which
    /// [`Domain::reader`] checked every slot's mapped file holds.
    pub(crate) slot: u32,
    /// The grains of a discrete flow, the samples of each channel's ring
    /// of an audio flow.
    pub(crate) ring: u64,
}

// SAFETY: a libmxl reader only reads shared memory and its own access file
// descriptor; one thread at a time uses it through &self.
unsafe impl Send for Reader<'_, '_> {}

impl<'d, 'l> Reader<'d, 'l> {
    pub(crate) fn new(domain: &'d Domain<'l>, raw: mxlFlowReader, format: Format) -> Self {
        Reader {
            domain,
            raw,
            format,
            slot: 0,
            ring: 0,
        }
    }

    pub(crate) fn config(&self) -> Result<mxlFlowConfigInfo, mxlStatus> {
        let mut config = mxlFlowConfigInfo::default();
        // SAFETY: the reader is live and `config` is a valid out-pointer.
        match unsafe {
            self.domain
                .libmxl
                .mxlFlowReaderGetConfigInfo(self.raw, &mut config)
        } {
            MXL_STATUS_OK => Ok(config),
            status => Err(status),
        }
    }

    /// The flow's head index: a copy of its runtime header, no syscall.
    pub fn head(&self) -> Result<u64, Failure> {
        self.runtime().map(|(head, _)| head)
    }

    /// The flow's head index and the TAI time of its newest write, in ns,
    /// from its runtime header. libmxl sets the time when it creates the
    /// flow and at each commit of a discrete flow, every slice included;
    /// no commit of a continuous flow sets it.
    pub fn runtime(&self) -> Result<(u64, u64), Failure> {
        let mut runtime = mxlFlowRuntimeInfo::default();
        // SAFETY: the reader is live and `runtime` is a valid out-pointer.
        match unsafe {
            self.domain
                .libmxl
                .mxlFlowReaderGetRuntimeInfo(self.raw, &mut runtime)
        } {
            MXL_STATUS_OK => Ok((runtime.headIndex, runtime.lastWriteTime)),
            status => Err(failure(status)),
        }
    }

    /// Reads grain `index` of a video or data flow. Video needs every slice,
    /// data at least one. A video view is the flow's grain size; a data
    /// view is `grainSize` bytes, at most the slot, capped by the valid
    /// slices of a partial grain.
    pub fn grain(&self, index: u64) -> Result<GrainView<'_>, Failure> {
        if self.head()? < index {
            return Err(Failure::TooEarly);
        }
        let mut info = mxlGrainInfo::default();
        let mut payload: *mut u8 = ptr::null_mut();
        // SAFETY: the reader is live and the out-pointers are valid. The
        // flow has a grain slot, which `Domain::reader` checked, for
        // libmxl to take `index` modulo the slot count. ANY asks for no
        // minimum of valid slices, which the checks below judge.
        // A read updates the flow's access time, and one libmxl answers
        // TOO_EARLY checks the flow with a `stat()` and an allocation.
        let status = rtsan::allow(|| unsafe {
            self.domain.libmxl.mxlFlowReaderGetGrainSliceNonBlocking(
                self.raw,
                index,
                0,
                &mut info,
                &mut payload,
            )
        });
        match status {
            MXL_STATUS_OK => {}
            MXL_ERR_OUT_OF_RANGE_TOO_EARLY => return Err(Failure::HeadBackwards),
            status => return Err(failure(status)),
        }
        if info.index != index {
            return Err(Failure::Stale { found: info.index });
        }
        if info.flags & MXL_GRAIN_FLAG_INVALID != 0 {
            return Err(Failure::Invalid);
        }
        let (valid, total, size) = (info.validSlices, info.totalSlices, info.grainSize);
        let len = match self.format {
            Format::Video if size != self.slot => return Err(Failure::Malformed { size }),
            Format::Data if size > self.slot => return Err(Failure::Malformed { size }),
            Format::Video if valid == total => size,
            Format::Data if valid > 0 && valid < total => size.min(u32::from(valid)),
            Format::Data if valid > 0 => size,
            _ => return Err(Failure::Partial { valid, total }),
        };
        // SAFETY: libmxl returned the payload of the slot holding `index`,
        // in a file it mapped whole and that held `slot` payload bytes when
        // the reader opened; `len` is at most `slot`, never the header's
        // `grainSize` unchecked. The mapping lives while the reader does.
        let payload = unsafe { std::slice::from_raw_parts(payload, len as usize) };
        Ok(GrainView { index, payload })
    }

    /// The indices of the flow's readable history up to its head: a
    /// discrete flow's `grainCount - 1` grains, a continuous flow's
    /// `bufferLength / 2` samples; `None` while libmxl gives no config.
    pub fn depth(&self) -> Option<u64> {
        if !self.format.discrete() {
            return Some(self.ring / 2);
        }
        let config = self.config().ok()?;
        // SAFETY: both variants of the union are plain integers, so any
        // bytes are a valid value; a discrete flow's hold the discrete one.
        let grains = unsafe { config.__bindgen_anon_1.discrete }.grainCount;
        Some(u64::from(grains).saturating_sub(1))
    }

    /// Hands `each` the bytes of the flow's readable history
    /// ([`Reader::depth`]), read once through [`Reader::grain`] and
    /// [`Reader::samples`], each channel's for a continuous flow. What does
    /// not read is left out. libmxl maps a flow's files unpopulated, so a first read
    /// of each page faults; reading them here, off RT, maps them.
    pub fn history(&self, mut each: impl FnMut(&[u8])) {
        let head = match self.head() {
            Ok(head) if head != u64::MAX => head,
            _ => return,
        };
        let Some(depth) = self.depth() else {
            return;
        };
        if self.format.discrete() {
            for index in head.saturating_sub(depth.saturating_sub(1))..=head {
                if let Ok(view) = self.grain(index) {
                    each(view.payload);
                }
            }
        } else if let Ok(view) = self.samples(head.saturating_sub(depth)..head) {
            for channel in 0..view.channels() {
                view.channel(channel).into_iter().for_each(&mut each);
            }
        }
    }

    /// Reads the samples `range` of an audio flow, at least one, ending
    /// within [`sample_count`]'s bound.
    pub fn samples(&self, range: Range<u64>) -> Result<SampleView<'_>, Failure> {
        let Some(count) = sample_count(&range, self.ring) else {
            return Err(Failure::BadRange {
                start: range.start,
                end: range.end,
            });
        };
        if self.head()? < range.end {
            return Err(Failure::TooEarly);
        }
        let mut slices = mxlWrappedMultiBufferSlice::default();
        // SAFETY: the reader is live and `slices` is a valid out-pointer.
        // `sample_count` admitted the range.
        // A read libmxl answers TOO_EARLY checks the flow with a `stat()`
        // and an allocation.
        let status = rtsan::allow(|| unsafe {
            self.domain.libmxl.mxlFlowReaderGetSamplesNonBlocking(
                self.raw,
                range.end,
                count,
                &mut slices,
            )
        });
        match status {
            MXL_STATUS_OK => Ok(SampleView {
                slices,
                reader: std::marker::PhantomData,
            }),
            MXL_ERR_OUT_OF_RANGE_TOO_EARLY => Err(Failure::HeadBackwards),
            status => Err(failure(status)),
        }
    }
}

/// The samples in `range` of a flow whose channel rings hold `ring`
/// samples, or `None` when libmxl cannot place the range: an empty or
/// reversed range, which libmxl does not check, or one ending above
/// `u64::MAX - ring`. libmxl places a range of `count` samples ending at
/// `end` at ring offset `(end + ring - count) % ring` in `u64`, which
/// wraps above that bound into fragments past the ring, and `u64::MAX` is
/// its undefined index.
///
/// ```
/// use mfdk_mxl::read::sample_count;
/// let ring = 19456;
/// assert_eq!(sample_count(&(96000..96960), ring), Some(960));
/// assert_eq!(sample_count(&(96000..96000), ring), None);
/// assert_eq!(sample_count(&(u64::MAX - ring - 1..u64::MAX - ring), ring), Some(1));
/// assert_eq!(sample_count(&(u64::MAX - 2..u64::MAX - 1), ring), None);
/// ```
pub fn sample_count(range: &Range<u64>, ring: u64) -> Option<usize> {
    if range.is_empty() || range.end > u64::MAX - ring {
        return None;
    }
    usize::try_from(range.end - range.start).ok()
}

fn failure(status: mxlStatus) -> Failure {
    match status {
        MXL_ERR_OUT_OF_RANGE_TOO_LATE => Failure::TooLate,
        MXL_ERR_FLOW_INVALID => Failure::FlowInvalid,
        status => Failure::Mxl(status),
    }
}

impl Drop for Reader<'_, '_> {
    fn drop(&mut self) {
        // SAFETY: `raw` came from mxlCreateFlowReader on this instance and
        // is released once.
        unsafe {
            self.domain
                .libmxl
                .mxlReleaseFlowReader(self.domain.instance, self.raw)
        };
    }
}

/// How the read of one input settled for a tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot<V> {
    /// The content at the input's index.
    Ready(V),
    /// The read failed and the input declares a fill; the tick is
    /// degraded. The reason is telemetry, never the step's. The fill's
    /// view is not part of this type.
    Filled(Failure),
    /// The read failed and the input declares no fill; degraded.
    Missing(Failure),
}

/// Settles a read into a [`Slot`], or `None` to poll again: a read whose
/// head has not reached the index, or whose grain has not all its slices,
/// waits until the tick is `due`. Every other failure settles at once.
///
/// ```
/// use mfdk_mxl::read::{Failure, Slot, settle};
/// let early: Result<(), Failure> = Err(Failure::TooEarly);
/// assert_eq!(settle(early, false, true), None);
/// assert_eq!(settle(early, true, true), Some(Slot::Filled(Failure::Late)));
/// ```
pub fn settle<V>(read: Result<V, Failure>, due: bool, fill: bool) -> Option<Slot<V>> {
    let failure = match read {
        Ok(view) => return Some(Slot::Ready(view)),
        Err(Failure::TooEarly | Failure::Partial { .. }) if !due => return None,
        Err(Failure::TooEarly) => Failure::Late,
        Err(failure) => failure,
    };
    Some(if fill {
        Slot::Filled(failure)
    } else {
        Slot::Missing(failure)
    })
}

/// The indices of an input that tick `tick` of a domain at `domain` reads:
/// a discrete input one grain per tick, at the tick's index; a continuous
/// one the range of its rate within the tick's time. Both are shifted back
/// by the input's content `offset`, in input indices.
///
/// ```
/// use mfdk_mxl::read::input_range;
/// use mfdk_time::{Harness, Rate};
/// let (video, audio) = (Rate::new(50, 1).unwrap(), Rate::new(48000, 1).unwrap());
/// assert_eq!(input_range(&Harness, video, 100..101, audio, false, 0), 96000..96960);
/// assert_eq!(input_range(&Harness, video, 100..101, video, true, 2), 98..99);
/// ```
pub fn input_range(
    math: &impl IndexMath,
    domain: Rate,
    tick: Range<u64>,
    input: Rate,
    discrete: bool,
    offset: u64,
) -> Range<u64> {
    let range = if discrete {
        tick.start..tick.start + 1
    } else {
        math.range_of(domain, tick, input)
    };
    range.start.saturating_sub(offset)..range.end.saturating_sub(offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mfdk_time::Harness;

    #[test]
    fn a_read_waits_until_due_then_settles_late() {
        let early: Result<(), Failure> = Err(Failure::TooEarly);
        assert_eq!(settle(early, false, true), None);
        assert_eq!(settle(early, true, true), Some(Slot::Filled(Failure::Late)));
        assert_eq!(
            settle(early, true, false),
            Some(Slot::Missing(Failure::Late))
        );
    }

    #[test]
    fn a_ready_read_settles_ready_due_or_not() {
        assert_eq!(settle(Ok(7), false, true), Some(Slot::Ready(7)));
        assert_eq!(settle(Ok(7), true, false), Some(Slot::Ready(7)));
    }

    #[test]
    fn a_partial_grain_polls_until_due_then_settles_partial() {
        let partial: Result<(), Failure> = Err(Failure::Partial { valid: 2, total: 4 });
        assert_eq!(settle(partial, false, true), None);
        assert_eq!(settle(partial, false, false), None);
        assert_eq!(
            settle(partial, true, true),
            Some(Slot::Filled(Failure::Partial { valid: 2, total: 4 }))
        );
        assert_eq!(
            settle(partial, true, false),
            Some(Slot::Missing(Failure::Partial { valid: 2, total: 4 }))
        );
    }

    #[test]
    fn every_other_failure_settles_at_once_without_a_retry() {
        for failure in [
            Failure::HeadBackwards,
            Failure::TooLate,
            Failure::Stale { found: 3 },
            Failure::Invalid,
            Failure::Malformed { size: 1 << 20 },
            Failure::FlowInvalid,
            Failure::BadRange { start: 5, end: 5 },
            Failure::Mxl(1),
        ] {
            let read: Result<(), Failure> = Err(failure);
            assert_eq!(settle(read, false, true), Some(Slot::Filled(failure)));
            assert_eq!(settle(read, false, false), Some(Slot::Missing(failure)));
        }
    }

    #[test]
    #[expect(
        clippy::reversed_empty_ranges,
        reason = "the range is empty on purpose"
    )]
    fn a_sample_range_ends_at_most_a_ring_below_u64_max() {
        let ring = 19456;
        let last = u64::MAX - ring;
        assert_eq!(sample_count(&(last - 48..last), ring), Some(48));
        for range in [5..5, 6..5, last - 48..last + 1, u64::MAX - 1..u64::MAX] {
            assert_eq!(sample_count(&range, ring), None, "{range:?}");
        }
    }

    fn rate(n: i64, d: i64) -> Rate {
        Rate::new(n, d).unwrap()
    }

    #[test]
    fn a_discrete_input_reads_one_grain_per_tick_less_its_offset() {
        let r = rate(50, 1);
        assert_eq!(input_range(&Harness, r, 1000..1001, r, true, 0), 1000..1001);
        assert_eq!(input_range(&Harness, r, 1000..1001, r, true, 2), 998..999);
    }

    #[test]
    fn a_continuous_input_reads_its_rate_range_less_its_offset() {
        // 48 kHz audio at 59.94p: 800 or 801 samples a frame.
        let (video, audio) = (rate(60000, 1001), rate(48000, 1));
        let i = 30_000_000_000;
        let r = input_range(&Harness, video, i..i + 1, audio, false, 0);
        assert_eq!(r, Harness.range_of(video, i..i + 1, audio));
        assert!(matches!(r.end - r.start, 800 | 801));
        let shifted = input_range(&Harness, video, i..i + 1, audio, false, 960);
        assert_eq!(shifted, r.start - 960..r.end - 960);
        // A block of an audio domain at its own rate is itself.
        let a = 1_000_000..1_000_048;
        assert_eq!(input_range(&Harness, audio, a.clone(), audio, false, 0), a);
    }
}
