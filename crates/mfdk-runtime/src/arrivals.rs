//! The arrival observer: how late each input became readable after the
//! end of what it holds, polled off RT every millisecond, for the margin
//! each replica reports it needs (`Contact::record_arrival`).
//!
//! A discrete input's grain is timed by libmxl's record of the flow's
//! newest write, read by the poll that first finds the grain at the head.
//! libmxl records no write time for a continuous flow, so an audio
//! input's samples are timed by the poll that first finds them readable,
//! at most a poll late.
//!
//! ```text
//! poll --head moved to h--> discrete: late = newest write - T(h + 1)
//!                           audio:    late = poll time    - T(h), h exclusive
//!      --(input, late)--> Contact::record_arrival --> margin in reports
//! ```

use mfdk_mxl::domain::Domain;
use mfdk_mxl::flow::Format;
use mfdk_mxl::read::Reader;
use mfdk_rt::lane::continuous_rate;
use mfdk_time::{IndexMath, Rate};

/// How long an input whose flow did not open waits before the next try,
/// in ns.
const RETRY_NS: u64 = 100_000_000;

/// An input the observer polls: its flow and how it is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Input {
    pub flow: String,
    pub format: Format,
}

struct Watched<'d, 'l> {
    input: Input,
    /// The reader and the rate of the flow's indices.
    reader: Option<(Reader<'d, 'l>, Rate)>,
    /// When a flow not open is tried next.
    retry_at: u64,
    /// The head the last poll found.
    head: Option<u64>,
}

/// Polls the heads of a replica's inputs.
pub struct Arrivals<'d, 'l, M> {
    domain: &'d Domain<'l>,
    math: M,
    rate: Rate,
    block: u64,
    inputs: Vec<Watched<'d, 'l>>,
}

impl<'d, 'l, M: IndexMath> Arrivals<'d, 'l, M> {
    /// Watches `inputs`, in the lane's order, of a domain at `rate` in
    /// ticks of `block`.
    pub fn new(
        domain: &'d Domain<'l>,
        inputs: &[Input],
        math: M,
        (rate, block): (Rate, u64),
    ) -> Self {
        let inputs = inputs
            .iter()
            .map(|input| Watched {
                input: input.clone(),
                reader: None,
                retry_at: 0,
                head: None,
            })
            .collect();
        Arrivals {
            domain,
            math,
            rate,
            block,
            inputs,
        }
    }

    /// Polls every input once at `now`, TAI ns, and hands `record` how
    /// late, in ns, what each input's head moved to since the last poll
    /// became readable: `(input, late)`. A first poll, and the first
    /// after a flow opened again, only takes the head. A flow that did
    /// not open is tried again after 100 ms.
    pub fn poll(&mut self, now: u64, mut record: impl FnMut(u16, u64)) {
        for (i, w) in (0u16..).zip(&mut self.inputs) {
            if w.reader.is_none() && now >= w.retry_at {
                w.reader = open(self.domain, &w.input, self.rate, self.block);
                w.retry_at = now.saturating_add(RETRY_NS);
                w.head = None;
            }
            let Some((reader, rate)) = &w.reader else {
                continue;
            };
            let (head, written) = match reader.runtime() {
                Ok((head, _)) if head == u64::MAX => continue,
                Ok(runtime) => runtime,
                Err(_) => {
                    w.reader = None;
                    continue;
                }
            };
            let moved = w.head.is_some_and(|h| head > h);
            w.head = Some(head);
            if !moved {
                continue;
            }
            let (at, end) = if w.input.format.discrete() {
                (written, head.saturating_add(1))
            } else {
                (now, head)
            };
            record(i, at.saturating_sub(self.math.time_of(*rate, end)));
        }
    }
}

/// A reader on `input`'s flow and the rate of its indices: the domain's
/// `rate` for a discrete flow, its sample rate for a continuous one.
fn open<'d, 'l>(
    domain: &'d Domain<'l>,
    input: &Input,
    rate: Rate,
    block: u64,
) -> Option<(Reader<'d, 'l>, Rate)> {
    let rate = if input.format.discrete() {
        rate
    } else {
        continuous_rate(&domain.flow_def(&input.flow).ok()?, rate, block).ok()?
    };
    let reader = domain.reader(&input.flow, input.format, rate).ok()?;
    Some((reader, rate))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::{env, fs};

    use mfdk_mxl::flow::{Essence, FlowDef};
    use mfdk_mxl::member_flow_id;
    use mfdk_time::Mxl;
    use mxl_sys::Libmxl;

    use super::*;

    const MS: u64 = 1_000_000;

    fn def(slot: u32, rate: Rate, essence: Essence) -> FlowDef {
        FlowDef {
            id: member_flow_id("3f2d1c6a-5b4e-4d7f-8a9b-0c1d2e3f4a5b", slot),
            label: "in".into(),
            group_hint: "test:in".into(),
            lateness: None,
            rate,
            essence,
        }
    }

    // A grain is timed by libmxl's record of its write, and audio samples
    // by the poll that finds them, each against the end of what it holds.
    // The first poll only takes the heads. Every bound is taken around the
    // write itself: the data input wrote 30 ms after its grain ended, and
    // the poll is handed an instant a second later, which only the audio
    // input is timed by.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn an_input_is_timed_by_its_newest_write_or_the_poll_that_finds_it() {
        let runtime = env::var_os("MFDK_DOMAIN_RUNTIME").expect("a runtime prefix");
        // SAFETY: the path names libmxl, whose initialisers need nothing
        // from the caller.
        let libmxl = unsafe { Libmxl::new(PathBuf::from(runtime).join("lib/libmxl.so.1")) };
        let libmxl = libmxl.unwrap();
        let dir = PathBuf::from(format!("/dev/shm/mfdk-arrivals-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let domain = Domain::open(&libmxl, &dir).unwrap();
        let math = Mxl::new(&libmxl);
        let (rate, samples) = (Rate::new(50, 1).unwrap(), Rate::new(48_000, 1).unwrap());
        let data = def(0, rate, Essence::Data { max_bytes: 16 });
        let audio = def(1, samples, Essence::Audio { channels: 1 });
        let mut grains = domain.grain_writer(&data).unwrap();
        let mut pcm = domain.sample_writer(&audio).unwrap();
        let inputs = [
            Input {
                flow: data.id.clone(),
                format: Format::Data,
            },
            Input {
                flow: audio.id.clone(),
                format: Format::Audio,
            },
        ];
        let mut arrivals = Arrivals::new(&domain, &inputs, math, (rate, 960));
        let poll = |arrivals: &mut Arrivals<'_, '_, Mxl<'_>>, now| {
            let mut late = Vec::new();
            arrivals.poll(now, |input, ns| late.push((input, ns)));
            late
        };
        // Grain j and sample h end at least 30 ms ago.
        let ago = math.now() - 30 * MS;
        let j = math.first_index_from(rate, ago) - 2;
        let h = math.first_index_from(samples, ago) - 1;
        grains.open(j - 1).unwrap().commit().unwrap();
        pcm.open(h - 1920..h - 960).unwrap().commit().unwrap();
        assert_eq!(poll(&mut arrivals, math.now()), []);
        let before = math.now();
        grains.open(j).unwrap().commit().unwrap();
        pcm.open(h - 960..h).unwrap().commit().unwrap();
        let after = math.now();
        let now = after + 1_000 * MS;
        let late = poll(&mut arrivals, now);
        assert_eq!(late.len(), 2, "{late:?}");
        let end = math.time_of(rate, j + 1);
        let (input, grain) = late[0];
        assert_eq!(input, 0);
        assert!((before - end..=after - end).contains(&grain), "{grain}");
        assert!(grain >= 30 * MS);
        assert_eq!(late[1], (1, now - math.time_of(samples, h)));
        // Nothing moved: nothing is timed.
        assert_eq!(poll(&mut arrivals, now), []);
        drop((grains, pcm, arrivals));
        drop(domain);
        let _ = fs::remove_dir_all(&dir);
    }
}
