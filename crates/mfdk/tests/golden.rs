//! The harness and golden mode against small functions, each built to
//! show one property.

use std::cell::Cell;
use std::hint::black_box;
use std::sync::Mutex;
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use mfdk::golden::{self, Error};
use mfdk::test::{Harness, Synth};
use mfdk::{
    ApplyCtx, Audio, Component, Data, Describe, Domain, EntryPoints, Exec, Function, In, Out,
    Outcome, Profile, Rate, Read, Reject, StateClass, Tick,
};
use mfdk_describe::tick::Entry;
use mfdk_example_timecode::{Cmd as TcCmd, TC, TcGen};

const SRC: In<Data> = In::new("src");
const DST: Out<Data> = Out::new("dst");
const D: Domain = Domain::new("d");
const MICS: In<Audio> = In::new("mics");
/// How late golden mode starts every fourth perturbed tick.
const LATE: Duration = Duration::from_millis(1);

#[derive(mfdk::Parameters, Clone)]
pub struct Config {
    /// Added to each copied byte.
    #[mfdk(change = key, default = 0)]
    pub add: u8,
}

#[derive(mfdk::Commands, Clone)]
pub enum Cmd {
    #[mfdk(name = "set", keys = ["/add"], affects = [DST])]
    Set { add: u8 },
}

#[derive(mfdk::State, Clone, Copy, PartialEq, Debug)]
#[mfdk(version = 3)]
pub struct St {
    pub add: u8,
}

/// What `process` does besides copying its input.
#[derive(Default)]
pub enum Quirk {
    #[default]
    None,
    /// Writes a count kept per thread: content a replica's own threads
    /// decide.
    PerThread,
    /// Clears the denormal mode, as a library resetting the FP environment
    /// would.
    ClearsMode,
    /// Ignores its input.
    Ignores,
    /// Writes the address of its input grain.
    Addresses,
    /// Writes its input grain's address modulo 64, as content whose split
    /// into aligned blocks follows the address would.
    LowBits,
    /// Writes how many ticks its own value has seen: signal history.
    Counts,
    /// Counts, under the state class `unbounded`.
    CountsUnbounded,
    /// Records where and when it runs, and writes what `Copy` writes.
    Watches,
    /// Clears the denormal mode in `reduce`.
    ReduceClears,
    /// Panics in `reduce`.
    ReducePanics,
    /// Clears the denormal mode in `derive`.
    DeriveClears,
    /// Takes no output grain and returns this outcome.
    Skips(Outcome),
    /// Declares an audio input.
    Audio,
}

macro_rules! function {
    ($name:ident, $quirk:expr) => {
        // `#[mfdk::function]` would add a test of a committed descriptor,
        // which this crate has none of, so the entry points are spelled out.
        #[derive(Default, mfdk::Snapshot)]
        pub struct $name(u8);

        impl Function for $name {
            const NAME: &'static str = "copy";
            const COMPUTE_VERSION: u32 = 2;
            fn mfdk_snapshot() -> bool {
                true
            }
        }

        impl Entry for $name {
            fn mfdk_process(&mut self, t: &mut Tick<'_>, p: &St) -> Outcome {
                Component::process(self, t, p)
            }
        }

        impl EntryPoints for $name {
            fn run_reduce(s: &mut St, cmd: &Cmd, ctx: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
                <$name as Component>::reduce(s, cmd, ctx)
            }

            fn run_derive(s: &St, cfg: &Config) -> St {
                <$name as Component>::derive(s, cfg)
            }
        }

        impl Component for $name {
            type Config = Config;
            type Command = Cmd;
            type State = St;
            type Params = St;

            fn describe(d: &mut Describe) {
                d.profile(Profile::singleton());
                d.domain(D)
                    .rate(Rate::lit(50, 1))
                    .execution(match $quirk {
                        // A pull loop has no tick boundary to snapshot an
                        // unbounded state at.
                        Quirk::CountsUnbounded => Exec::HardRt,
                        _ => Exec::SoftRtPull,
                    })
                    .compute_us(1_000);
                d.input(SRC).formats(["video/smpte291"]);
                d.output(DST)
                    .domain(D)
                    .format("video/smpte291")
                    .max_bytes(16);
                match $quirk {
                    Quirk::CountsUnbounded => {
                        d.state_class(StateClass::Unbounded)
                            .signal_state_max_bytes(4);
                    }
                    Quirk::Audio => {
                        d.input(MICS).formats(["audio/float32"]);
                    }
                    _ => {}
                }
            }

            fn reduce(s: &mut St, cmd: &Cmd, _: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
                let Cmd::Set { add } = *cmd;
                s.add = add;
                match $quirk {
                    Quirk::Watches => seen(Seen::State(s as *const St as usize)),
                    Quirk::ReduceClears => mfdk_rt::fpenv::clear(),
                    Quirk::ReducePanics => panic!("reduce faults on every command"),
                    _ => {}
                }
                Ok(())
            }

            fn derive(s: &St, cfg: &Config) -> St {
                if let Quirk::DeriveClears = $quirk {
                    mfdk_rt::fpenv::clear();
                }
                St {
                    add: s.add.wrapping_add(cfg.add),
                }
            }

            fn process(&mut self, t: &mut Tick<'_>, p: &St) -> Outcome {
                self.0 = self.0.wrapping_add(1);
                let quirk = $quirk;
                if let Quirk::Watches = quirk {
                    let (ins, _) = t.split();
                    let src = match ins.get(SRC) {
                        Read::Ready(src) => src.as_ptr() as usize,
                        _ => 0,
                    };
                    seen(Seen::Tick {
                        index: t.index(),
                        thread: thread::current().id(),
                        at: Instant::now(),
                        src,
                        params: p as *const St as usize,
                        this: self as *const Self as usize,
                    });
                }
                process(t, p, quirk, self.0)
            }
        }
    };
}

function!(Copy, Quirk::None);
function!(PerThread, Quirk::PerThread);
function!(ClearsMode, Quirk::ClearsMode);
function!(Ignores, Quirk::Ignores);
function!(Addresses, Quirk::Addresses);
function!(LowBits, Quirk::LowBits);
function!(Counts, Quirk::Counts);
function!(CountsUnbounded, Quirk::CountsUnbounded);
function!(Watches, Quirk::Watches);
function!(ReduceClears, Quirk::ReduceClears);
function!(DeriveClears, Quirk::DeriveClears);
function!(ReducePanics, Quirk::ReducePanics);
function!(Invalid, Quirk::Skips(Outcome::Invalid));
function!(Valid, Quirk::Skips(Outcome::Write));
function!(Audible, Quirk::Audio);

/// What `Watches` saw, in call order.
#[derive(Debug, Clone, Copy)]
enum Seen {
    State(usize),
    Tick {
        index: u64,
        thread: ThreadId,
        at: Instant,
        src: usize,
        params: usize,
        this: usize,
    },
}

static SEEN: Mutex<Vec<Seen>> = Mutex::new(Vec::new());

fn seen(s: Seen) {
    SEEN.lock().unwrap().push(s);
}

thread_local! {
    static CALLS: Cell<u8> = const { Cell::new(0) };
}

fn process(t: &mut Tick<'_>, p: &St, quirk: Quirk, count: u8) -> Outcome {
    if let Quirk::Skips(outcome) = quirk {
        return outcome;
    }
    let (ins, mut outs) = t.split();
    let Read::Ready(src) = ins.get(SRC) else {
        return Outcome::Invalid;
    };
    let dst = outs.get_mut(DST);
    if !matches!(quirk, Quirk::Ignores) {
        for (d, s) in dst[..8].iter_mut().zip(src) {
            *d = s.wrapping_add(p.add);
        }
    }
    // The smallest normal f32 halved: zero under the denormal mode.
    let half = black_box(f32::MIN_POSITIVE) * black_box(0.5);
    dst[8..12].copy_from_slice(&half.to_bits().to_le_bytes());
    match quirk {
        Quirk::PerThread => dst[12] = CALLS.replace(CALLS.get().wrapping_add(1)),
        Quirk::ClearsMode => mfdk_rt::fpenv::clear(),
        Quirk::Addresses => dst[..8].copy_from_slice(&(src.as_ptr() as u64).to_le_bytes()),
        Quirk::LowBits => dst[12] = (src.as_ptr() as usize % 64) as u8,
        Quirk::Counts | Quirk::CountsUnbounded => dst[12] = count,
        _ => {}
    }
    Outcome::Write
}

/// The golden row of the scenario `s` with the JSON text `$scenario`.
macro_rules! row {
    ($f:ty, $scenario:expr) => {
        golden::row::<$f>("s", $scenario.as_bytes(), &mfdk_time::Harness)
    };
}

const SCENARIO: &str = r#"{"range": [10, 20], "inputs": {"src": "index-stamp@1"},
    "config": {"add": 1}, "commands": [{"at": 15, "set": {"add": 2}}]}"#;

#[test]
fn the_harness_feeds_synthesised_inputs_and_applies_commands_at_their_index() {
    let mut h = Harness::<Copy>::with_config(Config { add: 1 }).input(SRC, Synth::IndexStamp);
    h.command_at(15, Cmd::Set { add: 2 });
    let out = h.run(10..20);
    // Each tick reads its own index, plus the config before the command
    // and the config and the command from its index on.
    let added = |index: u64, add: u8| index.to_le_bytes().map(|b| b + add);
    assert_eq!(out.data(DST, 14)[..8], added(14, 1));
    assert_eq!(out.data(DST, 15)[..8], added(15, 3));
    assert_eq!(out.outcome(19), Some(Outcome::Write));
    assert_eq!(out.outcome(20), None);
}

// The content threads run under the tick threads' denormal mode, so a
// subnormal result is flushed as it would be on a replica.
#[test]
fn the_harness_runs_process_under_the_denormal_mode() {
    let out = Harness::<Copy>::new()
        .input(SRC, Synth::IndexStamp)
        .run(0..1);
    assert_eq!(out.data(DST, 0)[8..12], [0, 0, 0, 0]);
}

#[test]
fn an_input_without_a_synth_reads_missing() {
    let out = Harness::<Copy>::new().run(0..2);
    assert_eq!(out.outcome(1), Some(Outcome::Invalid));
}

#[test]
fn a_row_keys_by_the_versions_and_the_host_triple() {
    let row = row!(Copy, SCENARIO).unwrap();
    assert_eq!(row.key.scenario, "s");
    assert_eq!(row.key.triple, mfdk_golden::Platform::host().triple);
    assert_eq!(
        (
            row.key.content_version,
            row.key.compute_version,
            row.key.state_version
        ),
        (mfdk_describe::key::CONTENT_VERSION, 2, 3)
    );
    assert!(!row.emulated);
    assert_eq!(row.outputs.keys().collect::<Vec<_>>(), ["dst"]);
    // The same scenario gives the same row.
    assert_eq!(row!(Copy, SCENARIO).unwrap(), row);
}

// A function that ignores its input, or a command at another index,
// changes the hashes: the synth varies with the index.
#[test]
fn the_hashes_follow_the_input_and_the_commands() {
    let base = row!(Copy, SCENARIO).unwrap();
    let ignores = row!(Ignores, SCENARIO).unwrap();
    assert_ne!(base.outputs, ignores.outputs);
    assert_eq!(base.state, ignores.state);
    let later = SCENARIO.replace(r#""at": 15"#, r#""at": 16"#);
    let moved = row!(Copy, &later).unwrap();
    assert_ne!(base.outputs, moved.outputs);
    assert_ne!(base.state, moved.state);
}

#[test]
fn content_that_depends_on_its_thread_fails_the_perturbation_replay() {
    let err = row!(PerThread, SCENARIO).unwrap_err();
    assert!(
        matches!(&err, Error::Determinism(m) if m.contains("perturbed")),
        "{err}"
    );
}

#[test]
fn a_process_that_clears_the_denormal_mode_fails_the_read_back() {
    let err = row!(ClearsMode, SCENARIO).unwrap_err();
    assert_eq!(
        err,
        Error::Determinism("the denormal mode does not hold after process".into())
    );
}

// A panic in `reduce` is a fault, as on a replica, not a crash of golden
// mode: it writes no row and names the command, and so does a test run.
#[test]
fn a_panic_in_reduce_is_a_fault_naming_its_command() {
    let err = row!(ReducePanics, SCENARIO).unwrap_err();
    assert_eq!(
        err,
        Error::Scenario("reduce faulted on the command at 15".into())
    );
    let mut h = Harness::<ReducePanics>::new();
    h.command_at(3, Cmd::Set { add: 2 });
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| h.run(0..5)));
    let run = run.unwrap_err();
    let message = run.downcast_ref::<String>().unwrap();
    assert_eq!(
        message,
        "the harness cannot run: reduce faulted on the command at 3"
    );
}

#[test]
fn a_scenario_names_only_known_keys_commands_and_synths() {
    for (scenario, message) in [
        (
            r#"{"range": [0, 1], "extra": 1}"#,
            "a scenario has no key extra",
        ),
        (r#"{"range": [0]}"#, "range is [start, end]"),
        (r#"{"range": [1, 1]}"#, "the range is empty"),
        (
            r#"{"range": [0, 1], "commands": [{"at": 0, "nope": {}}]}"#,
            "no command nope",
        ),
        (
            r#"{"range": [0, 1], "commands": [{"at": 0, "set": {"add": 300}}]}"#,
            "command set",
        ),
        (
            r#"{"range": [0, 1], "inputs": {"src": "sine@1"}}"#,
            "input src: no synth",
        ),
        (
            r#"{"range": [0, 1], "inputs": {"dst": "index-stamp@1"}}"#,
            "no input named dst",
        ),
        (r#"{"range": [0, 1], "config": {"add": -1}}"#, "config"),
        (r#"{"range": [0, 1], "members": []}"#, "members must be"),
        (r#"{"range": [0, 1], "inputs": ["src"]}"#, "inputs must be"),
        (r#"{"range": [0, 1], "inputs": null}"#, "inputs must be"),
        (
            r#"{"range": [0, 1], "commands": {"at": 0, "set": {"add": 1}}}"#,
            "commands must be",
        ),
        (
            r#"{"range": [0, 1], "members": {"ins": "in-1"}}"#,
            "members of ins: a list of port names",
        ),
        (
            r#"{"range": [0, 2], "commands": [{"at": 2, "set": {"add": 1}}]}"#,
            "a command at 2, at or after the range's end",
        ),
    ] {
        let err = row!(Copy, scenario).unwrap_err();
        assert!(
            matches!(&err, Error::Scenario(m) if m.starts_with(message)),
            "{scenario}: {err}"
        );
    }
}

// The timecode example through golden mode: a jam's apply index decides
// the labels from there on.
#[test]
fn the_timecode_example_runs_in_golden_mode() {
    let jam = r#"{"range": [0, 110], "commands": [{"at": 100, "jam": {"tc_frames": 180000}}]}"#;
    let row = golden::row::<TcGen>("jam", jam.as_bytes(), &mfdk_time::Harness).unwrap();
    assert_eq!(row.outputs.keys().collect::<Vec<_>>(), [TC_NAME]);
    let mut h = Harness::<TcGen>::new();
    h.command_at(100, TcCmd::Jam { tc_frames: 180_000 });
    let out = h.run(0..110);
    assert_eq!(out.hashes().outputs[TC_NAME], row.outputs[TC_NAME]);
    assert_eq!(out.data(TC, 100)[..4], 180_000u32.to_le_bytes());
}

const TC_NAME: &str = "timecode";

/// `SCENARIO` with the command `set` at every tick, so each run calls
/// `reduce` on every tick.
fn every_tick() -> String {
    let commands: Vec<String> = (10..20)
        .map(|at| format!(r#"{{"at": {at}, "set": {{"add": {}}}}}"#, at % 7))
        .collect();
    format!(
        r#"{{"range": [10, 20], "inputs": {{"src": "index-stamp@1"}}, "commands": [{}]}}"#,
        commands.join(", ")
    )
}

// The plain run, the perturbed run and the run from the later start 15,
// in that order: what changes between them, while the row does not.
#[test]
fn each_perturbation_changes_the_run_and_the_row_stays_equal() {
    let scenario = every_tick();
    SEEN.lock().unwrap().clear();
    let watched = row!(Watches, &scenario).unwrap();
    assert_eq!(watched, row!(Copy, &scenario).unwrap());

    let seen = SEEN.lock().unwrap().clone();
    let ticks: Vec<_> = seen
        .iter()
        .filter_map(|s| match *s {
            Seen::Tick {
                index,
                thread,
                at,
                src,
                params,
                this,
            } => Some((index, thread, at, src, params, this)),
            Seen::State(_) => None,
        })
        .collect();
    let states: Vec<usize> = seen
        .iter()
        .filter_map(|s| match *s {
            Seen::State(at) => Some(at),
            Seen::Tick { .. } => None,
        })
        .collect();
    assert_eq!((ticks.len(), states.len()), (25, 30));
    let (plain, rest) = ticks.split_at(10);
    let (perturbed, later) = rest.split_at(10);

    // Threads: the plain run's one, then a thread per tick.
    assert!(plain.iter().all(|t| t.1 == plain[0].1));
    let mut threads: Vec<ThreadId> = perturbed.iter().chain(later).map(|t| t.1).collect();
    threads.push(plain[0].1);
    threads.sort_by_key(|t| format!("{t:?}"));
    threads.dedup();
    assert_eq!(threads.len(), 16);

    // The heap: inputs, parameters, the function's own value and the
    // state lie elsewhere.
    let column = |run: &[(u64, ThreadId, Instant, usize, usize, usize)], c: usize| -> Vec<usize> {
        run.iter().map(|t| [t.3, t.4, t.5][c]).collect()
    };
    for c in 0..3 {
        assert_ne!(column(plain, c), column(perturbed, c), "column {c}");
    }
    // The function's own value moves on every perturbed tick.
    let this = column(perturbed, 2);
    assert!(this.windows(2).all(|w| w[0] != w[1]), "{this:x?}");
    // ... and never to where it lies in the plain run, whose value the
    // harness holds through the perturbed run.
    let plain_this = column(plain, 2);
    assert!(
        this.iter().all(|t| !plain_this.contains(t)),
        "{this:x?} {plain_this:x?}"
    );
    assert_ne!(states[..10], states[10..20]);

    // Timing: every fourth tick starts late.
    for pair in perturbed.windows(2).filter(|p| p[1].0 % 4 == 3) {
        assert!(pair[1].2 - pair[0].2 >= LATE, "{}", pair[1].0);
    }

    // The start: the third run begins halfway.
    assert_eq!(plain[0].0, 10);
    assert_eq!(
        later.iter().map(|t| t.0).collect::<Vec<_>>(),
        [15, 16, 17, 18, 19]
    );
}

#[test]
fn content_that_depends_on_an_address_fails_the_perturbation_replay() {
    let err = row!(Addresses, SCENARIO).unwrap_err();
    assert!(
        matches!(&err, Error::Determinism(m) if m.contains("perturbed")),
        "{err}"
    );
}

// A grain is 16-byte aligned and no more, so content that depends only on
// the address bits below 64 differs between replicas too.
#[test]
fn content_that_depends_on_an_address_below_64_bytes_fails_the_perturbation_replay() {
    let err = row!(LowBits, SCENARIO).unwrap_err();
    assert!(
        matches!(&err, Error::Determinism(m) if m.contains("perturbed")),
        "{err}"
    );
}

// A stateless function's joiner starts from the state alone, so signal
// history fails the later start; an unbounded one replays, and is not
// started later.
#[test]
fn signal_history_fails_the_later_start_of_a_stateless_function() {
    let err = row!(Counts, SCENARIO).unwrap_err();
    assert_eq!(
        err,
        Error::Determinism("s: the run from the later start 15 differs in dst at 15".into())
    );
    row!(CountsUnbounded, SCENARIO).unwrap();
}

#[test]
fn a_reduce_or_derive_that_clears_the_denormal_mode_fails_the_read_back() {
    for (err, when) in [
        (row!(ReduceClears, SCENARIO).unwrap_err(), "reduce"),
        (row!(DeriveClears, SCENARIO).unwrap_err(), "derive"),
    ] {
        assert_eq!(
            err,
            Error::Determinism(format!("the denormal mode does not hold after {when}"))
        );
    }
}

// The outcome is hashed whether or not process took the output's grain.
#[test]
fn the_outcome_is_hashed_without_a_grain() {
    let invalid = row!(Invalid, SCENARIO).unwrap();
    assert_ne!(invalid.outputs, row!(Valid, SCENARIO).unwrap().outputs);
}

// The harness synthesises an audio input on the channels its caps hold,
// so an input whose caps hold none cannot run.
#[test]
fn an_audio_input_without_a_channel_count_is_refused() {
    let err = row!(Audible, SCENARIO).unwrap_err();
    let refused = "the declaration is refused: input mics: its caps hold no channel count";
    assert!(matches!(&err, Error::Scenario(m) if m == refused), "{err}");
}

#[cfg(debug_assertions)]
#[test]
fn a_debug_build_skips_golden_mode_and_writes_no_row() {
    let out = std::env::temp_dir().join(format!("mfdk-golden-skip-{}", std::process::id()));
    let args = ["bin", "--mfdk-golden", "s.json", &out.to_string_lossy()].map(String::from);
    let code = golden::main::<Copy>(args);
    assert_eq!(
        format!("{code:?}"),
        format!("{:?}", std::process::ExitCode::SUCCESS)
    );
    assert!(!out.exists());
}
