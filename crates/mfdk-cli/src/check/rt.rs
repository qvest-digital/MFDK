//! The rt and budget steps.
//!
//! ```text
//! budget  the committed descriptor's domain at every rate it can be
//!         configured to, at its smallest and largest block: a redundant
//!         unbounded component's depth and half tick in the start-time
//!         check's words, then describe's latency, throughput and copy;
//!         findings of the history its flows need
//! rt      hard-rt only; clippy with the RT deny list     MFDK-LNT-002
//!         cargo test --test no_alloc
//!         the same on the pinned nightly with RealtimeSanitizer
//!         --release soak: p50 and p99.99 per block, findings only; a
//!         p99.99 above computeUs is named in the result's reason too
//! ```

use std::ops::RangeInclusive;

use mfdk_describe::declare::Rational;
use mfdk_describe::descriptor::{Admission, compute_at, hold_refusal, within_half_tick};
use mfdk_describe::timing::{DEFAULT_HISTORY_NS, History, guard};

use super::*;

/// The nightly RealtimeSanitizer builds on, the one CI's rtsan job and the
/// builder image pin.
const NIGHTLY: &str = "nightly-2026-12-16";
/// The RT deny list, `crates/mfdk-rt/clippy.toml`.
const RT_LINTS: &str = include_str!("../../../mfdk-rt/clippy.toml");
/// The no-allocation harness `mfdk new` writes for a hard-rt domain.
const HARNESS: &str = "tests/no_alloc.rs";

/// A component's clock domain, as the admission checks read it.
#[derive(Debug)]
struct Domain {
    name: String,
    hard_rt: bool,
    /// Every rate the function can be configured to.
    rates: Vec<Rational>,
    /// The default block, and every block the function can be configured to.
    block: u64,
    blocks: RangeInclusive<u64>,
    admission: Admission,
    /// The component offers lockstep or 2 + W.
    redundant: bool,
    /// The signal state a donor copies, declared by a redundant component.
    copied: Option<u64>,
    /// A domain without outputs is gated as a discrete one.
    outputs: bool,
    /// The domain has an audio output.
    audio: bool,
    /// The clock guard g, in ns.
    guard: u64,
    /// The most the domain declares to write ahead, in ms.
    ahead_ms: Option<u64>,
}

fn descriptor(function: &Function) -> Result<Value, String> {
    let path = function.dir.join("mfdk.descriptor.json");
    fs::read(&path)
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// The one clock domain of `descriptor`'s component, read as `describe`
/// builds its admission.
fn domain(descriptor: &Value) -> Result<Domain, String> {
    let component = &descriptor["components"][0];
    let domains = component["domains"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let [(name, d)] = &domains.into_iter().collect::<Vec<_>>()[..] else {
        return Err("the descriptor declares no single clock domain".into());
    };
    let at = |key: &str| format!("domain {name}: {key}");
    let param = |v: &Value| v["param"].as_str().map(|p| &descriptor["parameters"][p]);
    let rational = |n: &Value, d: &Value| match (n.as_i64(), d.as_i64()) {
        (Some(n), Some(d)) => Ok(Rational::new(n, d)),
        _ => Err(at("a rate is no numerator and denominator")),
    };
    let rates = match (&d["rate"]["lit"], param(&d["rate"])) {
        (Value::Array(lit), _) => {
            let term = |i| lit.get(i).unwrap_or(&Value::Null);
            vec![rational(term(0), term(1))?]
        }
        (_, Some(p)) => p["rational"]["rates"]
            .as_array()
            .ok_or_else(|| at("a rate parameter declares no allowed rates"))?
            .iter()
            .map(|r| rational(&r["numerator"], &r["denominator"]))
            .collect::<Result<_, _>>()?,
        _ => return Err(at("no rate")),
    };
    let (block, blocks) = match (d["block"].as_u64(), param(&d["block"])) {
        (Some(n), _) => (n, n..=n),
        (_, Some(p)) => {
            let range = p
                .as_object()
                .and_then(|p| p.values().find_map(|kind| kind["range"].as_array()))
                .and_then(|r| Some(r.first()?.as_u64()?..=r.get(1)?.as_u64()?))
                .ok_or_else(|| at("a block parameter declares no range"))?;
            let default = p["default"]
                .as_u64()
                .ok_or_else(|| at("a block parameter has no default"))?;
            (default, range)
        }
        _ => return Err(at("no block")),
    };
    if *blocks.start() == 0 {
        return Err(at("a block of zero"));
    }
    let compute_us = d["computeUs"]
        .as_u64()
        .and_then(|c| u32::try_from(c).ok())
        .ok_or_else(|| at("no computeUs"))?;
    let depth = d["depth"]
        .as_u64()
        .and_then(|n| u8::try_from(n).ok())
        .ok_or_else(|| at("no depth"))?;
    let on_domain = |o: &&Value| o["domain"] == name.as_str();
    let outputs = component["outputs"].as_array().cloned().unwrap_or_default();
    let profile = &component["profile"];
    let redundant = profile["witness"] == true
        || profile["values"]
            .as_array()
            .is_some_and(|v| v.iter().any(|m| m == "lockstep"));
    Ok(Domain {
        name: name.clone(),
        hard_rt: d["execution"] == "hard-rt",
        rates,
        block,
        admission: Admission {
            compute_us,
            block_max: *blocks.end(),
            depth,
            discrete: outputs
                .iter()
                .filter(on_domain)
                .any(|o| o["kind"] != "audio"),
            half_tick: component["state"]["class"] == "unbounded" && redundant,
        },
        blocks,
        redundant,
        copied: component["state"]["signalMaxBytes"]
            .as_u64()
            .filter(|_| redundant),
        outputs: outputs.iter().any(|o| on_domain(&o)),
        audio: (outputs.iter().filter(on_domain)).any(|o| o["kind"] == "audio"),
        guard: guard(descriptor),
        ahead_ms: d["ahead"]["maxMs"].as_u64(),
    })
}

/// The start-time check's refusal of a redundant `unbounded` component at
/// `rate` and `block`, in its words: above depth 1, or computing more than
/// half the tick.
fn start_refusal(a: &Admission, rate: Rational, block: u64) -> Option<String> {
    if a.depth > 1 {
        return Some(format!(
            "depth_exceeds_one: an unbounded component in lockstep or 2 + W runs at depth 1, \
             not {}",
            a.depth
        ));
    }
    (within_half_tick(a.compute_us, a.block_max, rate, block) != Some(true)).then(|| {
        format!(
            "compute_exceeds_half_tick: {} us at block {} exceeds half the tick at block \
             {block} and rate {}/{}",
            a.compute_us, a.block_max, rate.numerator, rate.denominator
        )
    })
}

/// Every refusal of admission over the domain's rates at its smallest and
/// largest block, where the bounds are extreme, and a donor's copy at
/// [`Admission::copy_blocks`].
fn refusals(d: &Domain) -> Vec<String> {
    let a = &d.admission;
    let copying = Admission {
        discrete: a.discrete || !d.outputs,
        ..*a
    };
    let mut out = Vec::new();
    for rate in &d.rates {
        for block in [*d.blocks.start(), *d.blocks.end()] {
            let start = if a.half_tick {
                start_refusal(a, *rate, block)
            } else {
                None
            };
            let hold = || {
                hold_refusal(a.compute_us, a.block_max, a.depth, d.audio, *rate, block)
                    .filter(|_| d.redundant)
            };
            if let Some(why) = start
                .or_else(|| a.check(*rate, block).err().map(|(_, why)| why))
                .or_else(hold)
            {
                out.push(why);
            }
        }
        if let Some(bytes) = d.copied {
            for block in copying.copy_blocks(*rate, &d.blocks) {
                if let Err(why) = copying.check_copy(*rate, block, bytes) {
                    out.push(why);
                }
            }
        }
    }
    out.dedup();
    out
}

/// Per rate at the smallest and the largest block, the history duration of
/// the MXL domain that leaves a reader of the domain's flows its full
/// margin, which no start asks for, and for one that declares `ahead` the
/// duration the function starts with that far ahead of the clock, and how
/// far libmxl's default lets it. Durations round up and the bound down.
fn history_findings(d: &Domain) -> Vec<String> {
    let mut out = Vec::new();
    if !d.outputs {
        return out;
    }
    let ms = |ns: u64| ns.div_ceil(1_000_000);
    for rate in &d.rates {
        for block in [*d.blocks.start(), *d.blocks.end()] {
            let Some(h) = History::new(*rate, block, d.audio, d.admission.discrete, d.guard) else {
                continue;
            };
            let mut line = format!(
                "at rate {}/{} and block {block} a reader of the outputs has its full \
                 margin from an MXL history (urn:x-mxl:option:history_duration/v1.0) of {} ms",
                rate.numerator,
                rate.denominator,
                ms(h.duration(0))
            );
            if let Some(ahead) = d.ahead_ms {
                line += &format!(
                    "; the function starts with timing.aheadMs {ahead} from {} ms, and on \
                     libmxl's default of {} ms with at most {:.1}",
                    ms(h.duration(ahead.saturating_mul(1_000_000))),
                    ms(DEFAULT_HISTORY_NS),
                    (h.ahead(DEFAULT_HISTORY_NS) / 100_000) as f64 / 10.0
                );
            } else if h.duration(0) > DEFAULT_HISTORY_NS {
                line += &format!(
                    "; on libmxl's default of {} ms the function starts and the reader has less",
                    ms(DEFAULT_HISTORY_NS)
                );
            }
            out.push(line);
        }
    }
    out.dedup();
    out
}

pub(super) fn budget(function: &Function, report: &mut Report) {
    let step = Step::Budget;
    let outcome = match descriptor(function).and_then(|v| domain(&v)) {
        Err(e) => Outcome::new(step, None, Status::Error, &e),
        Ok(d) => {
            for line in history_findings(&d) {
                report.find(step, "review", line);
            }
            match refusals(&d).as_slice() {
                [] => Outcome::new(
                    step,
                    None,
                    Status::Pass,
                    &format!(
                        "{} rate{} at blocks {}..={}",
                        d.rates.len(),
                        if d.rates.len() == 1 { "" } else { "s" },
                        d.blocks.start(),
                        d.blocks.end()
                    ),
                ),
                all => Outcome::new(step, None, Status::Fail, &all[0]).saw(
                    &format!(
                        "computeUs admitted at every rate and block of domain {}",
                        d.name
                    ),
                    &all.join("\n"),
                ),
            }
        }
    };
    report.push(outcome);
}

// --- rt ---

/// The `per_10k`-th percentile of `sorted` by nearest rank: the smallest
/// value at least that share of the samples is at or below.
fn percentile(sorted: &[u64], per_10k: u64) -> u64 {
    let n = sorted.len() as u64;
    let rank = (n * per_10k).div_ceil(10_000).clamp(1, n.max(1));
    sorted.get(rank as usize - 1).copied().unwrap_or_default()
}

/// The soak's findings from what the harness wrote: a line per block, the
/// block and the nanoseconds each tick's `process` took, against
/// `computeUs` scaled to that block; and the blocks whose p99.99 is above it.
fn soak_findings(samples: &str, a: &Admission) -> (Vec<String>, Vec<String>) {
    let (mut out, mut above) = (Vec::new(), Vec::new());
    for line in samples.lines() {
        let mut words = line.split_whitespace().map(str::parse::<u64>);
        let block = match words.next() {
            None => continue,
            Some(Ok(block)) => block,
            Some(Err(_)) => {
                out.push(format!("the soak wrote an unreadable line: {line}"));
                continue;
            }
        };
        let Ok(mut ns) = words.collect::<Result<Vec<u64>, _>>() else {
            out.push(format!(
                "the soak wrote an unreadable line for block {block}"
            ));
            continue;
        };
        if ns.is_empty() {
            continue;
        }
        ns.sort_unstable();
        let (p50, p9999) = (percentile(&ns, 5_000), percentile(&ns, 9_999));
        let scaled = compute_at(a.compute_us, block, a.block_max);
        let over = if u128::from(p9999) > scaled {
            above.push(block.to_string());
            ", above it; a tick that waited for a CPU counts the wait, so measure again on an idle host"
        } else {
            ""
        };
        out.push(format!(
            "process at block {block} over {} ticks: p50 {p50} ns, p99.99 {p9999} ns, \
             against computeUs scaled to the block, {scaled} ns{over}",
            ns.len()
        ));
    }
    (out, above)
}

/// `cargo`, a cargo command, running the harness of `function`.
fn harness(function: &Function, mut cargo: Command) -> Command {
    cargo
        .args(["test", "--locked", "--manifest-path"])
        .arg(&function.manifest)
        .args(["--package", &function.package, "--test", "no_alloc"]);
    cargo
}

fn nightly() -> bool {
    output(Command::new("rustup").args(["toolchain", "list"])).is_ok_and(|out| {
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|l| l.starts_with(&format!("{NIGHTLY}-")))
    })
}

/// A cargo run's outcome: a pass with `what`, else a fail with its output.
fn ran(step: Step, id: Option<&'static str>, what: &str, run: Result<Output, String>) -> Outcome {
    match run {
        Err(e) => Outcome::new(step, id, Status::Error, &e),
        Ok(out) if out.status.success() => Outcome::new(step, id, Status::Pass, what),
        Ok(out) => {
            let text = format!("{}\n{}", tail(&out.stdout), tail(&out.stderr));
            Outcome::new(step, id, Status::Fail, &format!("{what} failed")).saw(what, &text)
        }
    }
}

/// MFDK-LNT-002: clippy over the library with the RT deny list.
fn rt_lint(function: &Function) -> Outcome {
    let (step, id) = (Step::Rt, Some("MFDK-LNT-002"));
    let conf = function.target.join("mfdk/check/rt-lint");
    let run = fs::create_dir_all(&conf)
        .and_then(|()| fs::write(conf.join("clippy.toml"), RT_LINTS))
        .map_err(|e| e.to_string())
        .and_then(|()| {
            output(
                Command::new("cargo")
                    // The reason is clippy's first error line, which
                    // CARGO_TERM_COLOR=always would start with an escape.
                    .args(["clippy", "--locked", "--color", "never", "--manifest-path"])
                    .arg(&function.manifest)
                    .args(["--package", &function.package, "--lib", "--"])
                    .args(["-D", "clippy::disallowed_methods"])
                    .args(["-D", "clippy::disallowed_macros"])
                    .args(["-D", "clippy::disallowed_types"])
                    .env("CLIPPY_CONF_DIR", &conf),
            )
        });
    match run {
        Ok(out) if !out.status.success() => {
            let text = tail(&out.stderr);
            let first = first_error(&text);
            Outcome::new(step, id, Status::Fail, first)
                .saw("no call of the RT deny list in the library", &text)
        }
        run => ran(step, id, "", run),
    }
}

/// The harness under RealtimeSanitizer, on the pinned nightly.
fn rtsan(function: &Function) -> Outcome {
    let what = "the no-allocation test under RealtimeSanitizer";
    if !nightly() {
        let why = format!("{what} builds on {NIGHTLY}: rustup toolchain install {NIGHTLY}");
        return Outcome::new(Step::Rt, None, Status::Skip, "no_toolchain").saw("", &why);
    }
    let mut cargo = Command::new("cargo");
    cargo
        .arg(format!("+{NIGHTLY}"))
        .env("RUSTFLAGS", "-Zsanitizer=realtime --cfg mfdk_rtsan")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env("CARGO_TARGET_DIR", function.target.join("mfdk/check/rtsan"));
    // --target, so the proc macros build without the sanitizer.
    let mut c = harness(function, cargo);
    c.args(["--target", Platform::host().triple]);
    ran(Step::Rt, None, what, output(&mut c))
}

/// The harness's `soak`, optimised, at the default and the smallest
/// block: a fail where it fails, else the measured times as findings.
fn soak(function: &Function, d: &Domain, report: &mut Report) -> Option<Outcome> {
    let step = Step::Rt;
    let samples = function.target.join("mfdk/check/soak.txt");
    let _ = fs::remove_file(&samples);
    let mut blocks = vec![d.block, *d.blocks.start()];
    blocks.dedup();
    let blocks: Vec<String> = blocks.iter().map(u64::to_string).collect();
    let mut c = harness(function, Command::new("cargo"));
    c.arg("--release")
        .args(["--", "--ignored", "--exact", "soak"])
        .env("MFDK_SOAK", &samples)
        .env("MFDK_SOAK_BLOCKS", blocks.join(","));
    let mut outcome = ran(step, None, "the soak", output(&mut c));
    if outcome.status != Status::Pass {
        return Some(outcome);
    }
    match fs::read_to_string(&samples) {
        Ok(text) => {
            let (messages, above) = soak_findings(&text, &d.admission);
            for message in messages {
                report.find(step, "review", message);
            }
            if !above.is_empty() {
                report.above = format!("p99.99 above computeUs at block {}", above.join(" and "));
                outcome.reason += &format!("; finding: {}", report.above);
            }
            Some(outcome)
        }
        Err(_) => {
            let message = format!("{HARNESS} has no soak test: process time was not measured");
            report.find(step, "review", message);
            None
        }
    }
}

pub(super) fn rt(function: &Function, built: bool, triples: &[&str], report: &mut Report) {
    let step = Step::Rt;
    let host = Platform::host().triple;
    let skip = |reason, why: String| Outcome::new(step, None, Status::Skip, reason).saw("", &why);
    let d = match descriptor(function).and_then(|v| domain(&v)) {
        Ok(d) if d.hard_rt => d,
        Ok(d) => {
            let why = format!("domain {} is not hard-rt: no RT gate applies", d.name);
            report.push(skip("not_hard_rt", why));
            return;
        }
        Err(e) => {
            report.push(Outcome::new(step, None, Status::Error, &e));
            return;
        }
    };
    if !built {
        report.push(skip("build", format!("{host} did not build")).on(host));
        return;
    }
    let has_harness = function.dir.join(HARNESS).is_file();
    for triple in triples.iter().filter(|t| **t != host) {
        let lint = Outcome::new(step, Some("MFDK-LNT-002"), Status::Skip, "ci");
        report.push(lint.on(triple));
        // Only a harness gives the other cell a result to meet: --merge
        // fails a ci skip that no other report passes.
        if has_harness {
            report.push(Outcome::new(step, None, Status::Skip, "ci").on(triple));
        }
    }
    report.push(rt_lint(function).on(host));
    if !has_harness {
        let why = format!("no {HARNESS}: mfdk new writes it for a hard-rt domain");
        report.push(skip("no_harness", why).on(host));
        return;
    }
    let no_alloc = output(&mut harness(function, Command::new("cargo")));
    report.push(ran(step, None, "the no-allocation test", no_alloc).on(host));
    report.push(rtsan(function).on(host));
    if let Some(outcome) = soak(function, &d, report) {
        report.push(outcome.on(host));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(compute_us: u32) -> Admission {
        Admission {
            compute_us,
            block_max: 1,
            depth: 1,
            discrete: true,
            half_tick: false,
        }
    }

    fn of(admission: Admission, rates: &[(i64, i64)], blocks: RangeInclusive<u64>) -> Domain {
        Domain {
            name: "d".into(),
            hard_rt: true,
            rates: rates.iter().map(|(n, d)| Rational::new(*n, *d)).collect(),
            block: *blocks.start(),
            blocks,
            admission,
            redundant: false,
            copied: None,
            outputs: true,
            audio: false,
            guard: 6_000_000,
            ahead_ms: None,
        }
    }

    // Every rate is checked: 6.501 ms of compute fits a 50p
    // tick's 10 ms hold and not 80p's 12.5 ms - 6 ms.
    #[test]
    fn every_configurable_rate_is_admitted() {
        let d = of(video(6_500), &[(50, 1), (80, 1)], 1..=1);
        assert_eq!(refusals(&d), Vec::<String>::new());
        let d = of(video(6_501), &[(50, 1), (80, 1)], 1..=1);
        let refused = refusals(&d);
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(refused[0].contains("rate 80/1"), "{refused:?}");
    }

    // An audio domain at depth 1 holds 10 ms: computeUs is the compute at
    // the largest block, which only that block reaches.
    #[test]
    fn the_largest_block_takes_the_whole_declared_compute() {
        let audio = |compute_us| Admission {
            compute_us,
            block_max: 960,
            depth: 1,
            discrete: false,
            half_tick: false,
        };
        assert!(refusals(&of(audio(10_000), &[(48_000, 1)], 48..=960)).is_empty());
        let refused = refusals(&of(audio(10_001), &[(48_000, 1)], 48..=960));
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(refused[0].contains("block 960"), "{refused:?}");
    }

    // A component that can run redundant leaves 2.25 ms of its hold to
    // decide a tick in, at every rate; a singleton takes the whole hold. An
    // audio tick of 1 ms ends before its hold does: a compute that fits the
    // tick leaves enough of it.
    #[test]
    fn a_redundant_component_leaves_time_to_decide_a_tick() {
        let at = |compute_us, rates: &[(i64, i64)], redundant| {
            let mut d = of(video(compute_us), rates, 1..=1);
            d.redundant = redundant;
            refusals(&d)
        };
        let all = [(25, 1), (50, 1), (60_000, 1_001), (80, 1)];
        for (rate, most) in all.into_iter().zip([7_750, 7_750, 7_750, 4_250]) {
            assert_eq!(at(most, &[rate], true), Vec::<String>::new());
            let refused = at(most + 1, &[rate], true);
            assert_eq!(refused.len(), 1, "{refused:?}");
            assert!(refused[0].starts_with("compute_exceeds_hold: "));
            assert!(refused[0].ends_with(&format!("at most {most} there")));
            assert!(at(most + 1, &[rate], false).is_empty());
        }
        assert_eq!(at(6_500, &all, true).len(), 1);
        let audio = |compute_us, block| {
            let a = Admission {
                block_max: block,
                discrete: false,
                ..video(compute_us)
            };
            let mut d = of(a, &[(48_000, 1)], block..=block);
            (d.audio, d.redundant) = (true, true);
            refusals(&d)
        };
        assert!(audio(1_000, 48).is_empty());
        assert!(audio(1_001, 48)[0].contains("throughput"));
        assert!(audio(7_750, 960).is_empty());
        assert!(audio(7_751, 960)[0].starts_with("compute_exceeds_hold: "));
    }

    // A redundant unbounded component computes within half the tick, at
    // the boundary exactly, refused in the start-time check's words; a
    // singleton or a stateless component is not held to it.
    #[test]
    fn the_half_tick_bound_holds_only_where_a_joiner_replays() {
        let mixer = |compute_us, half_tick| Admission {
            compute_us,
            block_max: 48,
            depth: 1,
            discrete: false,
            half_tick,
        };
        assert!(refusals(&of(mixer(500, true), &[(48_000, 1)], 16..=48)).is_empty());
        let refused = refusals(&of(mixer(501, true), &[(48_000, 1)], 16..=48));
        assert_eq!(refused.len(), 2, "{refused:?}");
        assert!(
            refused[0].starts_with(
                "compute_exceeds_half_tick: 501 us at block 48 exceeds half the tick at \
                 block 16 and rate 48000/1"
            ),
            "{refused:?}"
        );
        assert!(refusals(&of(mixer(501, false), &[(48_000, 1)], 16..=48)).is_empty());
        let deep = Admission {
            depth: 2,
            ..mixer(500, true)
        };
        let refused = refusals(&of(deep, &[(48_000, 1)], 48..=48));
        assert!(refused[0].starts_with("depth_exceeds_one:"), "{refused:?}");
    }

    // A product past 128 bits is a refusal, not a panic and not a pass.
    #[test]
    fn arithmetic_that_overflows_is_refused() {
        let audio = Admission {
            compute_us: u32::MAX,
            block_max: u64::MAX,
            depth: 2,
            discrete: false,
            half_tick: false,
        };
        let refused = refusals(&of(audio, &[(1, i64::MAX)], 1..=u64::MAX));
        assert!(
            refused.iter().any(|r| r.contains("overflows")),
            "{refused:?}"
        );
        let refused = refusals(&of(
            Admission {
                half_tick: true,
                depth: 1,
                ..audio
            },
            &[(i64::MAX, 1)],
            u64::MAX..=u64::MAX,
        ));
        assert!(
            refused[0].starts_with("compute_exceeds_half_tick"),
            "{refused:?}"
        );
    }

    // A donor's copy is checked only for a component that declares the
    // signal state it copies, against the tick's slack.
    #[test]
    fn a_donors_copy_fits_the_slack() {
        let mut d = of(video(10_000), &[(50, 1)], 1..=1);
        d.copied = Some(8_000_000);
        assert!(refusals(&d).is_empty());
        d.copied = Some(8_000_001);
        assert!(
            refusals(&d)[0].contains("8000001 bytes"),
            "{:?}",
            refusals(&d)
        );
    }

    // A domain without outputs copies with a discrete domain's slack,
    // tau - C - w: 10 ms - 0.5 ms - 6 ms holds 7 MB at 2 GB/s, where an
    // audio domain's slack would hold 19 MB.
    #[test]
    fn a_domain_without_outputs_copies_within_a_discrete_slack() {
        let audio = Admission {
            compute_us: 500,
            block_max: 480,
            depth: 1,
            discrete: false,
            half_tick: true,
        };
        let mut d = of(audio, &[(48_000, 1)], 480..=480);
        d.copied = Some(7_000_001);
        assert!(refusals(&d).is_empty());
        d.outputs = false;
        assert!(
            refusals(&d)[0].contains("7000001 bytes"),
            "{:?}",
            refusals(&d)
        );
        d.copied = Some(7_000_000);
        assert!(refusals(&d).is_empty());
    }

    #[test]
    fn domains_read_as_describe_builds_their_admission() {
        let descriptor = json!({
            "parameters": {
                "block": {"default": 64, "u32": {"range": [16, 960]}},
                "rate": {"rational": {"rates": [{"numerator": 48000, "denominator": 1}]}},
            },
            "components": [{
                "profile": {"values": ["singleton", "lockstep"], "witness": false},
                "state": {"class": "unbounded", "signalMaxBytes": 64},
                "domains": {"a": {
                    "rate": {"param": "rate"}, "block": {"param": "block"},
                    "execution": "soft-rt-pull", "depth": 1, "computeUs": 900,
                }},
                "outputs": [{"name": "o", "kind": "audio", "domain": "a"}],
            }],
        });
        let d = domain(&descriptor).unwrap();
        assert!(!d.hard_rt);
        assert_eq!(d.rates, [Rational::new(48_000, 1)]);
        assert_eq!((d.block, d.blocks.clone()), (64, 16..=960));
        assert_eq!(
            d.admission,
            Admission {
                compute_us: 900,
                block_max: 960,
                depth: 1,
                discrete: false,
                half_tick: true,
            }
        );
        assert_eq!((d.copied, d.outputs), (Some(64), true));
        assert!(d.redundant);
        let mut singleton = descriptor.clone();
        singleton["components"][0]["profile"]["values"] = json!(["singleton"]);
        let d = domain(&singleton).unwrap();
        assert!(!d.admission.half_tick && !d.redundant);
        assert_eq!(d.copied, None);
        let mut unset = descriptor;
        unset["parameters"]["rate"]["rational"] = json!({});
        assert!(domain(&unset).unwrap_err().contains("allowed rates"));
        // A hand-edited entry is an error, never a panic.
        unset["components"][0]["domains"]["a"]["rate"] = json!({"lit": []});
        assert!(domain(&unset).unwrap_err().contains("numerator"));
        unset["components"][0]["domains"]["a"]["rate"] = json!({"lit": [50, 1]});
        unset["components"][0]["domains"]["a"]["block"] = json!(0);
        assert!(domain(&unset).unwrap_err().contains("a block of zero"));
    }

    // The examples' committed descriptors pass, as their describe did.
    #[test]
    fn every_example_is_admitted() {
        let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
        let mut n = 0;
        for entry in fs::read_dir(examples).unwrap().flatten() {
            let Ok(bytes) = fs::read(entry.path().join("mfdk.descriptor.json")) else {
                continue;
            };
            let d = domain(&serde_json::from_slice(&bytes).unwrap()).unwrap();
            assert_eq!(
                refusals(&d),
                Vec::<String>::new(),
                "{}",
                entry.path().display()
            );
            n += 1;
        }
        assert!(n >= 5, "{n} examples");
    }

    // Nearest rank: p99.99 of 10 000 samples is the 9 999th, of fewer the
    // largest.
    #[test]
    fn percentiles_take_the_nearest_rank() {
        let ns: Vec<u64> = (1..=10_000).collect();
        assert_eq!(percentile(&ns, 5_000), 5_000);
        assert_eq!(percentile(&ns, 9_999), 9_999);
        assert_eq!(percentile(&[7, 9], 9_999), 9);
        assert_eq!(percentile(&[7, 9], 5_000), 7);
        assert_eq!(percentile(&[], 5_000), 0);
    }

    // computeUs is at the largest block; a soak at a smaller one reads it
    // scaled to that block, and says where the measured p99.99 is above.
    #[test]
    fn the_soak_reads_compute_scaled_to_each_block() {
        let audio = Admission {
            compute_us: 960,
            block_max: 960,
            depth: 1,
            discrete: false,
            half_tick: false,
        };
        let (found, above) = soak_findings("960 900000 950000\n48 30000 49000\n\n", &audio);
        assert_eq!(above, ["48"]);
        assert_eq!(
            found,
            [
                "process at block 960 over 2 ticks: p50 900000 ns, p99.99 950000 ns, \
                 against computeUs scaled to the block, 960000 ns",
                "process at block 48 over 2 ticks: p50 30000 ns, p99.99 49000 ns, \
                 against computeUs scaled to the block, 48000 ns, above it; \
                 a tick that waited for a CPU counts the wait, so measure again on an idle host",
            ]
        );
        assert_eq!(
            soak_findings("48 1 x\nx 1\n", &audio).0,
            [
                "the soak wrote an unreadable line for block 48",
                "the soak wrote an unreadable line: x 1"
            ]
        );
    }

    // The nightly is the one CI's rtsan job and the builder image install.
    #[test]
    fn the_nightly_is_the_one_ci_and_the_builder_pin() {
        let ci = include_str!("../../../../.github/workflows/ci.yml");
        let image = include_str!("../../../../images/Dockerfile");
        assert!(ci.contains(&format!("NIGHTLY: {NIGHTLY}\n")));
        assert!(image.contains(&format!("rustup toolchain install {NIGHTLY} ")));
    }

    // Every rate gets its line: with `ahead` the bound at the default
    // history and what the declared write-ahead needs, without it only
    // what a reader needs. A domain without outputs has none.
    #[test]
    fn each_rate_is_told_the_history_its_flows_need() {
        let mut d = of(video(100), &[(25, 1), (30000, 1001), (50, 1)], 1..=1);
        assert_eq!(
            history_findings(&d),
            [
                "at rate 25/1 and block 1 a reader of the outputs has its full \
                 margin from an MXL history (urn:x-mxl:option:history_duration/v1.0) of 240 ms; \
                 on libmxl's default of 200 ms the function starts and the reader has less",
                "at rate 30000/1001 and block 1 a reader of the outputs has its full \
                 margin from an MXL history (urn:x-mxl:option:history_duration/v1.0) of 234 ms; \
                 on libmxl's default of 200 ms the function starts and the reader has less",
                "at rate 50/1 and block 1 a reader of the outputs has its full \
                 margin from an MXL history (urn:x-mxl:option:history_duration/v1.0) of 160 ms",
            ]
        );
        d.ahead_ms = Some(40);
        assert_eq!(
            history_findings(&d),
            [
                "at rate 25/1 and block 1 a reader of the outputs has its full \
                 margin from an MXL history (urn:x-mxl:option:history_duration/v1.0) of 240 ms; \
                 the function starts with timing.aheadMs 40 from 280 ms, and on \
                 libmxl's default of 200 ms with at most 0.0",
                "at rate 30000/1001 and block 1 a reader of the outputs has its full \
                 margin from an MXL history (urn:x-mxl:option:history_duration/v1.0) of 234 ms; \
                 the function starts with timing.aheadMs 40 from 267 ms, and on \
                 libmxl's default of 200 ms with at most 0.0",
                "at rate 50/1 and block 1 a reader of the outputs has its full \
                 margin from an MXL history (urn:x-mxl:option:history_duration/v1.0) of 160 ms; \
                 the function starts with timing.aheadMs 40 from 200 ms, and on \
                 libmxl's default of 200 ms with at most 47.8",
            ]
        );
        d.outputs = false;
        assert!(history_findings(&d).is_empty());
    }
}
