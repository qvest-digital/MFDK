//! The readers and writers against the libmxl of a domain runtime built from
//! `domain-runtime/`, on a tmpfs domain under /dev/shm. The tests need one,
//! so they are ignored unless run with `--ignored` and
//! `MFDK_DOMAIN_RUNTIME` set to the runtime's prefix (`.../opt/mxl`).
//! `collection_leaves_another_uids_stale_flow` starts its children under
//! two unprivileged uids, so it runs as root, as in the CI container, and
//! fails otherwise.
//!
//! Two read failures are not built here: `HeadBackwards` and `FlowInvalid`
//! need the head to move back or the flow to be replaced between the head
//! poll and the read, which one thread cannot interleave.

use std::cell::Cell;
use std::ffi::CString;
use std::io::{self, BufRead, BufReader, Read};
use std::mem::offset_of;
use std::ops::Deref;
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{env, fs, process, ptr};

use mfdk_mxl::domain::{Absent, Domain, Error};
use mfdk_mxl::envelope::{Envelope, EnvelopeWriter};
use mfdk_mxl::flow::{Essence, FlowDef, Format, Label, Mismatch, Scan};
use mfdk_mxl::member_flow_id;
use mfdk_mxl::read::{Failure, Slot, settle};
use mfdk_mxl::write::WriteError;
use mfdk_time::Rate;
use mxl_sys::{
    Libmxl, MXL_ERR_INVALID_ARG, MXL_STATUS_OK, mxlContinuousFlowConfigInfo, mxlFlowConfigInfo,
    mxlFlowInfo, mxlFlowWriter, mxlGrainInfo, mxlInstance, mxlMutableWrappedMultiBufferSlice,
};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestRunner};

const OUTPUT: &str = "3f2d1c6a-5b4e-4d7f-8a9b-0c1d2e3f4a5b";
/// An index of the current epoch's magnitude at 50p.
const I: u64 = 89_938_080_000;
/// An index of the current epoch's magnitude at 48 kHz.
const Z: u64 = 4_317_000_000_000;

fn runtime() -> PathBuf {
    PathBuf::from(
        env::var_os("MFDK_DOMAIN_RUNTIME").expect("MFDK_DOMAIN_RUNTIME names the runtime's prefix"),
    )
}

fn libmxl() -> Libmxl {
    // SAFETY: the path names libmxl, whose initialisers need nothing from
    // the caller.
    unsafe { Libmxl::new(runtime().join("lib/libmxl.so.1")) }.expect("libmxl loads")
}

/// A directory, removed with everything in it when the test ends.
struct TempDir(PathBuf);

impl Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A fresh domain directory on tmpfs.
fn domain_dir(libmxl: &Libmxl, name: &str) -> TempDir {
    let dir = PathBuf::from(format!("/dev/shm/mfdk-mxl-{}-{name}", process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let path = CString::new(dir.to_str().unwrap()).unwrap();
    let mut tmpfs = false;
    // SAFETY: `path` is NUL-terminated and `tmpfs` a valid out-pointer.
    assert_eq!(
        unsafe { libmxl.mxlIsTmpFs(path.as_ptr(), &mut tmpfs) },
        MXL_STATUS_OK
    );
    assert!(tmpfs, "{} is not on tmpfs", dir.display());
    TempDir(dir)
}

/// A copy of this test binary, as `test`, and of the runtime's libraries,
/// under `lib/`, that any uid may run: the build directory and the
/// runtime need not be readable by other uids.
fn shared_copy(name: &str) -> TempDir {
    let dir = env::temp_dir().join(format!("mfdk-mxl-{}-{name}", process::id()));
    let _ = fs::remove_dir_all(&dir);
    let lib = dir.join("lib");
    fs::create_dir_all(&lib).unwrap();
    let mut copies = vec![(env::current_exe().unwrap(), dir.join("test"))];
    for entry in fs::read_dir(runtime().join("lib")).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            let copy = lib.join(path.file_name().unwrap());
            copies.push((path, copy));
        }
    }
    for (from, to) in copies {
        fs::copy(from, &to).unwrap();
        fs::set_permissions(to, fs::Permissions::from_mode(0o755)).unwrap();
    }
    for path in [&dir, &lib] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    TempDir(dir)
}

fn rate(n: i64, d: i64) -> Rate {
    Rate::new(n, d).unwrap()
}

fn def(slot: u32, rate: Rate, essence: Essence) -> FlowDef {
    FlowDef {
        id: member_flow_id(OUTPUT, slot),
        label: "test out".into(),
        group_hint: "test:out".into(),
        lateness: Some((48_000_000, 30_000_000)),
        its_shift: Vec::new(),
        ordered_merge: false,
        rate,
        essence,
    }
}

fn video(width: u32) -> Essence {
    Essence::Video {
        media_type: "video/v210".into(),
        width,
        height: 4,
        scan: Scan::Progressive,
        colorspace: "BT709".into(),
        transfer: "SDR".into(),
    }
}

fn flow_dir(domain: &Path, id: &str) -> PathBuf {
    domain.join(format!("{id}.mxl-flow"))
}

/// A libmxl writer on an instance of its own, as another process holds
/// one, that commits grain headers as given.
struct Upstream<'l> {
    libmxl: &'l Libmxl,
    instance: mxlInstance,
    writer: mxlFlowWriter,
}

impl<'l> Upstream<'l> {
    fn new(libmxl: &'l Libmxl, dir: &Path, def: &FlowDef) -> Self {
        let path = CString::new(dir.to_str().unwrap()).unwrap();
        // SAFETY: both arguments are NUL-terminated and outlive the call.
        let instance = unsafe { libmxl.mxlCreateInstance(path.as_ptr(), c"".as_ptr()) };
        assert!(!instance.is_null());
        let json = CString::new(def.to_json()).unwrap();
        let mut writer = ptr::null_mut();
        // SAFETY: the instance is live, `json` is NUL-terminated, `writer`
        // is a valid out-pointer and the optional ones are null.
        let status = unsafe {
            libmxl.mxlCreateFlowWriter(
                instance,
                json.as_ptr(),
                ptr::null(),
                &mut writer,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        assert_eq!(status, MXL_STATUS_OK);
        Upstream {
            libmxl,
            instance,
            writer,
        }
    }

    /// Opens grain `index` and returns the header libmxl hands out.
    fn open(&self, index: u64) -> mxlGrainInfo {
        let mut info = mxlGrainInfo::default();
        let mut payload = ptr::null_mut();
        // SAFETY: the writer is live and the out-pointers are valid.
        let status = unsafe {
            self.libmxl
                .mxlFlowWriterOpenGrain(self.writer, index, &mut info, &mut payload)
        };
        assert_eq!(status, MXL_STATUS_OK);
        info
    }

    /// Commits the open grain with the header `info`, as given.
    fn commit(&self, info: &mxlGrainInfo) {
        // SAFETY: the writer is live and holds grain `info.index` open.
        let status = unsafe { self.libmxl.mxlFlowWriterCommitGrain(self.writer, info) };
        assert_eq!(status, MXL_STATUS_OK);
    }

    /// Commits the `count` samples ending at `end`, moving the head to
    /// `end`: untouched, or every byte of the first channel `byte`.
    fn commit_samples(&self, end: u64, count: usize, byte: Option<u8>) {
        let mut slices = mxlMutableWrappedMultiBufferSlice::default();
        // SAFETY: the writer is live and `slices` a valid out-pointer.
        let status = unsafe {
            self.libmxl
                .mxlFlowWriterOpenSamples(self.writer, end, count, &mut slices)
        };
        assert_eq!(status, MXL_STATUS_OK);
        for (part, byte) in slices
            .base
            .fragments
            .into_iter()
            .zip(byte.into_iter().cycle())
        {
            // SAFETY: libmxl opened the part's bytes for this writer, at an
            // `end` where its ring offsets do not wrap.
            unsafe { ptr::write_bytes(part.pointer.cast::<u8>(), byte, part.size) };
        }
        // SAFETY: the writer is live and holds the range open.
        let status = unsafe { self.libmxl.mxlFlowWriterCommitSamples(self.writer) };
        assert_eq!(status, MXL_STATUS_OK);
    }
}

impl Drop for Upstream<'_> {
    fn drop(&mut self) {
        // SAFETY: the writer and the instance are live and released once.
        unsafe {
            self.libmxl.mxlReleaseFlowWriter(self.instance, self.writer);
            self.libmxl.mxlDestroyInstance(self.instance);
        }
    }
}

// A downstream function reads an output's write lateness from the flow's
// definition as libmxl stores it.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_write_lateness_is_in_the_stored_flow_definition() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "lateness");
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let d = def(0, rate(50, 1), video(64));
    let _w = domain.grain_writer(&d).unwrap();
    let stored: serde_json::Value = serde_json::from_str(&domain.flow_def(&d.id).unwrap()).unwrap();
    let tags = &stored["tags"];
    assert_eq!(
        tags["urn:x-mfdk:write-lateness-ns"],
        serde_json::json!(["48000000"])
    );
    assert_eq!(
        tags["urn:x-mfdk:earliest-commit-ns"],
        serde_json::json!(["30000000"])
    );
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn grains_are_written_in_place_and_read_by_index() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "grains");
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let d = def(0, rate(50, 1), video(64));
    let mut w = domain.grain_writer(&d).unwrap();
    let r = domain.reader(&d.id, Format::Video, rate(50, 1)).unwrap();

    let mut g = w.open(I).unwrap();
    g.payload().fill(0x5a);
    g.commit().unwrap();
    assert_eq!(r.head(), Ok(I));
    let view = r.grain(I).unwrap();
    assert_eq!(view.index, I);
    // v210 at 64 x 4: four lines of 256 bytes.
    assert_eq!(view.payload.len(), 1024);
    assert!(view.payload.iter().all(|&b| b == 0x5a));
    assert_eq!(r.grain(I + 1).unwrap_err(), Failure::TooEarly);

    // A tick the replica cannot prove reads back as INVALID, never absent.
    w.write_invalid(I + 1).unwrap();
    assert_eq!(r.head(), Ok(I + 1));
    assert_eq!(r.grain(I + 1).unwrap_err(), Failure::Invalid);
    // libmxl's own guard did not move on the INVALID commit; the writer's
    // does.
    assert_eq!(
        w.open(I + 1).err(),
        Some(WriteError::Overlap {
            index: I + 1,
            last: I + 1
        })
    );

    // The default 200 ms history at 50p is 10 grains, 9 of them readable.
    for i in I + 2..I + 12 {
        w.open(i).unwrap().commit().unwrap();
    }
    assert_eq!(r.grain(I + 2).unwrap_err(), Failure::TooLate);
    assert!(r.grain(I + 3).is_ok());

    // libmxl writes a reused slot's new index into its header at open,
    // before the commit moves the head.
    let _open = w.open(I + 13).unwrap();
    assert_eq!(
        r.grain(I + 3).unwrap_err(),
        Failure::Stale { found: I + 13 }
    );
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_grain_committed_slice_by_slice_is_partial_until_complete() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "slices");
    let d = def(0, rate(50, 1), video(64));
    let upstream = Upstream::new(&libmxl, &dir, &d);
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let r = domain.reader(&d.id, Format::Video, rate(50, 1)).unwrap();

    // Two of the four lines: libmxl moves the head on a partial commit.
    let mut info = upstream.open(I);
    assert_eq!(info.totalSlices, 4);
    info.validSlices = 2;
    upstream.commit(&info);
    assert_eq!(r.head(), Ok(I));
    let partial = Failure::Partial { valid: 2, total: 4 };
    assert_eq!(r.grain(I).unwrap_err(), partial);
    // The read polls again until the tick is due, and only then degrades.
    assert!(settle(r.grain(I), false, false).is_none());
    assert!(matches!(
        settle(r.grain(I), true, false),
        Some(Slot::Missing(failure)) if failure == partial
    ));

    info.validSlices = 4;
    upstream.commit(&info);
    assert!(matches!(
        settle(r.grain(I), false, false),
        Some(Slot::Ready(view)) if view.payload.len() == 1024
    ));
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_grain_size_past_the_slot_is_malformed_and_never_reused() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "oversized");
    let v = def(0, rate(50, 1), video(64));
    let data = def(1, rate(50, 1), Essence::Data { max_bytes: 32 });
    let (up_v, up_data) = (
        Upstream::new(&libmxl, &dir, &v),
        Upstream::new(&libmxl, &dir, &data),
    );
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let rv = domain.reader(&v.id, Format::Video, rate(50, 1)).unwrap();
    let rd = domain.reader(&data.id, Format::Data, rate(50, 1)).unwrap();

    // Upstreams that commit a grainSize past the slot: 1024 bytes for the
    // video, 4096 for data.
    let mut info = up_v.open(I);
    info.grainSize = 1 << 20;
    info.validSlices = info.totalSlices;
    up_v.commit(&info);
    assert_eq!(
        rv.grain(I).unwrap_err(),
        Failure::Malformed { size: 1 << 20 }
    );
    let mut info = up_data.open(I);
    info.grainSize = 4097;
    info.validSlices = info.totalSlices;
    up_data.commit(&info);
    assert_eq!(rd.grain(I).unwrap_err(), Failure::Malformed { size: 4097 });

    // A slot whose file holds less than the flow's grain size is never
    // mapped for reading.
    let short = def(2, rate(50, 1), video(64));
    let _up_short = Upstream::new(&libmxl, &dir, &short);
    let slot = flow_dir(&dir, &short.id).join("grains/data.3");
    fs::OpenOptions::new()
        .write(true)
        .open(slot)
        .unwrap()
        .set_len(8192 + 100)
        .unwrap();
    let Err(Absent::Mismatch(m)) = domain.reader(&short.id, Format::Video, rate(50, 1)) else {
        panic!("a short slot opened for reading");
    };
    assert_eq!(
        (m.field, m.expected.as_str(), m.found.as_str()),
        ("grain_size", "1024", "100")
    );
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_discrete_flow_without_a_grain_slot_is_refused() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "slotless");
    // The default 200 ms history holds no grain at 1 Hz, and libmxl takes
    // an index's slot modulo the slot count.
    let hz = rate(1, 1);
    let theirs = def(0, hz, Essence::Data { max_bytes: 32 });
    let _upstream = Upstream::new(&libmxl, &dir, &theirs);
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let none = Mismatch {
        field: "grain_count",
        expected: "at least 1".into(),
        found: "0".into(),
    };
    assert_eq!(
        domain.reader(&theirs.id, Format::Data, hz).err(),
        Some(Absent::Mismatch(none.clone()))
    );
    let ours = def(1, hz, Essence::Data { max_bytes: 32 });
    let e = domain.grain_writer(&ours).err().unwrap();
    assert_eq!(
        e,
        Error::Layout {
            flow: ours.id.clone(),
            mismatch: none
        }
    );
    assert_eq!(e.exit_code(), 78);
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_audio_ring_file_of_another_length_is_never_mapped() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "short-ring");
    let d = def(0, rate(48000, 1), Essence::Audio { channels: 2 });
    let _upstream = Upstream::new(&libmxl, &dir, &d);
    let domain = Domain::open(&libmxl, &dir).unwrap();
    assert!(domain.reader(&d.id, Format::Audio, rate(48000, 1)).is_ok());
    // libmxl derives the sample size of a flow it opens from the file's
    // length, so a file shorter than the rings puts them past its end, and
    // a longer one makes its samples wider than 32 bits.
    let channels = flow_dir(&dir, &d.id).join("channels");
    let rings = fs::metadata(&channels).unwrap().len();
    for len in [100, rings + 4] {
        fs::OpenOptions::new()
            .write(true)
            .open(&channels)
            .unwrap()
            .set_len(len)
            .unwrap();
        let Err(Absent::Mismatch(m)) = domain.reader(&d.id, Format::Audio, rate(48000, 1)) else {
            panic!("a ring file of {len} bytes opened for reading");
        };
        assert_eq!(
            (m.field, m.expected, m.found),
            ("ring_size", rings.to_string(), len.to_string())
        );
    }
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_audio_ring_whose_samples_overflow_32_bits_is_never_mapped() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "ring-overflow");
    let d = def(0, rate(48000, 1), Essence::Audio { channels: 1 });
    let _upstream = Upstream::new(&libmxl, &dir, &d);
    let domain = Domain::open(&libmxl, &dir).unwrap();
    // A header whose channels times ring length is 2^62 + 1: libmxl's
    // 32-bit product is 1, so it takes a 4-byte file as a sample size of
    // 4 and puts channel c at c x 4 x bufferLength bytes.
    let (channel_count, buffer_length) = (1_380_655_685u32, 3_340_214_413u32);
    assert_eq!(
        u64::from(channel_count) * u64::from(buffer_length),
        (1 << 62) + 1
    );
    let ring = offset_of!(mxlFlowInfo, config) + offset_of!(mxlFlowConfigInfo, __bindgen_anon_1);
    let header = fs::OpenOptions::new()
        .write(true)
        .open(flow_dir(&dir, &d.id).join("data"))
        .unwrap();
    for (field, value) in [
        (
            offset_of!(mxlContinuousFlowConfigInfo, channelCount),
            channel_count,
        ),
        (
            offset_of!(mxlContinuousFlowConfigInfo, bufferLength),
            buffer_length,
        ),
    ] {
        header
            .write_all_at(&value.to_ne_bytes(), (ring + field) as u64)
            .unwrap();
    }
    fs::OpenOptions::new()
        .write(true)
        .open(flow_dir(&dir, &d.id).join("channels"))
        .unwrap()
        .set_len(4)
        .unwrap();
    let Err(Absent::Mismatch(m)) = domain.reader(&d.id, Format::Audio, rate(48000, 1)) else {
        panic!("a ring of 2^62 + 1 samples opened for reading");
    };
    assert_eq!(
        (m.field, m.expected.as_str(), m.found.as_str()),
        (
            "ring_size",
            "at most 4294967295 samples",
            "1380655685 x 3340214413"
        )
    );
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn staged_grains_are_copied_in_at_commit_in_index_order() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "staged");
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let d = def(0, rate(50, 1), video(64));
    let mut w = domain.grain_writer(&d).unwrap();
    w.stage_depth(2).unwrap();
    w.stage(I).fill(1);
    w.stage(I + 1).fill(2);
    w.commit_staged(I).unwrap();
    w.commit_staged(I + 1).unwrap();
    assert_eq!(
        w.commit_staged(I),
        Err(WriteError::Overlap {
            index: I,
            last: I + 1
        })
    );
    let r = domain.reader(&d.id, Format::Video, rate(50, 1)).unwrap();
    assert!(r.grain(I).unwrap().payload.iter().all(|&b| b == 1));
    assert!(r.grain(I + 1).unwrap().payload.iter().all(|&b| b == 2));
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_data_grain_is_zeroed_and_commits_its_declared_length() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "data");
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let d = def(0, rate(50, 1), Essence::Data { max_bytes: 32 });
    let mut w = domain.grain_writer(&d).unwrap();
    let mut g = w.open(I).unwrap();
    g.payload().fill(0xff);
    g.commit().unwrap();
    // The same slot ten grains on: libmxl resets only its header.
    let mut g = w.open(I + 10).unwrap();
    g.payload()[..4].copy_from_slice(b"abcd");
    g.commit().unwrap();
    let r = domain.reader(&d.id, Format::Data, rate(50, 1)).unwrap();
    let view = r.grain(I + 10).unwrap();
    assert_eq!(view.payload.len(), 32);
    assert_eq!(&view.payload[..4], b"abcd");
    assert!(view.payload[4..].iter().all(|&b| b == 0));
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_event_envelope_round_trips_through_a_data_flow() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "events");
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let d = def(0, rate(25, 1), Essence::Data { max_bytes: 4096 });
    let mut w = domain.grain_writer(&d).unwrap();
    let mut g = w.open(I).unwrap();
    let mut tally = EnvelopeWriter::start(g.payload(), 32, 96);
    tally.push(b"cam 1 on air").unwrap();
    tally.push(b"cam 2 preview").unwrap();
    g.commit().unwrap();
    // A tick without events still carries an envelope.
    let mut g = w.open(I + 1).unwrap();
    EnvelopeWriter::start(g.payload(), 32, 96);
    g.commit().unwrap();

    let r = domain.reader(&d.id, Format::Data, rate(25, 1)).unwrap();
    let view = r.grain(I).unwrap();
    let events: Vec<&[u8]> = Envelope::read(view.payload).unwrap().events().collect();
    assert_eq!(events, [&b"cam 1 on air"[..], &b"cam 2 preview"[..]]);
    assert!(
        Envelope::read(r.grain(I + 1).unwrap().payload)
            .unwrap()
            .is_empty()
    );
}

// A tick's grain stays open in the writer while the tick waits for its
// commit: readers see nothing of it until then.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_grain_held_open_is_readable_only_once_finished() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "open-grain");
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let d = def(0, rate(50, 1), video(64));
    let mut w = domain.grain_writer(&d).unwrap();
    let r = domain.reader(&d.id, Format::Video, rate(50, 1)).unwrap();

    w.begin(I).unwrap();
    assert_eq!(w.held(), Some(I));
    w.payload().unwrap().fill(0x21);
    assert_eq!(r.grain(I).unwrap_err(), Failure::TooEarly);
    w.finish(true).unwrap();
    assert_eq!((w.held(), w.last()), (None, Some(I)));
    assert!(r.grain(I).unwrap().payload.iter().all(|&b| b == 0x21));
    assert!(w.payload().is_none());

    w.begin(I + 1).unwrap();
    w.finish(false).unwrap();
    assert_eq!(r.grain(I + 1).unwrap_err(), Failure::Invalid);
}

// A block rendered off the ring lands in a range that wraps around it.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_block_is_written_across_the_ring_end() {
    struct Block(Vec<u8>);
    impl mfdk_describe::tick::Samples for Block {
        fn channels(&self) -> usize {
            2
        }
        fn channel(&self, channel: usize) -> [&[u8]; 2] {
            let half = self.0.len() / 2;
            [&self.0[channel * half..(channel + 1) * half], &[]]
        }
    }
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "block");
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let d = def(0, rate(48000, 1), Essence::Audio { channels: 2 });
    let mut w = domain.sample_writer(&d).unwrap();
    // SAFETY: both variants of the union are plain integers, so any bytes
    // are a valid value; an audio flow's hold the continuous one.
    let ring = u64::from(unsafe { w.config().__bindgen_anon_1.continuous }.bufferLength);
    // A range of 48 samples whose ring position starts 16 before the end.
    let end = (Z / ring + 1) * ring + 32;
    let bytes: Vec<u8> = (0..2 * 48 * 4).map(|b| b as u8).collect();
    w.write(end - 48..end, &Block(bytes.clone())).unwrap();

    let r = domain.reader(&d.id, Format::Audio, rate(48000, 1)).unwrap();
    let view = r.samples(end - 48..end).unwrap();
    for channel in 0..2 {
        let [x, y] = view.channel(channel);
        assert_eq!((x.len(), y.len()), (16 * 4, 32 * 4), "the range wraps");
        let read: Vec<u8> = x.iter().chain(y).copied().collect();
        assert_eq!(read, bytes[channel * 192..(channel + 1) * 192]);
    }
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_withheld_audio_block_reads_back_as_zeros() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "audio");
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let d = def(0, rate(48000, 1), Essence::Audio { channels: 2 });
    let mut w = domain.sample_writer(&d).unwrap();
    // SAFETY: both variants of the union are plain integers, so any bytes
    // are a valid value; an audio flow's hold the continuous one.
    let ring = u64::from(unsafe { w.config().__bindgen_anon_1.continuous }.bufferLength);
    // Every sample of the ring holds 0x3f first, written in blocks of half
    // the ring, the most libmxl opens at once.
    let mut z = Z;
    let filled = z + ring;
    while z < filled {
        let mut s = w.open(z..z + ring / 2).unwrap();
        for channel in 0..s.channels() {
            for fragment in s.channel(channel) {
                fragment.fill(0x3f);
            }
        }
        s.commit().unwrap();
        z += ring / 2;
    }
    w.write_zeros(z..z + 48).unwrap();
    assert_eq!(
        w.open(z + 42..z + 90).err(),
        Some(WriteError::Overlap {
            index: z + 42,
            last: z + 48
        })
    );

    let r = domain.reader(&d.id, Format::Audio, rate(48000, 1)).unwrap();
    let held = r.samples(z..z + 48).unwrap();
    assert_eq!(held.channels(), 2);
    for channel in 0..2 {
        let [x, y] = held.channel(channel);
        assert_eq!(x.len() + y.len(), 48 * 4);
        assert!(x.iter().chain(y).all(|&b| b == 0));
        let [x, y] = r.samples(z - 48..z).unwrap().channel(channel);
        assert!(x.iter().chain(y).all(|&b| b == 0x3f));
    }
    assert_eq!(r.samples(z + 48..z + 96).err(), Some(Failure::TooEarly));
}

// The first write of a writer that follows another one, at any distance:
// all a reader reaches behind it is the other writer's last samples or
// zeros, never its samples of a ring earlier.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_samples_a_second_writer_skips_read_as_zeros() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "skipped-samples");
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let d = def(0, rate(48000, 1), Essence::Audio { channels: 1 });
    // From none to more than two rings.
    for gap in [0, 1, 480, 7_000, 30_000] {
        let upstream = Upstream::new(&libmxl, &dir, &d);
        let mut w = domain.sample_writer(&d).unwrap();
        let half = w.depth();
        upstream.commit_samples(Z - half, half as usize, Some(0x5a));
        upstream.commit_samples(Z, half as usize, Some(0x5a));
        let r = domain.reader(&d.id, Format::Audio, rate(48000, 1)).unwrap();
        w.written_to(r.head().unwrap());
        let first = Z + gap;
        w.write_zeros(first..first + 48).unwrap();
        let from = first + 48 - half;
        let [a, b] = r.samples(from..first + 48).unwrap().channel(0);
        let left = Z.saturating_sub(from) as usize * 4;
        let bytes = [a, b].concat();
        assert!(bytes[..left].iter().all(|&b| b == 0x5a), "gap {gap}");
        assert!(bytes[left..].iter().all(|&b| b == 0), "gap {gap}");
    }
}

// As for samples: the slots of the skipped indices hold valid grains of a
// ring earlier, which libmxl hands out as good.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_grains_a_second_writer_skips_read_as_invalid() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "skipped-grains");
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let d = def(0, rate(50, 1), video(64));
    for gap in [1, 3, 40] {
        let upstream = Upstream::new(&libmxl, &dir, &d);
        let mut w = domain.grain_writer(&d).unwrap();
        for index in I - w.depth()..=I {
            let mut info = upstream.open(index);
            info.validSlices = info.totalSlices;
            upstream.commit(&info);
        }
        let r = domain.reader(&d.id, Format::Video, rate(50, 1)).unwrap();
        w.written_to(r.head().unwrap());
        let first = I + 1 + gap;
        w.write_invalid(first).unwrap();
        for index in first + 1 - w.depth()..=first {
            let good = r.grain(index).map(|_| ());
            let expected = if index <= I {
                Ok(())
            } else {
                Err(Failure::Invalid)
            };
            assert_eq!(good, expected, "gap {gap}, grain {index}");
        }
    }
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
#[expect(
    clippy::reversed_empty_ranges,
    reason = "the range is empty on purpose"
)]
fn a_sample_range_libmxl_cannot_place_is_never_read() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "bad-read");
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let d = def(0, rate(48000, 1), Essence::Audio { channels: 2 });
    let mut w = domain.sample_writer(&d).unwrap();
    w.write_zeros(Z..Z + 48).unwrap();
    let r = domain.reader(&d.id, Format::Audio, rate(48000, 1)).unwrap();
    // libmxl answers an empty range at the head with a first fragment from
    // there to the ring's end and a second of a wrapped length.
    for range in [Z + 48..Z + 48, Z + 48..Z] {
        assert_eq!(
            r.samples(range.clone()).err(),
            Some(Failure::BadRange {
                start: range.start,
                end: range.end
            })
        );
    }
    // A head a sample below u64::MAX, which libmxl's own writer reaches. At
    // 48 kHz the ring is not a power of two, so a range ending there gets
    // a start offset past its end offset and a second fragment of a wrapped
    // length.
    let near_max = def(1, rate(48000, 1), Essence::Audio { channels: 2 });
    let upstream = Upstream::new(&libmxl, &dir, &near_max);
    upstream.commit_samples(u64::MAX - 1, 1, None);
    let r = domain
        .reader(&near_max.id, Format::Audio, rate(48000, 1))
        .unwrap();
    assert_eq!(r.head(), Ok(u64::MAX - 1));
    assert_eq!(
        r.samples(u64::MAX - 2..u64::MAX - 1).err(),
        Some(Failure::BadRange {
            start: u64::MAX - 2,
            end: u64::MAX - 1
        })
    );
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
#[expect(
    clippy::reversed_empty_ranges,
    reason = "the range is empty on purpose"
)]
fn a_sample_range_libmxl_cannot_place_is_never_opened() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "bad-open");
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let d = def(0, rate(48000, 1), Essence::Audio { channels: 2 });
    let mut w = domain.sample_writer(&d).unwrap();
    // libmxl opens the last of these with a second fragment of 2^64 - 4
    // bytes.
    for range in [Z..Z, Z + 48..Z, u64::MAX - 1..u64::MAX] {
        assert_eq!(
            w.open(range.clone()).err(),
            Some(WriteError::BadRange {
                start: range.start,
                end: range.end
            })
        );
    }
    assert_eq!(w.last(), None);
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_sample_range_libmxl_cannot_place_is_never_zeroed() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "bad-zeros");
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let d = def(0, rate(48000, 1), Essence::Audio { channels: 2 });
    let mut w = domain.sample_writer(&d).unwrap();
    w.write_zeros(Z..Z + 48).unwrap();
    // Zeroing libmxl's fragments of an empty range past the last one
    // committed, or of a range ending a sample below u64::MAX, writes past
    // the ring.
    for range in [Z + 96..Z + 96, u64::MAX - 2..u64::MAX - 1] {
        assert_eq!(
            w.write_zeros(range.clone()),
            Err(WriteError::BadRange {
                start: range.start,
                end: range.end
            })
        );
    }
    assert_eq!(w.last(), Some(Z + 48));
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_sample_api_never_hands_libmxl_a_range_it_cannot_place() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "ranges");
    let domain = Domain::open(&libmxl, &dir).unwrap();
    // Indices anywhere, and on both sides of every bound a ring of up to
    // 2^17 samples sets: u64::MAX less the ring, the epoch, and 0.
    let index = || {
        prop_oneof![
            any::<u64>(),
            (0..1u64 << 17).prop_map(|d| u64::MAX - d),
            (0..1u64 << 17).prop_map(|d| Z + d),
            0..1u64 << 17,
        ]
    };
    // A sample rate sets the ring: 400 ms of samples rounded up to 1024.
    // Half the cases take an end drawn from the start, within half the ring
    // and below the bound, so the in-range write and read run in them.
    let strategy = (
        index(),
        index(),
        1u32..=16,
        3i64..=192_000,
        any::<bool>(),
        any::<u64>(),
    );
    let mut runner = TestRunner::new(Config {
        cases: 64,
        failure_persistence: None,
        ..Config::default()
    });
    let slot = Cell::new(0);
    let touched = Cell::new(0);
    runner
        .run(&strategy, |(start, end, channels, hz, near, pick)| {
            slot.set(slot.get() + 1);
            let d = def(slot.get(), rate(hz, 1), Essence::Audio { channels });
            let mut w = domain.sample_writer(&d).unwrap();
            let r = domain.reader(&d.id, Format::Audio, d.rate).unwrap();
            // SAFETY: both variants of the union are plain integers, so any
            // bytes are a valid value; an audio flow's hold the continuous
            // one.
            let ring = u64::from(unsafe { w.config().__bindgen_anon_1.continuous }.bufferLength);
            let (start, end) = if near {
                let start = start % (u64::MAX - ring - ring / 2);
                (start, start + 1 + pick % (ring / 2))
            } else {
                (start, end)
            };
            if start >= end || end > u64::MAX - ring {
                let (read, write) = (
                    Failure::BadRange { start, end },
                    WriteError::BadRange { start, end },
                );
                prop_assert_eq!(w.open(start..end).err(), Some(write.clone()));
                prop_assert_eq!(w.write_zeros(start..end), Err(write));
                prop_assert_eq!(r.samples(start..end).err(), Some(read));
                prop_assert_eq!(w.last(), None);
                return Ok(());
            }
            // libmxl opens at most half the ring.
            let count = end - start;
            if count > ring / 2 {
                let refused = WriteError::Mxl(Error::Mxl {
                    call: "mxlFlowWriterOpenSamples",
                    status: MXL_ERR_INVALID_ARG,
                });
                prop_assert_eq!(w.write_zeros(start..end), Err(refused));
                prop_assert_eq!(r.samples(start..end).err(), Some(Failure::TooEarly));
                return Ok(());
            }
            // Every byte of both fragments of every channel is touched.
            touched.set(touched.get() + 1);
            prop_assert_eq!(w.write_zeros(start..end), Ok(()));
            let view = r.samples(start..end).unwrap();
            prop_assert_eq!(view.channels(), channels as usize);
            for channel in 0..view.channels() {
                let [a, b] = view.channel(channel);
                prop_assert_eq!((a.len() + b.len()) as u64, 4 * count);
                prop_assert!(a.iter().chain(b).all(|&byte| byte == 0));
            }
            Ok(())
        })
        .unwrap();
    assert!(touched.get() > 0, "no case reached the in-range branch");
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_second_writer_and_another_definition_are_refused() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "twice");
    let d = def(0, rate(50, 1), video(64));
    // Another writer holds the flow.
    let _upstream = Upstream::new(&libmxl, &dir, &d);
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let e = domain
        .grain_writer(&def(0, rate(50, 1), video(96)))
        .err()
        .unwrap();
    assert_eq!(
        e,
        Error::Definition {
            flow: d.id.clone(),
            fields: vec!["components".into(), "frame_width".into()]
        }
    );
    assert_eq!(e.exit_code(), 78);
    // Another write lateness alone is the same flow, taken over; the
    // process then holds it.
    let moved = FlowDef {
        lateness: Some((60_000_000, 40_000_000)),
        its_shift: Vec::new(),
        ordered_merge: false,
        ..d.clone()
    };
    let _taken = domain.grain_writer(&moved).unwrap();
    let e = domain.grain_writer(&d).err().unwrap();
    assert_eq!(e, Error::SecondWriter { flow: d.id.clone() });
    assert_eq!(e.exit_code(), 70);

    let own = def(1, rate(50, 1), video(64));
    let _w = domain.grain_writer(&own).unwrap();
    let e = domain.grain_writer(&own).err().unwrap();
    assert_eq!(
        e,
        Error::SecondWriter {
            flow: own.id.clone()
        }
    );
    assert_eq!(e.exit_code(), 70);
    // One writer per flow in the process, whichever Domain opens it.
    let other = Domain::open(&libmxl, &dir).unwrap();
    assert_eq!(
        other.grain_writer(&own).err(),
        Some(Error::SecondWriter {
            flow: own.id.clone()
        })
    );
    // No refusal removed a flow.
    assert!(flow_dir(&dir, &d.id).exists() && flow_dir(&dir, &own.id).exists());
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn releasing_its_writer_removes_an_own_flow() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "release");
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let d = def(1, rate(50, 1), video(64));
    let w = domain.grain_writer(&d).unwrap();
    assert!(flow_dir(&dir, &d.id).exists());
    drop(w);
    assert!(!flow_dir(&dir, &d.id).exists());
}

/// Run in a child process by the collection tests, on the domain in
/// `MFDK_MXL_DOMAIN`. `MFDK_MXL_CHILD=crash:<slot>` creates that slot's
/// member flow and exits without releasing it, as a crash does;
/// `hold:<slot>` creates it, prints `held` and releases it when its stdin
/// closes; `collect` collects the domain's stale flows.
#[test]
#[ignore = "a helper of other tests"]
fn child() {
    let (Some(dir), Ok(task)) = (env::var_os("MFDK_MXL_DOMAIN"), env::var("MFDK_MXL_CHILD")) else {
        return;
    };
    let libmxl = libmxl();
    let domain = Domain::open(&libmxl, Path::new(&dir)).unwrap();
    if task == "collect" {
        domain.collect_stale().unwrap();
        return;
    }
    let (task, slot) = task.split_once(':').unwrap();
    let w = domain
        .grain_writer(&def(slot.parse().unwrap(), rate(50, 1), video(64)))
        .unwrap();
    if task == "hold" {
        println!("held");
        io::stdin().read_to_end(&mut Vec::new()).unwrap();
        return;
    }
    std::mem::forget(w);
    // SAFETY: _exit ends the process without running any destructor, as a
    // crash does.
    unsafe { libc::_exit(0) };
}

/// Runs [`child`] with `task` on the domain `dir`: as this process, or
/// under a uid from a [`shared_copy`].
fn run_child(dir: &Path, task: &str, under: Option<(u32, &Path)>) {
    let status = child_command(dir, task, under).status().unwrap();
    assert!(status.success(), "child {task} failed");
}

/// The command that runs [`child`] with `task` on the domain `dir`.
fn child_command(dir: &Path, task: &str, under: Option<(u32, &Path)>) -> Command {
    let mut child = match under {
        None => Command::new(env::current_exe().unwrap()),
        Some((uid, shared)) => {
            let mut child = Command::new(shared.join("test"));
            child
                .uid(uid)
                .gid(uid)
                .current_dir(shared)
                .env("MFDK_DOMAIN_RUNTIME", shared);
            child
        }
    };
    child
        .args(["--exact", "child", "--include-ignored", "--nocapture"])
        .env("MFDK_MXL_DOMAIN", dir)
        .env("MFDK_MXL_CHILD", task);
    child
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_crashed_writers_flow_is_collected_at_start() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "crash");
    run_child(&dir, "crash:2", None);
    let d = def(2, rate(50, 1), video(64));
    assert!(flow_dir(&dir, &d.id).exists(), "the child left no flow");

    let domain = Domain::open(&libmxl, &dir).unwrap();
    domain.collect_stale().unwrap();
    assert!(!flow_dir(&dir, &d.id).exists());
    assert!(domain.grain_writer(&d).is_ok());
}

// A flow another process holds a writer of, committing nothing, survives
// collection. With the same definition it is taken over: the process
// writes it as a second writer, and keeps it once the other writer left.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_flow_another_process_holds_survives_collection_and_is_taken_over() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "held");
    let mut holder = child_command(&dir, "hold:5", None)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(holder.stdout.take().unwrap());
    let mut line = String::new();
    while !line.trim_end().ends_with("held") {
        line.clear();
        assert_ne!(
            out.read_line(&mut line).unwrap(),
            0,
            "the child holds no writer"
        );
    }
    let d = def(5, rate(50, 1), video(64));

    let domain = Domain::open(&libmxl, &dir).unwrap();
    domain.collect_stale().unwrap();
    assert!(flow_dir(&dir, &d.id).exists(), "collected a held flow");
    // Another definition stays a configuration error.
    let other = domain.grain_writer(&def(5, rate(50, 1), video(96))).err();
    assert_eq!(other.map(|e| e.exit_code()), Some(78));
    // So does the flow of a writer that is no MFDK output, of equal media:
    // it holds no tag and its label is not this output's. An older release
    // of this output labelled it alike.
    let output = |function: &str| FlowDef {
        label: Label {
            text: "Studio 1".into(),
            function: Some(function.into()),
        },
        ..d.clone()
    };
    match domain.grain_writer(&output("gain out")).err() {
        Some(Error::Definition { fields, .. }) => assert_eq!(fields, ["label"]),
        other => panic!("{other:?}"),
    }
    let mut w = domain.grain_writer(&output(&d.label.text)).unwrap();
    let r = domain.reader(&d.id, Format::Video, rate(50, 1)).unwrap();
    let mut grain = w.open(I).unwrap();
    grain.payload().fill(0x5a);
    grain.commit().unwrap();
    assert_eq!(r.head(), Ok(I));
    assert!(r.grain(I).unwrap().payload.iter().all(|&b| b == 0x5a));

    // Released by the other process, the flow stays this one's.
    drop(holder.stdin.take());
    io::copy(&mut out, &mut io::sink()).unwrap();
    assert!(holder.wait().unwrap().success(), "the child failed");
    assert!(
        flow_dir(&dir, &d.id).exists(),
        "the flow left with the child"
    );
    w.write_invalid(I + 1).unwrap();
    assert_eq!(r.head(), Ok(I + 1));
    drop((r, w));
    assert!(!flow_dir(&dir, &d.id).exists());
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME, and root"]
fn collection_leaves_another_uids_stale_flow() {
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    assert_eq!(euid, 0, "starts its children under other uids, as root");
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "uids");
    fs::set_permissions(&*dir, fs::Permissions::from_mode(0o1777)).unwrap();
    let shared = shared_copy("uids");
    // Two unprivileged uids, neither holding CAP_FOWNER, each leave a
    // flow as a crashed writer.
    let (own, other) = (Some((65532, &*shared)), Some((65533, &*shared)));
    run_child(&dir, "crash:3", own);
    run_child(&dir, "crash:4", other);
    let (mine, theirs) = (member_flow_id(OUTPUT, 3), member_flow_id(OUTPUT, 4));
    assert!(flow_dir(&dir, &mine).exists() && flow_dir(&dir, &theirs).exists());

    run_child(&dir, "collect", own);
    assert!(!flow_dir(&dir, &mine).exists());
    assert!(
        flow_dir(&dir, &theirs).exists(),
        "collected another uid's flow"
    );
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_input_flow_at_another_rate_or_format_is_absent() {
    let libmxl = libmxl();
    let dir = domain_dir(&libmxl, "mismatch");
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let d = def(0, rate(25, 1), video(64));
    let _w = domain.grain_writer(&d).unwrap();
    let Err(Absent::Mismatch(m)) = domain.reader(&d.id, Format::Video, rate(50, 1)) else {
        panic!("a 25p flow read on a 50p domain");
    };
    assert_eq!((m.field, m.found.as_str()), ("grain_rate", "25/1"));
    let Err(Absent::Mismatch(m)) = domain.reader(&d.id, Format::Data, rate(25, 1)) else {
        panic!("a video flow read as data");
    };
    assert_eq!(m.field, "format");
    assert!(domain.reader(&d.id, Format::Video, rate(25, 1)).is_ok());
    assert_eq!(
        domain
            .reader(&member_flow_id(OUTPUT, 9), Format::Video, rate(25, 1))
            .err(),
        Some(Absent::NotFound)
    );
}
