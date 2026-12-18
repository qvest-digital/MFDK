//! The verifier: hashes each unit a replica committed, read back from its
//! member flows off RT, for the reports its contact core sends.
//!
//! A grain is hashed once its tick is committed. An audio page is hashed
//! once the tick that holds its last sample is, and only when every tick
//! that holds one of its samples was committed before: a withheld tick
//! wrote zeros, which no peer that committed the page holds. A unit that
//! does not read back is not recorded, and waits as one no peer reported.
//!
//! ```text
//! lane --committed tick--> supervisor --tick--> verifier
//! verifier --reads its member flows--> verify::{video, audio, data}
//!          --UnitRecord--> Contact::record_unit --> reports to peers
//! ```

use std::collections::BTreeSet;

use mfdk_mxl::domain::{Absent, Domain};
use mfdk_mxl::flow::{Essence, Format, Scan};
use mfdk_mxl::read::Reader;
use mfdk_replica::baseline::PAGE;
use mfdk_replica::report::UnitRecord;
use mfdk_replica::verify;
use mfdk_time::{IndexMath, Rate};

/// What the verifier hashes of one output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hashed {
    /// Grains of `lines` lines, a frame's or a field's: sampled, or each
    /// whole under `full`.
    Video { lines: usize, full: bool },
    /// Pages of [`PAGE`] samples per channel.
    Audio,
    /// Grains, up to their first `max_bytes`.
    Data { max_bytes: usize },
}

impl Hashed {
    /// What an output of `essence` hashes, `full` under `verify: full`.
    pub fn of(essence: &Essence, full: bool) -> Hashed {
        match *essence {
            Essence::Video { height, scan, .. } => Hashed::Video {
                lines: match scan {
                    Scan::Progressive => height,
                    Scan::Tff | Scan::Bff => height / 2,
                } as usize,
                full,
            },
            Essence::Audio { .. } => Hashed::Audio,
            Essence::Data { max_bytes } => Hashed::Data {
                max_bytes: max_bytes as usize,
            },
        }
    }

    fn format(self) -> Format {
        match self {
            Hashed::Video { .. } => Format::Video,
            Hashed::Audio => Format::Audio,
            Hashed::Data { .. } => Format::Data,
        }
    }
}

/// Hashes the units of a replica's outputs from its member flows.
pub struct Verifier<'d, 'l, M> {
    outputs: Vec<(Reader<'d, 'l>, Hashed)>,
    math: M,
    rate: Rate,
    block: u64,
    seed: u64,
    /// The committed ticks an audio page not hashed yet may hold.
    committed: BTreeSet<u64>,
}

impl<'d, 'l, M: IndexMath> Verifier<'d, 'l, M> {
    /// Opens a reader on each output's member flow, `(id, hashed)` in the
    /// lane's order, for ticks of `block` at the domain's `rate`. `seed`
    /// draws the lines of a sampled video grain, alike on every replica.
    /// The flow an output could not open, and why.
    pub fn open(
        domain: &'d Domain<'l>,
        outputs: &[(String, Hashed)],
        math: M,
        (rate, block): (Rate, u64),
        seed: u64,
    ) -> Result<Self, (String, Absent)> {
        let outputs = outputs
            .iter()
            .map(
                |(id, hashed)| match domain.reader(id, hashed.format(), rate) {
                    Ok(reader) => Ok((reader, *hashed)),
                    Err(absent) => Err((id.clone(), absent)),
                },
            )
            .collect::<Result<_, _>>()?;
        Ok(Verifier {
            outputs,
            math,
            rate,
            block,
            seed,
            committed: BTreeSet::new(),
        })
    }

    /// Hands `record` the hash of each unit tick `tick`, committed,
    /// completes on each output. The runtime applies no log entry to a
    /// tick's params, so every record's fingerprint is 0.
    pub fn committed(&mut self, tick: u64, mut record: impl FnMut(UnitRecord)) {
        self.committed.insert(tick);
        for (output, (reader, hashed)) in (0u16..).zip(&self.outputs) {
            let mut put = |unit, hash, whole| {
                record(UnitRecord {
                    output,
                    unit,
                    hash,
                    fingerprint: 0,
                    whole,
                })
            };
            match *hashed {
                Hashed::Video { lines, full } => {
                    let Ok(grain) = reader.grain(tick) else {
                        continue;
                    };
                    let whole = full || verify::whole_second(&self.math, self.rate, tick);
                    let header = header(tick, grain.payload);
                    let stride = grain.payload.len() / lines.max(1);
                    let seed = self.seed;
                    if let Some(hash) =
                        verify::video(seed, tick, whole, &header, grain.payload, stride, lines)
                    {
                        put(tick, hash, whole);
                    }
                }
                Hashed::Data { max_bytes } => {
                    if let Ok(grain) = reader.grain(tick) {
                        let header = header(tick, grain.payload);
                        put(tick, verify::data(&header, grain.payload, max_bytes), true);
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
    let view = reader.samples(page * PAGE..(page + 1) * PAGE).ok()?;
    let channels: Vec<Vec<f32>> = (0..view.channels())
        .map(|c| {
            let [a, b] = view.channel(c);
            let (a, _) = a.as_chunks::<4>();
            let (b, _) = b.as_chunks::<4>();
            a.iter().chain(b).map(|s| f32::from_ne_bytes(*s)).collect()
        })
        .collect();
    let channels: Vec<&[f32]> = channels.iter().map(Vec::as_slice).collect();
    verify::audio(&channels)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::{env, fs};

    use mfdk_mxl::flow::FlowDef;
    use mfdk_mxl::member_flow_id;
    use mfdk_time::Mxl;
    use mxl_sys::Libmxl;

    use super::*;

    const SEED: u64 = 0x5eed;

    fn libmxl() -> Libmxl {
        let runtime = env::var_os("MFDK_DOMAIN_RUNTIME").expect("a runtime prefix");
        // SAFETY: the path names libmxl, whose initialisers need nothing
        // from the caller.
        unsafe { Libmxl::new(PathBuf::from(runtime).join("lib/libmxl.so.1")) }.unwrap()
    }

    /// An empty domain directory, removed when dropped.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Dir {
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

    fn def(slot: u32, rate: Rate, essence: Essence) -> FlowDef {
        FlowDef {
            id: member_flow_id("3f2d1c6a-5b4e-4d7f-8a9b-0c1d2e3f4a5b", slot),
            label: "out".into(),
            group_hint: "test:out".into(),
            lateness: None,
            rate,
            essence,
        }
    }

    fn records(v: &mut Verifier<'_, '_, Mxl<'_>>, tick: u64) -> Vec<UnitRecord> {
        let mut records = Vec::new();
        v.committed(tick, |r| records.push(r));
        records
    }

    // A committed grain is hashed as the replica's peers hash it: its
    // index and length, then sampled lines or the whole grain, a data
    // grain's first maxBytes. A grain written INVALID, as a withheld tick
    // is, records nothing.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn a_committed_grain_is_hashed_from_its_member_flow() {
        let libmxl = libmxl();
        let dir = Dir::new("grains");
        let domain = Domain::open(&libmxl, &dir.0).unwrap();
        let math = Mxl::new(&libmxl);
        let rate = Rate::new(50, 1).unwrap();
        let video = def(
            0,
            rate,
            Essence::Video {
                media_type: "video/v210".into(),
                width: 96,
                height: 4,
                scan: Scan::Progressive,
                colorspace: "BT709".into(),
                transfer: "SDR".into(),
            },
        );
        let data = def(1, rate, Essence::Data { max_bytes: 16 });
        let mut writers = [
            domain.grain_writer(&video).unwrap(),
            domain.grain_writer(&data).unwrap(),
        ];
        let first = 89_938_080_000;
        for tick in first..first + 3 {
            for (n, w) in (0u8..).zip(&mut writers) {
                let mut grain = w.open(tick).unwrap();
                for (i, b) in grain.payload().iter_mut().enumerate() {
                    *b = (i as u64 ^ tick) as u8 ^ n;
                }
                if tick == first + 2 {
                    grain.commit_invalid().unwrap();
                } else {
                    grain.commit().unwrap();
                }
            }
        }
        let hashed = [
            (video.id.clone(), Hashed::of(&video.essence, false)),
            (data.id.clone(), Hashed::of(&data.essence, false)),
        ];
        let mut v = Verifier::open(&domain, &hashed, math, (rate, 1), SEED).unwrap();
        let tick = first + 1;
        let payload = |n: u8, len: usize| -> Vec<u8> {
            (0..len).map(|i| (i as u64 ^ tick) as u8 ^ n).collect()
        };
        let header = |len: usize| {
            let mut h = tick.to_le_bytes().to_vec();
            h.extend((len as u64).to_le_bytes());
            h
        };
        let whole = verify::whole_second(&math, rate, tick);
        let grain = payload(0, 256 * 4);
        let slot = payload(1, writers[1].size() as usize);
        let want = [
            UnitRecord {
                output: 0,
                unit: tick,
                hash: verify::video(SEED, tick, whole, &header(grain.len()), &grain, 256, 4)
                    .unwrap(),
                fingerprint: 0,
                whole,
            },
            UnitRecord {
                output: 1,
                unit: tick,
                hash: verify::data(&header(slot.len()), &slot, 16),
                fingerprint: 0,
                whole: true,
            },
        ];
        assert_eq!(records(&mut v, tick), want);
        assert_eq!(records(&mut v, first + 2), []);
        // Under verify: full every grain is hashed whole.
        let hashed = [(video.id.clone(), Hashed::of(&video.essence, true))];
        let mut v = Verifier::open(&domain, &hashed, math, (rate, 1), SEED).unwrap();
        let full = verify::video(SEED, tick, true, &header(grain.len()), &grain, 256, 4);
        let recorded = records(&mut v, tick);
        assert_eq!(
            recorded
                .iter()
                .map(|r| (r.hash, r.whole))
                .collect::<Vec<_>>(),
            [(full.unwrap(), true)]
        );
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
        let hashed = [(audio.id.clone(), Hashed::of(&audio.essence, false))];
        let mut v = Verifier::open(&domain, &hashed, math, (rate, BLOCK), SEED).unwrap();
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
            fingerprint: 0,
            whole: true,
        };
        assert_eq!(records(&mut v, first + 2), [want]);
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
