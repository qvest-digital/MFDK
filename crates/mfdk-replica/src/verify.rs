//! Identity verification of bit-exact outputs, per merge unit.
//!
//! The merge switches members at a grain (video, data) or a page (audio,
//! 1024 samples per channel), so that is what each replica hashes, with
//! XXH3-64, and what the leader compares:
//!
//! | essence | hashed per unit |
//! |---|---|
//! | video | the header and 32 lines chosen by the instance seed and the index; the whole grain for the first grain of each TAI second, and for every grain under `verify: full` |
//! | audio | the page's samples as bit patterns, channels interleaved per sample |
//! | data, events | the header and the first `maxBytes` of the slot, which the writer zeroes first |
//!
//! A verdict compares the replicas whose entry fingerprints equal the
//! baseline's: a strict majority hash wins and the others are diverged;
//! without one, as always with two engines, the baseline's hash wins and
//! the disagreement is reported. A withdrawn replica resumes after a whole
//! unit it computed after its last withheld tick hashes equal to every
//! peer that committed that unit, and is diverged if one differs.

use mfdk_time::{IndexMath, Rate};
use xxhash_rust::xxh3::{Xxh3, xxh3_64_with_seed};

use crate::NodeId;
use crate::report::UnitRecord;

/// Lines of a video grain hashed per unit, outside whole grains.
pub const LINES: usize = 32;

/// Bytes of a data grain's slot hashed by default.
pub const MAX_BYTES: usize = 4096;

const S: u64 = 1_000_000_000;

/// The lines of a grain `height` lines high hashed at `index`: 32 drawn by
/// `seed` and the index, so every replica of an instance hashes the same
/// ones, and the lines move from grain to grain.
pub fn lines(seed: u64, index: u64, height: usize) -> [usize; LINES] {
    std::array::from_fn(|j| {
        let mut input = [0u8; 12];
        input[..8].copy_from_slice(&index.to_le_bytes());
        input[8..].copy_from_slice(&(j as u32).to_le_bytes());
        let h = xxh3_64_with_seed(&input, seed);
        // usize fits in u64 on every supported target.
        (h % height.max(1) as u64) as usize
    })
}

/// Whether the grain at `index` is the first that starts in its TAI
/// second: it is hashed whole, so a divergence on lines never drawn is
/// found within a second.
pub fn whole_second(math: &impl IndexMath, rate: Rate, index: u64) -> bool {
    index == 0 || math.time_of(rate, index) / S != math.time_of(rate, index - 1) / S
}

/// A video grain's unit hash: `header`, then the whole `grain` when
/// `whole`, else the lines [`lines`] draws, `stride` bytes each. `None`
/// when the grain is shorter than `height` lines of `stride`.
pub fn video(
    seed: u64,
    index: u64,
    whole: bool,
    header: &[u8],
    grain: &[u8],
    stride: usize,
    height: usize,
) -> Option<u64> {
    let size = stride.checked_mul(height)?;
    let grain = grain.get(..size)?;
    let mut h = Xxh3::new();
    h.update(header);
    if whole {
        h.update(grain);
    } else {
        for line in lines(seed, index, height) {
            let at = line.checked_mul(stride)?;
            h.update(grain.get(at..at.checked_add(stride)?)?);
        }
    }
    Some(h.digest())
}

/// An audio page's unit hash: sample n of every channel, then sample
/// n + 1, as little-endian bit patterns. `None` when the channels differ
/// in length.
pub fn audio(channels: &[&[f32]]) -> Option<u64> {
    let len = channels.first().map_or(0, |c| c.len());
    if channels.iter().any(|c| c.len() != len) {
        return None;
    }
    let mut page = Page::default();
    for n in 0..len {
        page.sample(channels.iter().map(|c| c[n]));
    }
    Some(page.digest())
}

/// An audio page's unit hash, [`audio`], fed one sample of every channel
/// at a time: a page whose samples arrive tick by tick is hashed without
/// holding them.
#[derive(Clone)]
pub struct Page {
    h: Xxh3,
    block: [u8; 4096],
    at: usize,
}

impl Default for Page {
    fn default() -> Page {
        Page {
            h: Xxh3::new(),
            block: [0; 4096],
            at: 0,
        }
    }
}

impl Page {
    /// Feeds the next sample of every channel, in channel order.
    pub fn sample(&mut self, channels: impl IntoIterator<Item = f32>) {
        for s in channels {
            if self.at == self.block.len() {
                self.h.update(&self.block);
                self.at = 0;
            }
            self.block[self.at..self.at + 4].copy_from_slice(&s.to_bits().to_le_bytes());
            self.at += 4;
        }
    }

    /// The hash of every sample fed.
    pub fn digest(mut self) -> u64 {
        self.h.update(&self.block[..self.at]);
        self.h.digest()
    }
}

/// A data grain's unit hash: `header`, then the first `max_bytes` of
/// `slot`, or the whole slot when it is shorter. The writer zeroes the
/// slot before the step writes, so bytes past those written hash alike.
pub fn data(header: &[u8], slot: &[u8], max_bytes: usize) -> u64 {
    let mut h = Xxh3::new();
    h.update(header);
    h.update(&slot[..slot.len().min(max_bytes)]);
    h.digest()
}

/// The outcome of comparing one unit across replicas.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    pub hash: u64,
    /// The replicas whose hash differs from the winning one.
    pub diverged: Vec<NodeId>,
    /// The replicas whose hash is the winning one.
    pub agreed: Vec<NodeId>,
    /// No strict majority: the baseline's hash won. The disagreement is
    /// alarmed.
    pub disagreement: bool,
}

/// The verdict on one unit from each replica's record of it, under the
/// baseline `baseline`. Only replicas whose entry fingerprint equals the
/// baseline's are compared; `None` without a record of the baseline.
pub fn verdict(records: &[(NodeId, UnitRecord)], baseline: NodeId) -> Option<Verdict> {
    let base = records.iter().find(|(v, _)| *v == baseline)?.1;
    let compared: Vec<_> = records
        .iter()
        .filter(|(_, r)| r.fingerprint == base.fingerprint)
        .collect();
    let majority = compared
        .iter()
        .map(|(_, r)| r.hash)
        .find(|&h| 2 * compared.iter().filter(|(_, r)| r.hash == h).count() > compared.len());
    let hash = majority.unwrap_or(base.hash);
    let mut diverged: Vec<NodeId> = compared
        .iter()
        .filter(|(_, r)| r.hash != hash)
        .map(|(v, _)| *v)
        .collect();
    diverged.sort_unstable();
    let mut agreed: Vec<NodeId> = compared
        .iter()
        .filter(|(_, r)| r.hash == hash)
        .map(|(v, _)| *v)
        .collect();
    agreed.sort_unstable();
    Some(Verdict {
        hash,
        agreed,
        disagreement: majority.is_none() && !diverged.is_empty(),
        diverged,
    })
}

/// The verdict on one unit while the set has no baseline: a hash that a
/// strict majority of the `engines` configured engines of one entry
/// fingerprint computed wins, and the others of that fingerprint are
/// diverged; `None` without such a hash.
pub fn majority(records: &[(NodeId, UnitRecord)], engines: usize) -> Option<Verdict> {
    let (_, won) = records.iter().find(|(_, r)| {
        let same = |o: &UnitRecord| o.fingerprint == r.fingerprint && o.hash == r.hash;
        2 * records.iter().filter(|(_, o)| same(o)).count() > engines
    })?;
    let mut diverged = Vec::new();
    let mut agreed = Vec::new();
    for (v, r) in records
        .iter()
        .filter(|(_, r)| r.fingerprint == won.fingerprint)
    {
        match r.hash == won.hash {
            true => agreed.push(*v),
            false => diverged.push(*v),
        }
    }
    diverged.sort_unstable();
    agreed.sort_unstable();
    Some(Verdict {
        hash: won.hash,
        diverged,
        agreed,
        disagreement: false,
    })
}

/// What a withdrawn replica does after comparing its record of a unit
/// with the peers that committed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resume {
    /// Commits again from the next unit's boundary.
    Resume,
    /// Its content differs: it withholds until a resync.
    Diverged,
    /// No peer committed the unit, or the record cannot decide.
    Wait,
}

/// Compares `own`, a unit computed wholly after the replica's last
/// withheld tick, with `committed`, the records of the peers that
/// committed that unit. Only a whole unit decides: a sampled video hash
/// can miss the lines that differ.
pub fn resume<'a>(own: &UnitRecord, committed: impl IntoIterator<Item = &'a UnitRecord>) -> Resume {
    if !own.whole {
        return Resume::Wait;
    }
    let mut any = false;
    for r in committed {
        if r.output != own.output || r.unit != own.unit || !r.whole {
            continue;
        }
        if r.hash != own.hash {
            return Resume::Diverged;
        }
        any = true;
    }
    if any { Resume::Resume } else { Resume::Wait }
}

#[cfg(test)]
mod tests {
    use mfdk_time::Harness;

    #[test]
    fn without_a_baseline_only_a_strict_majority_of_the_engines_decides() {
        use super::majority;
        let r = |hash| UnitRecord {
            output: 0,
            unit: 1,
            hash,
            fingerprint: 1,
            whole: true,
        };
        let v = majority(&[(1, r(5)), (2, r(5)), (3, r(6))], 3).unwrap();
        assert_eq!((v.agreed, v.diverged), (vec![1, 2], vec![3]));
        assert_eq!(majority(&[(1, r(5)), (3, r(6))], 3), None, "two of three");
        assert_eq!(majority(&[(1, r(5))], 2), None, "one of two engines");
    }

    use super::*;

    const STRIDE: usize = 64;
    const HEIGHT: usize = 1080;

    fn grain() -> Vec<u8> {
        (0..STRIDE * HEIGHT).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn the_lines_follow_the_seed_and_the_index() {
        let a = lines(7, 100, HEIGHT);
        assert_eq!(a, lines(7, 100, HEIGHT), "every replica draws alike");
        assert_ne!(a, lines(7, 101, HEIGHT));
        assert_ne!(a, lines(8, 100, HEIGHT));
        assert!(a.iter().all(|&l| l < HEIGHT));
    }

    #[test]
    fn the_first_grain_of_each_second_is_whole() {
        let rate = Rate::new(60000, 1001).unwrap();
        let first = Harness.first_index_from(rate, 1_000 * S);
        assert!(whole_second(&Harness, rate, first));
        assert!(!whole_second(&Harness, rate, first + 1));
        let wholes = (first..)
            .take_while(|&i| Harness.time_of(rate, i) < 1_010 * S)
            .filter(|&i| whole_second(&Harness, rate, i))
            .count();
        assert_eq!(wholes, 10, "one per second");
    }

    // One line differs: a sampled hash sees it only when it draws the
    // line; the whole grain always does.
    #[test]
    fn a_one_line_divergence_shows_in_the_whole_grain_and_in_drawn_lines() {
        let a = grain();
        let mut b = a.clone();
        b[500 * STRIDE] ^= 1;
        let hash = |g: &[u8], i, whole| video(9, i, whole, b"hdr", g, STRIDE, HEIGHT).unwrap();
        assert_ne!(hash(&a, 5, true), hash(&b, 5, true));
        let drawn = (0..2000u64)
            .find(|&i| lines(9, i, HEIGHT).contains(&500))
            .unwrap();
        assert_ne!(hash(&a, drawn, false), hash(&b, drawn, false));
        let missed = (0..2000u64)
            .find(|&i| !lines(9, i, HEIGHT).contains(&500))
            .unwrap();
        assert_eq!(hash(&a, missed, false), hash(&b, missed, false));
        assert_ne!(
            hash(&a, 5, false),
            hash(&a, 5, true),
            "the header alone differs"
        );
        assert_eq!(video(9, 5, true, b"", &a[1..], STRIDE, HEIGHT), None);
    }

    // One line that no grain of a second draws: the sampled hashes all
    // miss it, and the next second's whole grain finds it, 50 grains on
    // at 50p.
    #[test]
    fn a_divergence_is_found_within_one_second() {
        let rate = Rate::new(50, 1).unwrap();
        let first = Harness.first_index_from(rate, 1_000 * S) + 1;
        let second = first..first + 49;
        let line = (0..HEIGHT)
            .find(|l| second.clone().all(|i| !lines(3, i, HEIGHT).contains(l)))
            .unwrap();
        let a = grain();
        let mut b = a.clone();
        b[line * STRIDE] ^= 0x80;
        let found = (first..).find(|&i| {
            let whole = whole_second(&Harness, rate, i);
            video(3, i, whole, b"h", &a, STRIDE, HEIGHT)
                != video(3, i, whole, b"h", &b, STRIDE, HEIGHT)
        });
        assert_eq!(found, Some(first + 49));
        assert!(whole_second(&Harness, rate, first + 49));
    }

    #[test]
    fn audio_hashes_bit_patterns_interleaved_per_sample() {
        let (l, r) = ([0.5f32, 0.25], [0.125f32, 1.0]);
        let swapped = ([0.5f32, 0.125], [0.25f32, 1.0]);
        assert_ne!(audio(&[&l, &r]), audio(&[&swapped.0, &swapped.1]));
        assert_ne!(
            audio(&[&[0.0f32]]),
            audio(&[&[-0.0f32]]),
            "bits, not values"
        );
        assert_eq!(audio(&[&l, &[1.0]]), None);
        // A page of 64 channels spans many blocks.
        let page: Vec<Vec<f32>> = (0..64)
            .map(|c| (0..1024).map(|n| (c * 1024 + n) as f32).collect())
            .collect();
        let bytes: Vec<u8> = (0..1024)
            .flat_map(|n| page.iter().map(move |c| c[n]))
            .flat_map(|s| s.to_bits().to_le_bytes())
            .collect();
        let channels: Vec<&[f32]> = page.iter().map(|c| &c[..]).collect();
        assert_eq!(audio(&channels), Some(xxh3_64_with_seed(&bytes, 0)));
    }

    // A step that writes fewer bytes leaves the zeroed rest: two replicas
    // that wrote the same bytes hash alike, past the written ones too.
    #[test]
    fn a_data_unit_hashes_the_header_and_max_bytes_of_the_slot() {
        let mut slot = vec![0u8; 8192];
        slot[..3].copy_from_slice(b"abc");
        let zeroed = data(b"h", &slot, MAX_BYTES);
        slot[5000] = 1;
        assert_eq!(data(b"h", &slot, MAX_BYTES), zeroed, "past maxBytes");
        slot[4000] = 1;
        assert_ne!(data(b"h", &slot, MAX_BYTES), zeroed);
    }

    fn record(hash: u64, fingerprint: u64) -> UnitRecord {
        UnitRecord {
            output: 0,
            unit: 40,
            hash,
            fingerprint,
            whole: true,
        }
    }

    #[test]
    fn a_strict_majority_wins_and_without_one_the_baseline_does() {
        let three = [(1, record(5, 1)), (2, record(5, 1)), (3, record(6, 1))];
        let v = verdict(&three, 3).unwrap();
        assert_eq!((v.hash, v.diverged, v.disagreement), (5, vec![3], false));
        // Two engines: never a strict majority.
        let two = [(1, record(5, 1)), (2, record(6, 1))];
        let v = verdict(&two, 2).unwrap();
        assert_eq!((v.hash, v.diverged, v.disagreement), (6, vec![1], true));
        // Another fingerprint applied other entries: not compared.
        let other = [(1, record(5, 1)), (2, record(6, 2)), (3, record(5, 1))];
        assert_eq!(verdict(&other, 1).unwrap().diverged, Vec::<NodeId>::new());
        assert_eq!(verdict(&other, 4), None);
    }

    #[test]
    fn a_withdrawn_replica_resumes_on_a_whole_unit_equal_to_every_committer() {
        let own = record(5, 1);
        assert_eq!(resume(&own, &[record(5, 1), record(5, 3)]), Resume::Resume);
        assert_eq!(
            resume(&own, &[record(5, 1), record(6, 1)]),
            Resume::Diverged
        );
        assert_eq!(resume(&own, &[]), Resume::Wait);
        let sampled = UnitRecord {
            whole: false,
            ..own
        };
        assert_eq!(resume(&sampled, &[own]), Resume::Wait);
    }
}
