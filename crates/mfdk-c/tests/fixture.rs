//! The C fixtures of `tests/fixture/fixture.c`, run through the offline
//! harness: event ports, the signal state, a suspect tick's reason and a
//! pull process that waits.

use std::ffi::CStr;
use std::sync::{Mutex, MutexGuard};

use mfdk::test::{Harness, Synth};
use mfdk::{AsValue, Component, Data, Envelope, Event, In, Out, Outcome, Port};
use mfdk_c::bindings::{
    MFDK_APPLY_RELATIVE, MFDK_EFFECT_SET, MFDK_EFFECT_STEP, MFDK_ERR_DESCRIBE, MFDK_KIND_AUDIO,
    MFDK_KIND_DATA, MFDK_KIND_VIDEO, MFDK_TFF, mfdk_command_desc, mfdk_function, mfdk_output_desc,
};
use mfdk_c::function::{CCommand, CConfig, CFn};
use mfdk_describe::declare::Commands;
use mfdk_replica::decide::{self, Unresolved};
use mfdk_replica::entry::{Late, Verdict};

#[link(name = "mfdk_c_fixture", kind = "static")]
unsafe extern "C" {
    static fx_copy: mfdk_function;
    static fx_events: mfdk_function;
    static fx_wrong_media: mfdk_function;
    static fx_audio: mfdk_function;
    static fx_wait: mfdk_function;
    static fx_wait_hard: mfdk_function;
    static fx_wait_old: mfdk_function;
    static fx_commands: mfdk_function;
    static fx_output: mfdk_function;
    static fx_count: mfdk_function;
    static fx_constant: mfdk_function;
}

/// One function is declared per process at a time: each test holds this
/// while it holds one.
static ONE: Mutex<()> = Mutex::new(());

/// The process's one function, released when the test ends, a failed one
/// too, so the next test can hold its own.
struct One {
    _lock: MutexGuard<'static, ()>,
}

impl Drop for One {
    fn drop(&mut self) {
        mfdk_c::release();
    }
}

fn one() -> One {
    One {
        _lock: ONE.lock().unwrap_or_else(|e| e.into_inner()),
    }
}

#[test]
fn events_signal_state_and_suspect_reach_the_c_function() {
    let _one = one();
    // SAFETY: the fixture's table is a static the C code initialises.
    mfdk_c::hold(unsafe { fx_events }).expect("fx_events declares");
    let run = Harness::<CFn>::new()
        .input(In::<Event>::new("in"), Synth::IndexStamp)
        .run(0..10);
    for i in 0..10u64 {
        let want = if i % 5 == 3 {
            Outcome::Suspect("every fifth")
        } else {
            Outcome::Write
        };
        assert_eq!(run.outcome(i), Some(want), "tick {i}");
        let grain = run.data(Out::<Data>::new("out"), i);
        let events: Vec<&[u8]> = Envelope::read(grain).unwrap().events().collect();
        let mut first = i.to_le_bytes().to_vec();
        // The signal state counts the ticks, the first one 1.
        first.extend((i + 1).to_le_bytes());
        if i == 4 {
            // An output process wrote no event to carries an empty
            // envelope.
            assert!(events.is_empty());
        } else {
            assert_eq!(events, [&first[..], b"x"], "tick {i}");
        }
    }
}

#[test]
fn a_c_pull_process_that_waits_runs_its_ticks() {
    let _one = one();
    // SAFETY: the fixture's table is a static the C code initialises.
    mfdk_c::hold(unsafe { fx_wait }).expect("fx_wait declares");
    each_tick_writes_its_index();
}

// A table from before minor 6 ends where process_pull begins: the bytes
// past its struct_size are not read, so its ticks run process.
#[test]
fn a_table_sized_before_process_pull_runs_process() {
    let _one = one();
    // SAFETY: the fixture's table is a static the C code initialises,
    // with its struct_size bytes readable.
    let table = unsafe { mfdk_c::decl::read(&raw const fx_wait_old) }.unwrap();
    mfdk_c::hold(table).expect("fx_wait_old declares");
    each_tick_writes_its_index();
}

/// Runs the function held for ticks 0 to 3 and checks each wrote its
/// index.
fn each_tick_writes_its_index() {
    let run = Harness::<CFn>::new().run(0..4);
    for i in 0..4u64 {
        assert_eq!(run.outcome(i), Some(Outcome::Write), "tick {i}");
        let grain = run.data(Out::<Data>::new("out"), i);
        assert_eq!(grain[..8], i.to_le_bytes(), "tick {i}");
    }
}

#[test]
fn process_pull_on_a_hard_rt_domain_is_refused() {
    let _one = one();
    // SAFETY: the fixture's table is a static the C code initialises.
    let refused = mfdk_c::hold(unsafe { fx_wait_hard }).unwrap_err();
    assert_eq!(
        refused,
        (
            MFDK_ERR_DESCRIBE,
            "process_pull runs a soft-rt pull domain only".into()
        )
    );
}

#[test]
fn audio_receiver_refuses_a_video_format() {
    let _one = one();
    // SAFETY: the C fixture owns the table and callbacks.
    let (status, why) = mfdk_c::hold(unsafe { fx_wrong_media }).unwrap_err();
    assert_eq!(status, MFDK_ERR_DESCRIBE);
    assert!(why.contains("receiver media type"), "{why}");
}

#[test]
fn audio_ports_match_the_rust_declaration() {
    use mfdk::{Audio, Caps, Component, Describe, Domain, Exec, Fill, Function, Geometry, Rate};
    #[derive(Default)]
    struct Mixer;
    impl Function for Mixer {
        const NAME: &'static str = "mixer";
        const COMPUTE_VERSION: u32 = 1;
    }
    impl Component for Mixer {
        type Config = <CFn as Component>::Config;
        type State = <CFn as Component>::State;
        type Command = mfdk::NoCommands;
        type Params = ();
        fn describe(d: &mut Describe) {
            let a = Domain::new("a");
            d.domain(a)
                .rate(Rate::lit(48000, 1))
                .block(480u32)
                .execution(Exec::SoftRtPull)
                .compute_us(100);
            d.input(In::<Audio>::new("in"))
                .formats(["audio/float32"])
                .caps(Caps::audio(["audio/float32"]).channels(1))
                .group("mix")
                .role("Main")
                .fill(Fill::Silence);
            d.output(Out::<Audio>::new("out"))
                .domain(a)
                .format("audio/float32")
                .geometry(Geometry::audio(1u32.into()))
                .group("mix");
        }
        fn reduce(
            _: &mut Self::State,
            _: &Self::Command,
            _: &mfdk::ApplyCtx<'_, Self::Config>,
        ) -> Result<(), mfdk::Reject> {
            Ok(())
        }
        fn derive(_: &Self::State, _: &Self::Config) {}
        fn process(&mut self, _: &mut mfdk::Tick<'_>, _: &()) -> Outcome {
            Outcome::Write
        }
    }
    let _one = one();
    // SAFETY: the C fixture owns the static table and its callbacks.
    let bytes = mfdk_c::hold(unsafe { fx_audio }).unwrap();
    let c: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let rust = mfdk_describe::descriptor::descriptor::<Mixer>().unwrap();
    for ports in ["inputs", "outputs"] {
        assert_eq!(c["components"][0][ports], rust["components"][0][ports]);
    }
}

/// `fx_command_list` of the fixture.
#[repr(C)]
struct CommandList {
    commands: *const mfdk_command_desc,
    n: u32,
}

/// The reason a function declaring `commands` is refused for, `None` when
/// it is not.
fn refusal(commands: &[mfdk_command_desc]) -> Option<String> {
    let list = CommandList {
        commands: commands.as_ptr(),
        n: commands.len() as u32,
    };
    // SAFETY: the fixture's table is a static the C code initialises.
    refused(unsafe { fx_commands }, &raw const list)
}

/// The reason `table` is refused for with `user` as its user pointer.
fn refused<T>(mut table: mfdk_function, user: *const T) -> Option<String> {
    table.user = user.cast_mut().cast();
    let held = mfdk_c::hold(table);
    mfdk_c::release();
    held.err().map(|(status, why)| {
        assert_eq!(status, MFDK_ERR_DESCRIBE, "{why}");
        why
    })
}

// A C command keeps the rules the Rust derive holds its commands to, and
// a refusal names the command.
#[test]
fn a_c_command_keeps_the_rules_of_a_rust_one() {
    let _one = one();
    let keys = |key: &'static CStr| [key.as_ptr()];
    let (level, bare, placeholder) = (keys(c"/level"), keys(c"level"), keys(c"/{ch}"));
    let set = mfdk_command_desc {
        struct_size: size_of::<mfdk_command_desc>() as u32,
        type_id: 1,
        name: c"set_level".as_ptr(),
        args: std::ptr::null(),
        nargs: 0,
        args_size: 0,
        keys: level.as_ptr(),
        nkeys: 1,
        effect: 0,
        modes: 0,
        max_ahead_ms: 0,
        late: 0,
        lock: 0,
        role: 0,
        doc: std::ptr::null(),
    };
    let day = mfdk_command_desc {
        type_id: 2,
        name: c"cut".as_ptr(),
        modes: MFDK_APPLY_RELATIVE,
        max_ahead_ms: 86_400_000,
        ..set
    };
    assert_eq!(refusal(&[set, day]), None);
    let twice = mfdk_command_desc { type_id: 2, ..set };
    let why = refusal(&[set, twice]).expect("a repeated name");
    assert!(why.contains("declared twice"), "{why}");
    assert!(why.contains("/commands/set_level"), "{why}");
    for (command, at) in [
        (
            mfdk_command_desc {
                name: c"Set Level".as_ptr(),
                ..set
            },
            "/commands/Set Level",
        ),
        (
            mfdk_command_desc {
                keys: bare.as_ptr(),
                ..set
            },
            "/commands/set_level/keys/0",
        ),
        (
            mfdk_command_desc {
                keys: placeholder.as_ptr(),
                ..set
            },
            "/commands/set_level/keys/0",
        ),
        (
            mfdk_command_desc {
                max_ahead_ms: 86_400_001,
                ..set
            },
            "/commands/set_level/timing/maxAheadMs",
        ),
        // No double holds this one, so canonical JSON cannot either.
        (
            mfdk_command_desc {
                max_ahead_ms: (1 << 53) + 1,
                ..set
            },
            "/commands/set_level/timing/maxAheadMs",
        ),
        (
            mfdk_command_desc { effect: 2, ..set },
            "command set_level: no effect 2",
        ),
        (
            mfdk_command_desc { modes: 8, ..set },
            "command set_level: modes 0x8 has bits other than MFDK_APPLY_IMMEDIATE",
        ),
        (
            mfdk_command_desc {
                modes: 8 | MFDK_APPLY_RELATIVE,
                ..set
            },
            "command set_level: modes 0xc has bits other than MFDK_APPLY_IMMEDIATE",
        ),
    ] {
        let why = refusal(&[command]).unwrap_or_else(|| panic!("accepted: {at}"));
        assert!(why.contains(at), "{at}: {why}");
    }
}

/// The count after two `add` commands of `effect` that an engine held
/// unresolved past their apply points, each decided by the declaration.
fn count_of_two_late(effect: u32) -> u64 {
    // SAFETY: the fixture's table is a static the C code initialises.
    let mut table = unsafe { fx_count };
    table.user = (&raw const effect).cast_mut().cast();
    let descriptor = mfdk_c::hold(table).expect("fx_count declares");
    let descriptor: serde_json::Value = serde_json::from_slice(&descriptor).unwrap();
    let add = &mfdk_runtime::replica::api::decls(&descriptor["components"][0])["add"];
    let late = Unresolved {
        late: Late::Earliest,
        restamps: 0,
        released: false,
        keys: &add.keys,
    };
    let mut h = Harness::<CFn>::new();
    for others in [1, 0] {
        let later = (0..others).filter(|_| add.set).map(|_| &add.keys[..]);
        if let Verdict::Restamp { apply_ns, .. } = decide::verdict(&late, later, 5) {
            let command = CCommand::from_args("add", &serde_json::json!({}));
            h.command_at(apply_ns, command.unwrap().unwrap());
        }
    }
    let run = h.run(0..8);
    let grain = run.data(Out::<Data>::new("out"), 7);
    u64::from_le_bytes(grain[..8].try_into().unwrap())
}

// Of two late commands on one key the second replaces a `set`; a `step`
// such as "+1" stays, so both count.
#[test]
fn two_late_steps_of_a_c_function_both_count() {
    let _one = one();
    assert_eq!(count_of_two_late(MFDK_EFFECT_STEP), 2);
    mfdk_c::release();
    assert_eq!(count_of_two_late(MFDK_EFFECT_SET), 1);
}

// A setting of another kind of output is refused, never dropped.
#[test]
fn an_output_refuses_the_settings_of_another_kind() {
    let _one = one();
    // SAFETY: zero is a valid value of every member, NULL for a pointer.
    let zero: mfdk_output_desc = unsafe { std::mem::zeroed() };
    let data = mfdk_output_desc {
        struct_size: size_of::<mfdk_output_desc>() as u32,
        kind: MFDK_KIND_DATA,
        name: c"out".as_ptr(),
        domain: c"d".as_ptr(),
        format: c"video/smpte291".as_ptr(),
        ..zero
    };
    let video = mfdk_output_desc {
        kind: MFDK_KIND_VIDEO,
        format: c"video/v210".as_ptr(),
        width: 1920,
        height: 1080,
        ..data
    };
    let audio = mfdk_output_desc {
        kind: MFDK_KIND_AUDIO,
        format: c"audio/float32".as_ptr(),
        channels: 2,
        ..data
    };
    // SAFETY: the fixture's table is a static the C code initialises.
    let refusal = |o: mfdk_output_desc| refused(unsafe { fx_output }, &raw const o);
    for output in [data, video, audio] {
        assert_eq!(refusal(output), None);
    }
    for output in [
        mfdk_output_desc {
            channels: 2,
            ..data
        },
        mfdk_output_desc {
            width: 2,
            height: 2,
            ..data
        },
        mfdk_output_desc {
            interlace: MFDK_TFF,
            ..data
        },
        mfdk_output_desc {
            capacity: 1,
            max_event_bytes: 8,
            ..data
        },
        mfdk_output_desc {
            channels: 2,
            ..video
        },
        mfdk_output_desc {
            capacity: 1,
            max_event_bytes: 8,
            ..video
        },
        mfdk_output_desc {
            max_bytes: 8,
            ..video
        },
        mfdk_output_desc {
            interlace: MFDK_TFF,
            ..audio
        },
        mfdk_output_desc {
            capacity: 1,
            max_event_bytes: 8,
            ..audio
        },
    ] {
        assert!(refusal(output).is_some(), "accepted: {output:?}");
    }
}

// Inputs and outputs are numbered apart, so the function is told which of
// the two a port is; "in" is input 1 and "out" output 0.
#[test]
fn a_c_function_gives_the_content_of_its_constant_fills() {
    let _one = one();
    // SAFETY: the fixture's table is a static the C code initialises.
    mfdk_c::hold(unsafe { fx_constant }).expect("fx_constant declares");
    let config = CConfig::from_value(&serde_json::json!({"level": 9})).unwrap();
    assert_eq!(CFn::constant(Port::Input("in"), &config), b"none yet");
    assert_eq!(CFn::constant(Port::Output("out"), &config), [9; 4096]);
    // The C function writes a part for its other input and then refuses it:
    // the part is not its content.
    assert!(CFn::constant(Port::Input("first"), &config).is_empty());
}

// A table without the callback is refused as it is declared, not as an instance starts.
#[test]
fn a_constant_fill_without_a_callback_for_its_content_is_refused() {
    let _one = one();
    // SAFETY: the fixture's table is a static the C code initialises.
    let table = unsafe { fx_constant };
    let without = mfdk_function {
        constant: None,
        ..table
    };
    let (status, why) = mfdk_c::hold(without).unwrap_err();
    assert_eq!(status, MFDK_ERR_DESCRIBE);
    assert!(
        why.contains("input in fills with MFDK_FILL_CONSTANT"),
        "{why}"
    );
}

#[test]
fn a_declared_state_bound_is_the_descriptors() {
    let _one = one();
    // SAFETY: the fixture's table is a static the C code initialises.
    mfdk_c::hold(unsafe { fx_copy }).expect("fx_copy declares");
    let c = mfdk_describe::descriptor::descriptor::<CFn>().unwrap();
    assert_eq!(c["components"][0]["state"]["maxBytes"], 4096);
}
