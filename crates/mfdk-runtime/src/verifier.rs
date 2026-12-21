//! The verifier: hashes each unit a replica committed, read back from its
//! member flows off RT, for the reports its contact core sends.
//!
//! A grain is hashed once its tick is committed. An audio page is hashed
//! once the tick that holds its last sample is, and only when every tick
//! that holds one of its samples was committed before: a withheld tick
//! wrote zeros, which no peer that committed the page holds. A unit is
//! read again after it is hashed, and its hash is kept only when the
//! read still finds it: a writer that reopened the grain slot or reached
//! the samples again meanwhile left bytes of neither index. A unit that
//! does not read back is not recorded, and waits as one no peer reported.
//! An L2 output is not hashed at all: its replicas compute alike, not bit
//! for bit.
//!
//! ```text
//! lane --committed tick--> supervisor --tick--> verifier
//! verifier --reads its member flows--> verify::{video, audio, data}
//!          --UnitRecord--> Contact::record_unit --> reports to peers
//! ```

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering, fence};

use mfdk_mxl::domain::{Absent, Domain};
use mfdk_mxl::flow::{Essence, Format, Scan};
use mfdk_mxl::read::Reader;
use mfdk_replica::baseline::PAGE;
use mfdk_replica::report::UnitRecord;
use mfdk_replica::verify;
use mfdk_rt::lane::Content;
use mfdk_time::{IndexMath, Rate};
use serde_json::Value;

/// What the verifier hashes of one output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hashed {
    /// Grains of `lines` lines, a frame's or an interlaced field's:
    /// sampled, or each whole under `full`.
    Video {
        lines: usize,
        interlaced: bool,
        full: bool,
    },
    /// Pages of [`PAGE`] samples per channel.
    Audio,
    /// Grains, up to their first `max_bytes`.
    Data { max_bytes: usize },
}

impl Hashed {
    /// What an output of `essence` hashes, by its descriptor entry
    /// `entry`: nothing at L2, whose replicas' content is not equal bit
    /// for bit, and every video grain whole under `verify: full`.
    pub fn of(essence: &Essence, entry: &Value) -> Option<Hashed> {
        if entry["identity"] == "L2" {
            return None;
        }
        Some(match *essence {
            Essence::Video { height, scan, .. } => Hashed::Video {
                lines: match scan {
                    Scan::Progressive => height,
                    Scan::Tff | Scan::Bff => height / 2,
                } as usize,
                interlaced: scan != Scan::Progressive,
                full: entry["verify"] == "full",
            },
            Essence::Audio { .. } => Hashed::Audio,
            Essence::Data { max_bytes } => Hashed::Data {
                max_bytes: max_bytes as usize,
            },
        })
    }

    /// The hash of grain `tick` of a video or data output from its
    /// `payload`, and whether it covers the grain whole: a video grain
    /// does under `verify: full` or when it is the first of its TAI
    /// second, `whole_second`. `None` for audio, and for a video payload
    /// shorter than its lines.
    pub fn grain(
        self,
        seed: u64,
        tick: u64,
        whole_second: bool,
        payload: &[u8],
    ) -> Option<(u64, bool)> {
        let header = header(tick, payload);
        match self {
            Hashed::Video { lines, full, .. } => {
                let whole = full || whole_second;
                let stride = payload.len() / lines.max(1);
                let hash = verify::video(seed, tick, whole, &header, payload, stride, lines)?;
                Some((hash, whole))
            }
            Hashed::Data { max_bytes } => Some((verify::data(&header, payload, max_bytes), true)),
            Hashed::Audio => None,
        }
    }

    fn format(self) -> Format {
        match self {
            Hashed::Video { .. } => Format::Video,
            Hashed::Audio => Format::Audio,
            Hashed::Data { .. } => Format::Data,
        }
    }

    /// The grain rate of a member flow the lane created at `rate`: libmxl
    /// takes an interlaced video flow's rate as the frame rate and runs
    /// the flow at the field rate.
    fn grain_rate(self, rate: Rate) -> Rate {
        match self {
            Hashed::Video {
                interlaced: true, ..
            } => Rate::new(2 * rate.numerator(), rate.denominator()).unwrap_or(rate),
            _ => rate,
        }
    }
}

/// One output of a replica, in the lane's order.
#[derive(Debug)]
pub struct Output {
    /// Its member flow.
    pub flow: String,
    /// What the verifier hashes of it; nothing at L2.
    pub hashed: Option<Hashed>,
    /// Set once the lane found another writer of the member flow, whose
    /// grains it holds from then on: no unit of it is recorded after.
    pub foreign: AtomicBool,
}

/// Hashes the units of a replica's outputs from its member flows.
pub struct Verifier<'d, 'l, M> {
    /// Each output hashed: its place in the lane's order, its reader,
    /// what is hashed and [`Output::foreign`].
    outputs: Vec<(u16, Reader<'d, 'l>, Hashed, &'d AtomicBool)>,
    math: M,
    rate: Rate,
    block: u64,
    seed: u64,
    /// The committed ticks an audio page not hashed yet may hold.
    committed: BTreeSet<u64>,
}

impl<'d, 'l, M: IndexMath> Verifier<'d, 'l, M> {
    /// Opens a reader on the member flow of each output hashed, for ticks
    /// of `block` at the domain's `rate`, the rate the lane created each
    /// flow at. `seed` draws the lines of a sampled video grain, alike on
    /// every replica. Also the flows that did not open, and why: their
    /// units are not hashed.
    pub fn open(
        domain: &'d Domain<'l>,
        outputs: &'d [Output],
        math: M,
        (rate, block): (Rate, u64),
        seed: u64,
    ) -> (Self, Vec<(&'d str, Absent)>) {
        let mut absent = Vec::new();
        let mut hashed = Vec::new();
        for (index, o) in (0u16..).zip(outputs) {
            let Some(h) = o.hashed else {
                continue;
            };
            match domain.reader(&o.flow, h.format(), h.grain_rate(rate)) {
                Ok(reader) => hashed.push((index, reader, h, &o.foreign)),
                Err(why) => absent.push((o.flow.as_str(), why)),
            }
        }
        let verifier = Verifier {
            outputs: hashed,
            math,
            rate,
            block,
            seed,
            committed: BTreeSet::new(),
        };
        (verifier, absent)
    }

    /// Hands `record` the hash of each unit tick `tick`, committed,
    /// completes on each output, for a tick that applied no commands.
    pub fn committed(&mut self, tick: u64, record: impl FnMut(UnitRecord)) {
        self.committed_with(tick, 0, record);
    }

    pub(crate) fn committed_with(
        &mut self,
        tick: u64,
        fingerprint: u64,
        mut record: impl FnMut(UnitRecord),
    ) {
        self.committed.insert(tick);
        for (output, reader, hashed, foreign) in &self.outputs {
            if foreign.load(Ordering::Acquire) {
                continue;
            }
            let mut put = |unit, hash, whole| {
                record(UnitRecord {
                    output: *output,
                    unit,
                    hash,
                    fingerprint,
                    whole,
                })
            };
            match *hashed {
                Hashed::Video { .. } | Hashed::Data { .. } => {
                    let Ok(grain) = reader.grain(tick) else {
                        continue;
                    };
                    let second = verify::whole_second(&self.math, self.rate, tick);
                    if let Some((hash, whole)) =
                        hashed.grain(self.seed, tick, second, grain.payload)
                        && still(|| reader.grain(tick))
                    {
                        put(tick, hash, whole);
                    }
                }
                Hashed::Audio => {
                    for (page, first) in pages(tick, self.block) {
                        let held = (first..tick).all(|k| self.committed.contains(&k));
                        if let Some(hash) = held.then(|| page_hash(reader, page)).flatten() {
                            put(page, hash, true);
                        }
                    }
                }
            }
        }
        // A page spans at most this many ticks before its last.
        let span = PAGE.div_ceil(self.block) + 1;
        let newest = self.committed.last().copied().unwrap_or(tick);
        self.committed = self.committed.split_off(&newest.saturating_sub(span));
    }
}

/// Hashes the units of the ticks a replica withholds in shadow, from what
/// `process` computed ([`Fence::withheld`]), on the thread that withholds
/// them: such a tick is written INVALID or as zeros, so its member flow
/// holds nothing to read back. An audio page is hashed once a tick that
/// holds its last sample is shown, and only when every tick that
/// holds one of its samples was, in order. Nothing is allocated past
/// [`Shadow::new`].
///
/// [`Fence::withheld`]: mfdk_rt::lane::Fence::withheld
pub struct Shadow {
    /// Each output's [`Hashed`], in the lane's order.
    hashed: Vec<Option<Hashed>>,
    seed: u64,
    rate: Rate,
    /// Per output, the audio page being hashed: the next sample it takes
    /// and its hash so far.
    pages: Vec<Option<(u64, verify::Page)>>,
}

impl Shadow {
    /// The hasher of outputs that hash as `hashed` says, in the lane's
    /// order, with the instance seed `seed` and the domain rate `rate`
    /// ([`Verifier::open`]).
    pub fn new(hashed: Vec<Option<Hashed>>, seed: u64, rate: Rate) -> Shadow {
        let pages = hashed.iter().map(|_| None).collect();
        Shadow {
            hashed,
            seed,
            rate,
            pages,
        }
    }

    /// The domain rate: a grain at the first tick of a TAI second at it
    /// is hashed whole ([`verify::whole_second`]).
    pub fn rate(&self) -> Rate {
        self.rate
    }

    /// Whether output `output` is hashed: not at L2.
    pub fn hashes(&self, output: usize) -> bool {
        self.hashed.get(output).is_some_and(Option::is_some)
    }

    /// Hands `record` the hash of each unit output `output`'s `content` of
    /// tick `tick` completes. `whole_second` is whether the tick is the
    /// first grain of its TAI second ([`Hashed::grain`]). An audio tick's
    /// samples are numbered from `tick` times their count, as the lane
    /// writes them.
    pub fn unit(
        &mut self,
        tick: u64,
        whole_second: bool,
        output: usize,
        content: Content<'_>,
        record: impl FnMut(UnitRecord),
    ) {
        self.unit_with(tick, 0, whole_second, output, content, record);
    }

    pub(crate) fn unit_with(
        &mut self,
        tick: u64,
        fingerprint: u64,
        whole_second: bool,
        output: usize,
        content: Content<'_>,
        mut record: impl FnMut(UnitRecord),
    ) {
        let Some(hashed) = self.hashed.get(output).copied().flatten() else {
            return;
        };
        let put = |unit, hash, whole| UnitRecord {
            output: output as u16,
            unit,
            hash,
            fingerprint,
            whole,
        };
        match content {
            Content::Grain(payload) => {
                if let Some((hash, whole)) = hashed.grain(self.seed, tick, whole_second, payload) {
                    record(put(tick, hash, whole));
                }
            }
            Content::Samples { bytes, channels } if hashed == Hashed::Audio => {
                let n = (bytes.len() / 4 / channels.max(1)) as u64;
                let page = &mut self.pages[output];
                for i in 0..n {
                    let s = tick * n + i;
                    if s.is_multiple_of(PAGE) {
                        *page = Some((s, verify::Page::default()));
                    }
                    let Some((next, hash)) = page.as_mut().filter(|(next, _)| *next == s) else {
                        *page = None;
                        continue;
                    };
                    let at = |c: usize| (c * n as usize + i as usize) * 4;
                    hash.sample((0..channels).map(|c| {
                        f32::from_ne_bytes(bytes[at(c)..at(c) + 4].try_into().expect("four"))
                    }));
                    *next += 1;
                    if next.is_multiple_of(PAGE)
                        && let Some((_, hash)) = page.take()
                    {
                        record(put(s / PAGE, hash.digest(), true));
                    }
                }
            }
            Content::Samples { .. } => {}
        }
    }
}

/// Whether `read`, made after the bytes it returns were hashed, still
/// succeeds: a writer that opened the grain slot for a later index, or
/// reached the samples a ring on, changed them under the hash.
fn still<T, E>(read: impl FnOnce() -> Result<T, E>) -> bool {
    // Keeps the reads of the hashed bytes before this read.
    fence(Ordering::Acquire);
    read().is_ok()
}

/// The header fields a grain's hash covers: its index and its length.
fn header(index: u64, payload: &[u8]) -> [u8; 16] {
    let mut h = [0; 16];
    h[..8].copy_from_slice(&index.to_le_bytes());
    h[8..].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    h
}

/// The audio pages whose last sample tick `tick` of `block` samples
/// holds, each with the tick that holds its first sample.
fn pages(tick: u64, block: u64) -> impl Iterator<Item = (u64, u64)> {
    let ends = |t: u64| t.checked_mul(block).map_or(0, |s| s / PAGE);
    (ends(tick)..ends(tick.saturating_add(1))).map(move |page| (page, page * PAGE / block))
}

/// The hash of audio page `page`, `None` when it does not read.
fn page_hash(reader: &Reader<'_, '_>, page: u64) -> Option<u64> {
    let range = page * PAGE..(page + 1) * PAGE;
    let view = reader.samples(range.clone()).ok()?;
    let channels: Vec<Vec<f32>> = (0..view.channels())
        .map(|c| {
            let [a, b] = view.channel(c);
            let (a, _) = a.as_chunks::<4>();
            let (b, _) = b.as_chunks::<4>();
            a.iter().chain(b).map(|s| f32::from_ne_bytes(*s)).collect()
        })
        .collect();
    let channels: Vec<&[f32]> = channels.iter().map(Vec::as_slice).collect();
    let hash = verify::audio(&channels)?;
    still(|| reader.samples(range)).then_some(hash)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;
    use std::{env, fs};

    use mfdk_mxl::flow::FlowDef;
    use mfdk_mxl::member_flow_id;
    use mfdk_time::Mxl;
    use mxl_sys::Libmxl;
    use serde_json::json;

    use super::*;

    const SEED: u64 = 0x5eed;

    pub(crate) fn libmxl() -> Libmxl {
        let runtime = env::var_os("MFDK_DOMAIN_RUNTIME").expect("a runtime prefix");
        // SAFETY: the path names libmxl, whose initialisers need nothing
        // from the caller.
        unsafe { Libmxl::new(PathBuf::from(runtime).join("lib/libmxl.so.1")) }.unwrap()
    }

    /// An empty domain directory, removed when dropped.
    pub(crate) struct Dir(pub(crate) PathBuf);

    impl Dir {
        pub(crate) fn new(name: &str) -> Dir {
            let dir = PathBuf::from(format!(
                "/dev/shm/mfdk-verifier-{}-{name}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Dir(dir)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn def(slot: u32, rate: Rate, essence: Essence) -> FlowDef {
        FlowDef {
            id: member_flow_id("3f2d1c6a-5b4e-4d7f-8a9b-0c1d2e3f4a5b", slot),
            label: "out".into(),
            group_hint: "test:out".into(),
            lateness: None,
            its_shift: Vec::new(),
            rate,
            essence,
        }
    }

    pub(crate) fn video(rate: Rate, slot: u32, height: u32, scan: Scan) -> FlowDef {
        let essence = Essence::Video {
            media_type: "video/v210".into(),
            width: 96,
            height,
            scan,
            colorspace: "BT709".into(),
            transfer: "SDR".into(),
        };
        def(slot, rate, essence)
    }

    // An audio page withheld in shadow hashes as the verifier hashes it
    // committed, once every tick that holds one of its samples was shown
    // in order: a page entered midway, or one with a tick missing,
    // is not recorded.
    #[test]
    fn a_shadow_page_hashes_as_a_committed_one() {
        let block = 256;
        let sample = |c: u64, s: u64| (c * 10_000 + s) as f32;
        let tick = |k: u64| -> Vec<u8> {
            (0..2)
                .flat_map(|c| (k * block..(k + 1) * block).map(move |s| sample(c, s)))
                .flat_map(f32::to_ne_bytes)
                .collect()
        };
        let mut shadow = Shadow::new(
            vec![None, Some(Hashed::Audio)],
            SEED,
            Rate::new(48_000, 1).unwrap(),
        );
        let mut records = Vec::new();
        let ticks = (2..12).filter(|&k| k != 9);
        for k in ticks {
            let bytes = tick(k);
            let content = Content::Samples {
                bytes: &bytes,
                channels: 2,
            };
            shadow.unit(k, false, 0, content, |r| records.push(r));
            shadow.unit(k, false, 1, content, |r| records.push(r));
        }
        let page: Vec<Vec<f32>> = (0..2)
            .map(|c| (PAGE..2 * PAGE).map(|s| sample(c, s)).collect())
            .collect();
        let channels: Vec<&[f32]> = page.iter().map(Vec::as_slice).collect();
        let expected = UnitRecord {
            output: 1,
            unit: 1,
            hash: verify::audio(&channels).unwrap(),
            fingerprint: 0,
            whole: true,
        };
        assert_eq!(records, [expected]);
    }

    /// Each flow of `defs` as an output of the descriptor entry given.
    fn outputs(defs: &[(&FlowDef, Value)]) -> Vec<Output> {
        let output = |(def, entry): &(&FlowDef, Value)| Output {
            flow: def.id.clone(),
            hashed: Hashed::of(&def.essence, entry),
            foreign: AtomicBool::new(false),
        };
        defs.iter().map(output).collect()
    }

    /// A verifier of `outputs`, every one of which opens.
    fn open<'d, 'l>(
        domain: &'d Domain<'l>,
        outputs: &'d [Output],
        math: Mxl<'l>,
        at: (Rate, u64),
    ) -> Verifier<'d, 'l, Mxl<'l>> {
        let (v, absent) = Verifier::open(domain, outputs, math, at, SEED);
        assert!(absent.is_empty(), "{absent:?}");
        v
    }

    fn records(v: &mut Verifier<'_, '_, Mxl<'_>>, tick: u64) -> Vec<UnitRecord> {
        let mut records = Vec::new();
        v.committed_with(tick, 37, |r| records.push(r));
        records
    }

    /// Writes grain `tick` of `w`, byte `i` of its payload `i ^ tick ^ n`.
    fn write(w: &mut mfdk_mxl::write::GrainWriter<'_, '_>, tick: u64, n: u8, valid: bool) {
        let mut grain = w.open(tick).unwrap();
        for (i, b) in grain.payload().iter_mut().enumerate() {
            *b = (i as u64 ^ tick) as u8 ^ n;
        }
        if valid {
            grain.commit().unwrap();
        } else {
            grain.commit_invalid().unwrap();
        }
    }

    /// What [`write`] wrote, `len` bytes.
    fn written(tick: u64, n: u8, len: usize) -> Vec<u8> {
        (0..len).map(|i| (i as u64 ^ tick) as u8 ^ n).collect()
    }

    /// The header fields of grain `tick` of `len` bytes.
    fn head(tick: u64, len: usize) -> Vec<u8> {
        let mut h = tick.to_le_bytes().to_vec();
        h.extend((len as u64).to_le_bytes());
        h
    }

    // An output's descriptor entry says what is hashed of it: nothing at
    // L2, sampled video lines unless `verify: full`, a field's lines for
    // interlaced video, read at the field rate libmxl runs the flow at.
    #[test]
    fn the_descriptor_entry_says_what_is_hashed() {
        let rate = Rate::new(25, 1).unwrap();
        let tff = video(rate, 0, 1080, Scan::Tff).essence;
        let data = Essence::Data { max_bytes: 16 };
        let l3 = json!({"identity": "L3"});
        assert_eq!(Hashed::of(&tff, &json!({"identity": "L2"})), None);
        assert_eq!(Hashed::of(&data, &json!({"identity": "L2"})), None);
        let sampled = Hashed::of(&tff, &l3).unwrap();
        assert_eq!(
            sampled,
            Hashed::Video {
                lines: 540,
                interlaced: true,
                full: false
            }
        );
        let full = json!({"identity": "L3", "verify": "full"});
        assert!(matches!(
            Hashed::of(&tff, &full),
            Some(Hashed::Video { full: true, .. })
        ));
        assert_eq!(sampled.grain_rate(rate), Rate::new(50, 1).unwrap());
        let progressive = video(rate, 0, 1080, Scan::Progressive).essence;
        let progressive = Hashed::of(&progressive, &l3).unwrap();
        assert_eq!(progressive.grain_rate(rate), rate);
        assert_eq!(Hashed::of(&data, &l3), Some(Hashed::Data { max_bytes: 16 }));
    }

    // A committed grain is hashed as the replica's peers hash it: its
    // index and length, then sampled lines or the whole grain, a data
    // grain's first maxBytes. A grain written INVALID, as a withheld tick
    // is, records nothing, and neither does an output once the lane found
    // another writer of its member flow.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn a_committed_grain_is_hashed_from_its_member_flow() {
        let libmxl = libmxl();
        let dir = Dir::new("grains");
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let math = Mxl::new(&libmxl);
        let rate = Rate::new(50, 1).unwrap();
        let video = video(rate, 0, 4, Scan::Progressive);
        let data = def(1, rate, Essence::Data { max_bytes: 16 });
        let mut writers = [
            domain.grain_writer(&video).unwrap(),
            domain.grain_writer(&data).unwrap(),
        ];
        let first = 89_938_080_000;
        for tick in first..first + 3 {
            for (n, w) in (0u8..).zip(&mut writers) {
                write(w, tick, n, tick != first + 2);
            }
        }
        let l3 = json!({"identity": "L3"});
        let sampled = outputs(&[(&video, l3.clone()), (&data, l3.clone())]);
        let mut v = open(&domain, &sampled, math, (rate, 1));
        let tick = first + 1;
        let whole = verify::whole_second(&math, rate, tick);
        let grain = written(tick, 0, 256 * 4);
        let slot = written(tick, 1, writers[1].size() as usize);
        let want = [
            UnitRecord {
                output: 0,
                unit: tick,
                hash: verify::video(SEED, tick, whole, &head(tick, grain.len()), &grain, 256, 4)
                    .unwrap(),
                fingerprint: 37,
                whole,
            },
            UnitRecord {
                output: 1,
                unit: tick,
                hash: verify::data(&head(tick, slot.len()), &slot, 16),
                fingerprint: 37,
                whole: true,
            },
        ];
        assert_eq!(records(&mut v, tick), want);
        // The same grains computed and withheld in shadow hash bit for bit
        // as the verifier hashes them committed.
        let mut shadow = Shadow::new(sampled.iter().map(|o| o.hashed).collect(), SEED, rate);
        let mut shadowed = Vec::new();
        for (output, payload) in [(0, &grain), (1, &slot)] {
            let content = Content::Grain(payload);
            shadow.unit_with(tick, 37, whole, output, content, |r| shadowed.push(r));
        }
        assert_eq!(shadowed, want);
        assert_eq!(records(&mut v, first + 2), []);
        sampled[0].foreign.store(true, Ordering::Release);
        assert_eq!(records(&mut v, tick), want[1..]);
        // Under verify: full every grain is hashed whole.
        let full = outputs(&[(&video, json!({"identity": "L3", "verify": "full"}))]);
        let mut v = open(&domain, &full, math, (rate, 1));
        let hash = verify::video(SEED, tick, true, &head(tick, grain.len()), &grain, 256, 4);
        let recorded = records(&mut v, tick);
        assert_eq!(
            recorded
                .iter()
                .map(|r| (r.hash, r.whole))
                .collect::<Vec<_>>(),
            [(hash.unwrap(), true)]
        );
        let mut shadow = Shadow::new(full.iter().map(|o| o.hashed).collect(), SEED, rate);
        let mut shadowed = Vec::new();
        shadow.unit_with(tick, 37, false, 0, Content::Grain(&grain), |r| {
            shadowed.push(r)
        });
        assert_eq!(shadowed, recorded);
    }

    // An interlaced output's flow is created at the domain's rate, which
    // libmxl takes as the frame rate, and runs at the field rate. The
    // verifier opens it as the lane wrote it and hashes a field's lines.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn an_interlaced_output_reads_back() {
        let libmxl = libmxl();
        let dir = Dir::new("fields");
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let math = Mxl::new(&libmxl);
        let rate = Rate::new(25, 1).unwrap();
        let video = video(rate, 0, 4, Scan::Tff);
        let mut w = domain.grain_writer(&video).unwrap();
        let tick = 44_969_040_001;
        write(&mut w, tick, 0, true);
        let interlaced = outputs(&[(&video, json!({"identity": "L3"}))]);
        let mut v = open(&domain, &interlaced, math, (rate, 1));
        let whole = verify::whole_second(&math, rate, tick);
        let field = written(tick, 0, 256 * 2);
        let hash = verify::video(SEED, tick, whole, &head(tick, field.len()), &field, 256, 2);
        let want = UnitRecord {
            output: 0,
            unit: tick,
            hash: hash.unwrap(),
            fingerprint: 37,
            whole,
        };
        assert_eq!(records(&mut v, tick), [want]);
    }

    // An L2 output's replicas compute alike, not bit for bit, so it is not
    // hashed. Two replicas whose L2 grains differ record no unit of it,
    // and the verdict on each unit they do record, of an L3 output equal
    // on both, diverges neither.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn a_set_whose_l2_output_differs_is_not_diverged() {
        let libmxl = libmxl();
        let dir = Dir::new("l2");
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let math = Mxl::new(&libmxl);
        let rate = Rate::new(50, 1).unwrap();
        let tick = 89_938_080_000;
        // Slot 2 x replica + output: each replica's own member flows.
        let defs: Vec<[FlowDef; 2]> = (0..2)
            .map(|r| {
                let data = Essence::Data { max_bytes: 16 };
                [
                    video(rate, 2 * r, 4, Scan::Progressive),
                    def(2 * r + 1, rate, data),
                ]
            })
            .collect();
        let mut writers = Vec::new();
        for (r, [video, data]) in (0u8..).zip(&defs) {
            let mut w = domain.grain_writer(video).unwrap();
            write(&mut w, tick, r, true);
            let mut d = domain.grain_writer(data).unwrap();
            write(&mut d, tick, 9, true);
            writers.extend([w, d]);
        }
        let set: Vec<Vec<Output>> = defs
            .iter()
            .map(|[video, data]| {
                outputs(&[
                    (video, json!({"identity": "L2"})),
                    (data, json!({"identity": "L3"})),
                ])
            })
            .collect();
        let recorded: Vec<Vec<UnitRecord>> = set
            .iter()
            .map(|o| records(&mut open(&domain, o, math, (rate, 1)), tick))
            .collect();
        let units = |r: &[UnitRecord]| r.iter().map(|u| (u.output, u.unit)).collect::<Vec<_>>();
        assert_eq!(units(&recorded[0]), [(1, tick)]);
        assert_eq!(units(&recorded[1]), units(&recorded[0]));
        for (a, b) in recorded[0].iter().zip(&recorded[1]) {
            let v = verify::verdict(&[(1, *a), (2, *b)], 1).unwrap();
            assert!(v.diverged.is_empty(), "{v:?}");
        }
    }

    // An audio page is hashed once the tick that holds its last sample is
    // committed, and only when every tick holding one of its samples was:
    // a withheld tick wrote zeros the peers that committed the page do not
    // hold.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn an_audio_page_is_hashed_once_every_tick_of_it_committed() {
        const BLOCK: u64 = 480;
        let libmxl = libmxl();
        let dir = Dir::new("pages");
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let math = Mxl::new(&libmxl);
        let rate = Rate::new(48_000, 1).unwrap();
        let audio = def(0, rate, Essence::Audio { channels: 2 });
        let mut w = domain.sample_writer(&audio).unwrap();
        // A tick of the current epoch's magnitude whose first sample starts
        // a page: 32 ticks of 480 samples are 15 pages.
        let first: u64 = 8_993_749_984;
        let page = first * BLOCK / PAGE;
        let value = |c: usize, s: u64| (s - first * BLOCK) as f32 + 10_000.0 * c as f32;
        for tick in first..first + 5 {
            let range = tick * BLOCK..(tick + 1) * BLOCK;
            let mut samples = w.open(range.clone()).unwrap();
            for c in 0..samples.channels() {
                let mut s = range.start;
                for fragment in samples.channel(c) {
                    for b in fragment.as_chunks_mut::<4>().0 {
                        *b = value(c, s).to_ne_bytes();
                        s += 1;
                    }
                }
            }
            samples.commit().unwrap();
        }
        let hashed = outputs(&[(&audio, json!({"identity": "L3"}))]);
        let mut v = open(&domain, &hashed, math, (rate, BLOCK));
        assert_eq!(records(&mut v, first), []);
        assert_eq!(records(&mut v, first + 1), []);
        let channels: Vec<Vec<f32>> = (0..2)
            .map(|c| {
                (page * PAGE..(page + 1) * PAGE)
                    .map(|s| value(c, s))
                    .collect()
            })
            .collect();
        let channels: Vec<&[f32]> = channels.iter().map(Vec::as_slice).collect();
        let want = UnitRecord {
            output: 0,
            unit: page,
            hash: verify::audio(&channels).unwrap(),
            fingerprint: 37,
            whole: true,
        };
        assert_eq!(records(&mut v, first + 2), [want]);
        // The same ticks computed and withheld in shadow, each block one
        // channel after the other, hash the page bit for bit as committed.
        let mut shadow = Shadow::new(vec![Some(Hashed::Audio)], SEED, rate);
        let mut shadowed = Vec::new();
        for tick in first..first + 3 {
            let bytes: Vec<u8> = (0..2)
                .flat_map(|c| (tick * BLOCK..(tick + 1) * BLOCK).map(move |s| value(c, s)))
                .flat_map(f32::to_ne_bytes)
                .collect();
            let content = Content::Samples {
                bytes: &bytes,
                channels: 2,
            };
            shadow.unit_with(tick, 37, false, 0, content, |r| shadowed.push(r));
        }
        assert_eq!(shadowed, [want]);
        // Page 1 starts in tick 2 and ends in tick 4; tick 3 was withheld.
        assert_eq!(records(&mut v, first + 4), []);
    }

    // A tick completes each page whose last sample it holds, a page
    // starting in the tick that holds its first sample: none for a short
    // block, two for a block over two pages.
    #[test]
    fn a_tick_completes_the_pages_its_last_samples_end() {
        let all = |tick, block| pages(tick, block).collect::<Vec<_>>();
        // 480 samples: page 0 ends in tick 2, page 1 in tick 4.
        assert_eq!(all(0, 480), []);
        assert_eq!(all(1, 480), []);
        assert_eq!(all(2, 480), [(0, 0)]);
        assert_eq!(all(4, 480), [(1, 2)]);
        // 1024 samples: one page per tick, of that tick alone.
        assert_eq!(all(7, 1024), [(7, 7)]);
        // 2400 samples: tick 1 ends pages 2 and 3, page 2 starting in
        // tick 0.
        assert_eq!(all(1, 2400), [(2, 0), (3, 1)]);
    }
}
