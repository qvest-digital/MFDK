//! Writers of a replica's own member flows, by index.
//!
//! A tick's grain is written in place at depth 1, or into a staging buffer
//! that is copied in at commit at depth > 1, where several ticks are in
//! flight and libmxl keeps one grain open per writer. A tick the replica
//! cannot prove is committed as a grain flagged INVALID, or for audio as a
//! block of zeros, at its index: never left absent.

use mfdk_time::rtsan;
use std::ops::Range;
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{Ordering, fence};

use mxl_sys::{
    MXL_ERR_INVALID_ARG, MXL_ERR_UNKNOWN, MXL_GRAIN_FLAG_INVALID, mxlFlowConfigInfo, mxlFlowWriter,
    mxlGrainInfo, mxlMutableWrappedMultiBufferSlice, mxlStatus,
};

use mfdk_describe::ext::{Staging, StagingAlloc};
use mfdk_describe::tick::Samples as Block;

use crate::domain::{Domain, Error, check, continuous};
use crate::read::sample_count;

/// Why a write at an index was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteError {
    /// The index is at or below the last one committed: dropped.
    Overlap {
        index: u64,
        last: u64,
    },
    /// The sample range is not one libmxl places in the ring: it holds no
    /// sample, or it ends past [`sample_count`]'s bound. libmxl is not
    /// called.
    BadRange {
        start: u64,
        end: u64,
    },
    Mxl(Error),
}

impl WriteError {
    /// The libmxl status of the failure: `MXL_ERR_INVALID_ARG` for an index
    /// or a range libmxl was not called with.
    pub fn status(&self) -> mxlStatus {
        match self {
            WriteError::Mxl(Error::Mxl { status, .. }) => *status,
            WriteError::Mxl(_) => MXL_ERR_UNKNOWN,
            WriteError::Overlap { .. } | WriteError::BadRange { .. } => MXL_ERR_INVALID_ARG,
        }
    }
}

impl From<Error> for WriteError {
    fn from(e: Error) -> Self {
        WriteError::Mxl(e)
    }
}

/// A writer of video or data grains.
pub struct GrainWriter<'d, 'l> {
    domain: &'d Domain<'l>,
    raw: mxlFlowWriter,
    id: String,
    config: mxlFlowConfigInfo,
    /// The bytes of each grain: the flow's grain size for video, the
    /// declared length, at most the slot, for data.
    size: u32,
    data: bool,
    last: Option<u64>,
    /// The last index another writer left in the flow, until the first
    /// commit: [`GrainWriter::written_to`].
    before: Option<u64>,
    staging: Vec<Staging>,
    /// The grain held open: its header and its payload in the slot.
    held: Option<(mxlGrainInfo, *mut u8)>,
}

// SAFETY: the libmxl writer is used by one thread at a time, which &mut
// self on every write enforces.
unsafe impl Send for GrainWriter<'_, '_> {}

/// A grain the writer holds open, written in place.
pub struct Grain<'w, 'd, 'l> {
    writer: &'w mut GrainWriter<'d, 'l>,
}

impl<'d, 'l> GrainWriter<'d, 'l> {
    pub(crate) fn new(
        domain: &'d Domain<'l>,
        raw: mxlFlowWriter,
        id: String,
        config: mxlFlowConfigInfo,
        size: u32,
        data: bool,
    ) -> Self {
        GrainWriter {
            domain,
            raw,
            id,
            config,
            size,
            data,
            last: None,
            before: None,
            staging: Vec::new(),
            held: None,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// The flow's configuration as libmxl holds it.
    pub fn config(&self) -> &mxlFlowConfigInfo {
        &self.config
    }

    /// The indices of the flow's readable history up to its head,
    /// `grainCount - 1` grains, as [`Reader::depth`](crate::read::Reader::depth)
    /// reaches it: known from the config the flow was created or opened
    /// with.
    pub fn depth(&self) -> u64 {
        // SAFETY: both variants of the union are plain integers, so any
        // bytes are a valid value; a grain flow's hold the discrete one.
        let grains = unsafe { self.config.__bindgen_anon_1.discrete }.grainCount;
        u64::from(grains).saturating_sub(1)
    }

    /// The last index committed, valid or INVALID.
    pub fn last(&self) -> Option<u64> {
        self.last
    }

    /// Tells a writer that has committed nothing that another writer left
    /// the flow's head at `head`: 0 for a flow nobody wrote.
    pub fn written_to(&mut self, head: u64) {
        self.before = Some(head).filter(|&head| head > 0);
    }

    /// Opens grain `index` for writing in place: [`GrainWriter::begin`],
    /// with a guard that commits it.
    pub fn open(&mut self, index: u64) -> Result<Grain<'_, 'd, 'l>, WriteError> {
        self.begin(index)?;
        Ok(Grain { writer: self })
    }

    /// Opens grain `index` and holds it open in the writer until
    /// [`GrainWriter::finish`], so a tick's grain stays open while the tick
    /// waits for its commit. libmxl resets only the header of a reused
    /// slot, so a data grain's payload, its declared length, is zeroed here
    /// and a step's shorter write leaves zeros behind on every replica. The
    /// grain's size is the writer's, never the `grainSize` the slot's last
    /// writer left in its header. A grain held open before is abandoned.
    ///
    /// Before this writer's first commit, the grains between
    /// [`GrainWriter::written_to`]'s head and `index` are committed as
    /// INVALID, as far back as a reader reaches: libmxl flags skipped grains
    /// only behind a whole grain of the same writer, and their slots hold
    /// valid grains of the ring's turn before.
    pub fn begin(&mut self, index: u64) -> Result<(), WriteError> {
        if let Some(last) = self.last.filter(|&last| index <= last) {
            return Err(WriteError::Overlap { index, last });
        }
        if let (None, Some(before)) = (self.last, self.before) {
            for skipped in before
                .saturating_add(1)
                .max(index.saturating_sub(self.depth()))..index
            {
                self.open_slot(skipped)?;
                self.finish(false)?;
            }
        }
        self.open_slot(index)
    }

    /// Opens grain `index` and holds it open.
    fn open_slot(&mut self, index: u64) -> Result<(), WriteError> {
        self.held = None;
        let mut info = mxlGrainInfo::default();
        let mut payload: *mut u8 = ptr::null_mut();
        // SAFETY: the writer is live and the two out-pointers are valid. The
        // flow has a grain slot, which `Domain::grain_writer` checked, for
        // libmxl to take `index` modulo the slot count.
        check("mxlFlowWriterOpenGrain", unsafe {
            self.domain
                .libmxl
                .mxlFlowWriterOpenGrain(self.raw, index, &mut info, &mut payload)
        })?;
        // libmxl stored the slot's new index, and the head at the last
        // commit, with plain stores. The fence orders them before the
        // payload writes, so a reader that finds a byte of this grain and
        // then fences with Acquire reads the new index: the verifier's
        // read again after its hash finds a reused slot on arm64 as on
        // amd64.
        fence(Ordering::Release);
        info.grainSize = self.size;
        if self.data {
            // SAFETY: libmxl returned the payload of one of the flow's
            // slots, whose files `Domain::grain_writer` checked hold at
            // least `size` payload bytes; this writer alone holds it open.
            unsafe { ptr::write_bytes(payload, 0, self.size as usize) };
        }
        self.held = Some((info, payload));
        Ok(())
    }

    /// The index of the grain held open.
    pub fn held(&self) -> Option<u64> {
        self.held.map(|(info, _)| info.index)
    }

    /// The payload of the grain held open: the flow's grain size for video,
    /// the declared length for data.
    pub fn payload(&mut self) -> Option<&mut [u8]> {
        let (info, payload) = self.held?;
        // SAFETY: libmxl returned the payload of a slot whose file
        // `Domain::grain_writer` checked holds the slot's size; `begin` set
        // `grainSize` to the writer's size, at most that slot, not to the
        // slot header's. The writer holds the grain open until `finish`,
        // and &mut self is the only access.
        Some(unsafe { std::slice::from_raw_parts_mut(payload, info.grainSize as usize) })
    }

    /// Commits the grain held open: whole when `valid`, which a data grain
    /// commits with its declared length as `grainSize`; otherwise flagged
    /// INVALID with no valid slice. libmxl treats the latter as a partial
    /// commit and does not advance its own guard, so the writer's last
    /// index is the only guard against rewriting it. Panics when no grain
    /// is held open.
    pub fn finish(&mut self, valid: bool) -> Result<(), WriteError> {
        let (mut info, _) = self.held.take().expect("a grain is held open");
        if valid {
            info.flags &= !MXL_GRAIN_FLAG_INVALID;
            info.validSlices = info.totalSlices;
        } else {
            info.flags |= MXL_GRAIN_FLAG_INVALID;
            info.validSlices = 0;
        }
        // SAFETY: the writer is live and holds grain info.index open.
        // The commit wakes the flow's waiting readers.
        check(
            "mxlFlowWriterCommitGrain",
            rtsan::allow(|| unsafe {
                self.domain.libmxl.mxlFlowWriterCommitGrain(self.raw, &info)
            }),
        )?;
        self.last = Some(info.index);
        Ok(())
    }

    /// Writes grain `index` as INVALID: the replica cannot prove it.
    pub fn write_invalid(&mut self, index: u64) -> Result<(), WriteError> {
        self.open(index)?.commit_invalid()
    }

    /// The payload bytes of each grain.
    pub fn size(&self) -> u32 {
        self.size
    }

    /// Whether ticks are staged: [`GrainWriter::stage_depth`] was called.
    pub fn staged(&self) -> bool {
        !self.staging.is_empty()
    }

    /// Takes `depth` staging buffers of one grain each, for a domain whose
    /// ticks overlap, from the hook [`install_staging`] installed or else
    /// from the heap.
    pub fn stage_depth(&mut self, depth: usize) -> Result<(), Error> {
        self.staging = staging_buffers(STAGING.get().copied(), depth, self.size as usize)
            .ok_or_else(|| Error::Staging {
                flow: self.id.clone(),
            })?;
        Ok(())
    }

    /// The staging buffer of tick `index`, zeroed first for a data flow.
    /// Panics without [`GrainWriter::stage_depth`].
    pub fn stage(&mut self, index: u64) -> &mut [u8] {
        let n = self.staging.len();
        let zero = self.data;
        let buffer = &mut self.staging[(index % n as u64) as usize];
        if zero {
            buffer.fill(0);
        }
        buffer
    }

    /// Tick `index`'s staging buffer as last written. Panics without
    /// [`GrainWriter::stage_depth`].
    pub fn staging(&self, index: u64) -> &[u8] {
        let n = self.staging.len() as u64;
        &self.staging[(index % n) as usize]
    }

    /// Copies tick `index`'s staging buffer into grain `index` and commits
    /// it. Ticks commit in index order. Panics without
    /// [`GrainWriter::stage_depth`].
    pub fn commit_staged(&mut self, index: u64) -> Result<(), WriteError> {
        let n = self.staging.len() as u64;
        let staging = std::mem::take(&mut self.staging);
        let result = self.open(index).map(|mut grain| {
            grain
                .payload()
                .copy_from_slice(&staging[(index % n) as usize]);
            grain.commit()
        });
        self.staging = staging;
        result?
    }
}

/// The process's staging-pool allocation hook.
static STAGING: OnceLock<&'static dyn StagingAlloc> = OnceLock::new();

/// Installs the staging-pool allocation hook every grain writer of the
/// process takes its staging buffers from. A process has one: `false`
/// when one is installed already.
pub fn install_staging(alloc: &'static dyn StagingAlloc) -> bool {
    STAGING.set(alloc).is_ok()
}

/// `depth` zeroed buffers of `size` bytes from `hook`, or from the heap
/// without one; `None` when the hook gives none of that size.
pub fn staging_buffers(
    hook: Option<&dyn StagingAlloc>,
    depth: usize,
    size: usize,
) -> Option<Vec<Staging>> {
    (0..depth)
        .map(|_| match hook {
            Some(h) => h.alloc(size).filter(|b| b.len() == size),
            None => Some(Box::new(vec![0u8; size]) as Staging),
        })
        .collect()
}

impl Grain<'_, '_, '_> {
    pub fn index(&self) -> u64 {
        self.writer.held().expect("the guard's grain is held open")
    }

    /// [`GrainWriter::payload`] of the guard's grain.
    pub fn payload(&mut self) -> &mut [u8] {
        self.writer
            .payload()
            .expect("the guard's grain is held open")
    }

    /// Commits the grain whole: [`GrainWriter::finish`].
    pub fn commit(self) -> Result<(), WriteError> {
        self.writer.finish(true)
    }

    /// Commits the grain flagged INVALID: [`GrainWriter::finish`].
    pub fn commit_invalid(self) -> Result<(), WriteError> {
        self.writer.finish(false)
    }
}

impl Drop for GrainWriter<'_, '_> {
    fn drop(&mut self) {
        self.domain.writer_released(&self.id, self.raw);
    }
}

/// A writer of audio samples.
pub struct SampleWriter<'d, 'l> {
    domain: &'d Domain<'l>,
    raw: mxlFlowWriter,
    id: String,
    config: mxlFlowConfigInfo,
    /// The samples of each channel's ring.
    ring: u64,
    last: Option<u64>,
    /// The exclusive end of what another writer left in the flow, until the
    /// first commit: [`SampleWriter::written_to`].
    before: Option<u64>,
}

// SAFETY: as for GrainWriter.
unsafe impl Send for SampleWriter<'_, '_> {}

/// An open range of samples: two fragments per channel when the range
/// wraps around the ring.
pub struct Samples<'w, 'd, 'l> {
    writer: &'w mut SampleWriter<'d, 'l>,
    end: u64,
    slices: mxlMutableWrappedMultiBufferSlice,
}

impl<'d, 'l> SampleWriter<'d, 'l> {
    pub(crate) fn new(
        domain: &'d Domain<'l>,
        raw: mxlFlowWriter,
        id: String,
        config: mxlFlowConfigInfo,
    ) -> Self {
        SampleWriter {
            domain,
            raw,
            id,
            config,
            ring: u64::from(continuous(&config).bufferLength),
            last: None,
            before: None,
        }
    }

    pub fn config(&self) -> &mxlFlowConfigInfo {
        &self.config
    }

    /// The indices of the flow's readable history up to its head,
    /// `bufferLength / 2` samples, as [`Reader::depth`](crate::read::Reader::depth)
    /// reaches it.
    pub fn depth(&self) -> u64 {
        self.ring / 2
    }

    /// The exclusive end of the last range committed.
    pub fn last(&self) -> Option<u64> {
        self.last
    }

    /// The most samples libmxl writes at once, half the flow's ring: it
    /// refuses to open a longer range.
    pub fn longest(&self) -> u64 {
        self.depth()
    }

    /// Tells a writer that has committed nothing that another writer left
    /// the flow's head at `head`: 0 for a flow nobody wrote.
    pub fn written_to(&mut self, head: u64) {
        self.before = Some(head).filter(|&head| head > 0);
    }

    /// Opens the samples `range`, at least one, ending within
    /// [`sample_count`]'s bound, for writing in place.
    ///
    /// Before this writer's first commit, the samples from
    /// [`SampleWriter::written_to`]'s head to the range are written as zeros,
    /// as far back as a reader reaches: libmxl clears a gap only between two
    /// commits of one writer, and the ring holds samples of its turn before
    /// there.
    pub fn open(&mut self, range: Range<u64>) -> Result<Samples<'_, 'd, 'l>, WriteError> {
        let Some(count) = sample_count(&range, self.ring) else {
            return Err(WriteError::BadRange {
                start: range.start,
                end: range.end,
            });
        };
        // libmxl's continuous writer refuses the same ranges; this check
        // only names the refusal an overlap.
        if let Some(last) = self
            .last
            .filter(|&last| range.end <= last || range.start < last)
        {
            return Err(WriteError::Overlap {
                index: range.start,
                last,
            });
        }
        if let Some(before) = self.before.filter(|&before| before < range.start) {
            let from = before.max(range.start.saturating_sub(self.depth()));
            self.open_ring(from..range.start, (range.start - from) as usize)?
                .zero()?;
        }
        self.open_ring(range, count)
    }

    /// Opens the `count` samples `range`, which [`sample_count`] admitted.
    fn open_ring(
        &mut self,
        range: Range<u64>,
        count: usize,
    ) -> Result<Samples<'_, 'd, 'l>, WriteError> {
        let mut slices = mxlMutableWrappedMultiBufferSlice::default();
        // SAFETY: the writer is live and `slices` is a valid out-pointer.
        // `sample_count` admitted the range, or one that starts where this
        // one ends.
        check("mxlFlowWriterOpenSamples", unsafe {
            self.domain
                .libmxl
                .mxlFlowWriterOpenSamples(self.raw, range.end, count, &mut slices)
        })?;
        // libmxl stored the head at the last commit with a plain store.
        // The fence orders it before the payload writes, so a reader that
        // finds a byte of these samples and then fences with Acquire reads
        // that head or a later one: the verifier's read again after its
        // hash finds samples reached a ring on, on arm64 as on amd64.
        fence(Ordering::Release);
        Ok(Samples {
            writer: self,
            end: range.end,
            slices,
        })
    }

    /// Writes `range` from `block`: each channel's two fragments, in order,
    /// into the range's. Panics when a channel of the block holds other
    /// than the range's bytes, or the block has fewer channels.
    pub fn write(&mut self, range: Range<u64>, block: &dyn Block) -> Result<(), WriteError> {
        let mut samples = self.open(range)?;
        for channel in 0..samples.channels() {
            copy_fragments(block.channel(channel), samples.channel(channel));
        }
        samples.commit()
    }

    /// Writes `range` as zeros, the bytes libmxl's own gap fill writes: the
    /// replica cannot prove the block.
    pub fn write_zeros(&mut self, range: Range<u64>) -> Result<(), WriteError> {
        self.open(range)?.zero()
    }
}

impl Samples<'_, '_, '_> {
    pub fn channels(&self) -> usize {
        self.slices.count
    }

    /// The bytes of `channel` in the range: two fragments, the second empty
    /// unless the range wraps.
    pub fn channel(&mut self, channel: usize) -> [&mut [u8]; 2] {
        assert!(channel < self.slices.count, "no channel {channel}");
        let offset = channel * self.slices.stride;
        let [f0, f1] = self.slices.base.fragments;
        // SAFETY: `open` asked libmxl for at least one sample, ending
        // within `sample_count`'s bound, where libmxl's ring offsets do not
        // wrap, and libmxl opens at most half the ring, so both fragments
        // of channel 0 lie inside its ring and do not overlap.
        // `Domain::sample_writer` checked that the mapped file is every
        // channel's ring of 32-bit samples, so the stride is one ring and
        // `offset` stays below the file's length, at most 4 x `u32::MAX`
        // bytes. This writer holds the range open.
        unsafe {
            [
                std::slice::from_raw_parts_mut(f0.pointer.cast::<u8>().add(offset), f0.size),
                std::slice::from_raw_parts_mut(f1.pointer.cast::<u8>().add(offset), f1.size),
            ]
        }
    }

    /// Commits the range as zeros.
    fn zero(mut self) -> Result<(), WriteError> {
        for channel in 0..self.channels() {
            let [a, b] = self.channel(channel);
            a.fill(0);
            b.fill(0);
        }
        self.commit()
    }

    pub fn commit(self) -> Result<(), WriteError> {
        let w = self.writer;
        // SAFETY: the writer is live and holds the range open.
        // The commit wakes the flow's waiting readers.
        check(
            "mxlFlowWriterCommitSamples",
            rtsan::allow(|| unsafe { w.domain.libmxl.mxlFlowWriterCommitSamples(w.raw) }),
        )?;
        w.last = Some(self.end);
        w.before = None;
        Ok(())
    }
}

/// Copies the bytes of `from`'s two fragments, in order, into `to`'s.
fn copy_fragments(from: [&[u8]; 2], to: [&mut [u8]; 2]) {
    let total = |a: usize, b: usize| a + b;
    assert_eq!(
        total(from[0].len(), from[1].len()),
        total(to[0].len(), to[1].len()),
        "a block of the range's length"
    );
    let (mut part, mut at) = (0, 0);
    for target in to {
        let mut filled = 0;
        while filled < target.len() {
            let source = &from[part][at..];
            let n = source.len().min(target.len() - filled);
            target[filled..filled + n].copy_from_slice(&source[..n]);
            filled += n;
            at += n;
            if at == from[part].len() {
                (part, at) = (part + 1, 0);
            }
        }
    }
}

impl Drop for SampleWriter<'_, '_> {
    fn drop(&mut self) {
        self.domain.writer_released(&self.id, self.raw);
    }
}

#[cfg(test)]
mod tests {
    use super::{Staging, StagingAlloc, copy_fragments, staging_buffers};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Hands out marked buffers of the length asked, or of one byte less.
    struct Marked {
        given: AtomicUsize,
        short: bool,
    }

    impl StagingAlloc for Marked {
        fn alloc(&self, len: usize) -> Option<Staging> {
            self.given.fetch_add(1, Ordering::Relaxed);
            let len = if self.short { len - 1 } else { len };
            Some(Box::new(vec![7u8; len]))
        }
    }

    // The staging buffers come from the allocation hook when there is
    // one, one per tick in flight; a buffer of another length than a
    // grain is refused, and without a hook they are zeroed heap memory.
    #[test]
    fn staging_buffers_come_from_the_hook() {
        let hook = Marked {
            given: AtomicUsize::new(0),
            short: false,
        };
        let buffers = staging_buffers(Some(&hook), 3, 16).unwrap();
        assert_eq!(hook.given.load(Ordering::Relaxed), 3);
        assert!(buffers.iter().all(|b| b[..] == [7u8; 16]));

        let short = Marked {
            given: AtomicUsize::new(0),
            short: true,
        };
        assert!(staging_buffers(Some(&short), 2, 16).is_none());

        let heap = staging_buffers(None, 2, 16).unwrap();
        assert!(heap.iter().all(|b| b[..] == [0u8; 16]));
    }

    // A block split at one place lands in a range split at another.
    #[test]
    fn fragments_copy_across_either_split() {
        let mut to = [0u8; 6];
        let (x, y) = to.split_at_mut(4);
        copy_fragments([b"ab", b"cdef"], [x, y]);
        assert_eq!(&to, b"abcdef");
        let mut to = [0u8; 6];
        let (x, y) = to.split_at_mut(1);
        copy_fragments([b"abcde", b"f"], [x, y]);
        assert_eq!(&to, b"abcdef");
    }
}
