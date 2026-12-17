//! Writers of a replica's own member flows, by index.
//!
//! A tick's grain is written in place at depth 1, or into a staging buffer
//! that is copied in at commit at depth > 1, where several ticks are in
//! flight and libmxl keeps one grain open per writer. A tick the replica
//! cannot prove is committed as a grain flagged INVALID, or for audio as a
//! block of zeros, at its index: never left absent.

use std::ops::Range;
use std::ptr;

use mxl_sys::{
    MXL_GRAIN_FLAG_INVALID, mxlFlowConfigInfo, mxlFlowWriter, mxlGrainInfo,
    mxlMutableWrappedMultiBufferSlice,
};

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
    staging: Vec<Vec<u8>>,
}

// SAFETY: the libmxl writer is used by one thread at a time, which &mut
// self on every write enforces.
unsafe impl Send for GrainWriter<'_, '_> {}

/// An open grain: its payload, written in place.
pub struct Grain<'w, 'd, 'l> {
    writer: &'w mut GrainWriter<'d, 'l>,
    info: mxlGrainInfo,
    payload: *mut u8,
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
            staging: Vec::new(),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// The flow's configuration as libmxl holds it.
    pub fn config(&self) -> &mxlFlowConfigInfo {
        &self.config
    }

    /// The last index committed, valid or INVALID.
    pub fn last(&self) -> Option<u64> {
        self.last
    }

    /// Opens grain `index` for writing in place. libmxl resets only the
    /// header of a reused slot, so a data grain's payload, its declared
    /// length, is zeroed here and a step's shorter write leaves zeros behind
    /// on every replica. The grain's size is the writer's, never the
    /// `grainSize` the slot's last writer left in its header.
    pub fn open(&mut self, index: u64) -> Result<Grain<'_, 'd, 'l>, WriteError> {
        if let Some(last) = self.last.filter(|&last| index <= last) {
            return Err(WriteError::Overlap { index, last });
        }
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
        info.grainSize = self.size;
        if self.data {
            // SAFETY: libmxl returned the payload of one of the flow's
            // slots, whose files `Domain::grain_writer` checked hold at
            // least `size` payload bytes; this writer alone holds it open.
            unsafe { ptr::write_bytes(payload, 0, self.size as usize) };
        }
        Ok(Grain {
            writer: self,
            info,
            payload,
        })
    }

    /// Writes grain `index` as INVALID: the replica cannot prove it.
    pub fn write_invalid(&mut self, index: u64) -> Result<(), WriteError> {
        self.open(index)?.commit_invalid()
    }

    /// Takes `depth` staging buffers of one grain each, for a domain whose
    /// ticks overlap.
    pub fn stage_depth(&mut self, depth: usize) {
        let size = self.size as usize;
        self.staging = (0..depth).map(|_| vec![0; size]).collect();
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

    /// Copies tick `index`'s staging buffer into grain `index` and commits
    /// it. Ticks commit in index order. Panics without
    /// [`GrainWriter::stage_depth`].
    pub fn commit_staged(&mut self, index: u64) -> Result<(), WriteError> {
        let n = self.staging.len() as u64;
        let source = std::mem::take(&mut self.staging[(index % n) as usize]);
        let result = self.open(index).map(|mut grain| {
            grain.payload().copy_from_slice(&source);
            grain.commit()
        });
        self.staging[(index % n) as usize] = source;
        result?
    }
}

impl Grain<'_, '_, '_> {
    pub fn index(&self) -> u64 {
        self.info.index
    }

    /// The grain's payload: the flow's grain size for video, the declared
    /// length for data.
    pub fn payload(&mut self) -> &mut [u8] {
        // SAFETY: libmxl returned the payload of a slot whose file
        // `Domain::grain_writer` checked holds the slot's size; `open` set
        // `grainSize` to the writer's size, at most that slot, not to the
        // slot header's. The writer holds the grain open until commit, and
        // &mut self is the only access.
        unsafe { std::slice::from_raw_parts_mut(self.payload, self.info.grainSize as usize) }
    }

    /// Commits the grain whole. A data grain commits its declared length as
    /// its `grainSize`, which readers take as its length.
    pub fn commit(mut self) -> Result<(), WriteError> {
        self.info.flags &= !MXL_GRAIN_FLAG_INVALID;
        self.info.validSlices = self.info.totalSlices;
        self.finish()
    }

    /// Commits the grain flagged INVALID with no valid slice. libmxl treats
    /// that as a partial commit and does not advance its own guard, so the
    /// writer's last index is the only guard against rewriting it.
    pub fn commit_invalid(mut self) -> Result<(), WriteError> {
        self.info.flags |= MXL_GRAIN_FLAG_INVALID;
        self.info.validSlices = 0;
        self.finish()
    }

    fn finish(self) -> Result<(), WriteError> {
        let w = self.writer;
        // SAFETY: the writer is live and holds grain info.index open.
        check("mxlFlowWriterCommitGrain", unsafe {
            w.domain.libmxl.mxlFlowWriterCommitGrain(w.raw, &self.info)
        })?;
        w.last = Some(self.info.index);
        Ok(())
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
        }
    }

    pub fn config(&self) -> &mxlFlowConfigInfo {
        &self.config
    }

    /// The exclusive end of the last range committed.
    pub fn last(&self) -> Option<u64> {
        self.last
    }

    /// Opens the samples `range`, at least one, ending within
    /// [`sample_count`]'s bound, for writing in place.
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
        let mut slices = mxlMutableWrappedMultiBufferSlice::default();
        // SAFETY: the writer is live and `slices` is a valid out-pointer.
        // `sample_count` admitted the range.
        check("mxlFlowWriterOpenSamples", unsafe {
            self.domain
                .libmxl
                .mxlFlowWriterOpenSamples(self.raw, range.end, count, &mut slices)
        })?;
        Ok(Samples {
            writer: self,
            end: range.end,
            slices,
        })
    }

    /// Writes `range` as zeros, the bytes libmxl's own gap fill writes: the
    /// replica cannot prove the block.
    pub fn write_zeros(&mut self, range: Range<u64>) -> Result<(), WriteError> {
        let mut samples = self.open(range)?;
        for channel in 0..samples.channels() {
            let [a, b] = samples.channel(channel);
            a.fill(0);
            b.fill(0);
        }
        samples.commit()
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

    pub fn commit(self) -> Result<(), WriteError> {
        let w = self.writer;
        // SAFETY: the writer is live and holds the range open.
        check("mxlFlowWriterCommitSamples", unsafe {
            w.domain.libmxl.mxlFlowWriterCommitSamples(w.raw)
        })?;
        w.last = Some(self.end);
        Ok(())
    }
}

impl Drop for SampleWriter<'_, '_> {
    fn drop(&mut self) {
        self.domain.writer_released(&self.id, self.raw);
    }
}
