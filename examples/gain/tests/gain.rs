//! The gain in the harness: each member on the channel of its place, a
//! ramp from the apply point, and the commands it refuses.

use mfdk::test::{Harness, Synth};
use mfdk::{ApplyCtx, Component};
use mfdk_example_gain::{AUDIO, AUDIO_IN, AUDIO_OUT, Cmd, Config, Gain, State};

/// Sample `n` of a mono index-stamp input.
fn stamp(n: u64) -> f32 {
    (n % 65536) as f32 / 65536.0 - 0.5
}

/// Sample `n` of channel `c` of the output tick at `index`.
fn sample(out: &[u8], c: usize, n: usize) -> f32 {
    let at = (c * 48 + n) * 4;
    f32::from_le_bytes(out[at..at + 4].try_into().unwrap())
}

fn config(channels: u16) -> Config {
    Config {
        channels,
        max_ramp_ms: 5000,
        block: 48,
    }
}

// Member n is the n-th configured name in byte-wise order and feeds channel
// n; a channel past the last member is silent.
#[test]
fn each_member_feeds_the_channel_of_its_place() {
    let run = Harness::<Gain>::with_config(config(3))
        .members(AUDIO_IN, ["audio-in-02", "audio-in-00"])
        .input(AUDIO_IN.at(1), Synth::IndexStamp)
        .run(0..96);
    let out = run.audio(AUDIO_OUT, 48);
    assert_eq!(out.len(), 3 * 48 * 4);
    for n in 0..48 {
        let got = [0, 1, 2].map(|c| sample(out, c, n));
        assert_eq!(got, [0.0, stamp(48 + n as u64), 0.0], "sample {n}");
    }
}

// A set_gain holds the channel's gain up to its apply point, moves it
// linearly over the ramp, holds the target after, and leaves the other
// channels alone.
#[test]
fn a_set_gain_ramps_its_channel_from_the_apply_point() {
    let mut h = Harness::<Gain>::with_config(config(2))
        .members(AUDIO_IN, ["audio-in-00", "audio-in-01"])
        .input(AUDIO_IN.at(0), Synth::IndexStamp)
        .input(AUDIO_IN.at(1), Synth::IndexStamp);
    let ramp = Cmd::SetGain {
        ch: 1,
        db_q8: -6 * 256,
        ramp_ms: 10,
    };
    h.command_at(4800, ramp);
    let run = h.run(0..6000);
    let factor = |q8: i32| 10f32.powf(q8 as f32 / 5120.0);
    // Before the ramp, half way through its 480 samples, and after it.
    for (tick, q8) in [(4752, 0), (5040, -768), (5280, -1536)] {
        let out = run.audio(AUDIO_OUT, tick);
        let x = stamp(tick);
        assert_eq!(sample(out, 0, 0), x, "tick {tick}");
        assert_eq!(sample(out, 1, 0), x * factor(q8), "tick {tick}");
    }
}

#[test]
fn a_set_gain_beyond_the_channels_the_gains_or_the_longest_ramp_is_refused() {
    let rates = [(AUDIO, mfdk_time::Rate::new(48_000, 1).unwrap())];
    let cfg = config(2);
    let ctx = ApplyCtx::new(&cfg, 0, None, &rates, &mfdk_time::Harness);
    let refused = |ch, db_q8, ramp_ms| {
        let mut s = State { gain: Vec::new() };
        let cmd = Cmd::SetGain { ch, db_q8, ramp_ms };
        Gain::reduce(&mut s, &cmd, &ctx).err().map(|r| r.code())
    };
    assert_eq!(refused(1, 0, 5000), None);
    assert_eq!(refused(2, 0, 0), Some("channel_out_of_range"));
    assert_eq!(refused(0, 0, 5001), Some("ramp_too_long"));
    assert_eq!(refused(0, -36_864, 0), None);
    assert_eq!(refused(0, 6_144, 0), None);
    assert_eq!(refused(0, -36_865, 0), Some("gain_out_of_range"));
    assert_eq!(refused(0, 6_145, 0), Some("gain_out_of_range"));
}

// The leader stamps on the grid of ticks, so a running function never applies
// a command inside a block: the harness moves it to the next tick, and of two
// moved to one tick the one given last holds, whatever their indices.
#[test]
fn a_command_inside_a_block_applies_at_the_next_tick() {
    let run = |commands: &[(u64, i32)]| {
        let mut h = Harness::<Gain>::with_config(config(1))
            .members(AUDIO_IN, ["audio-in-00"])
            .input(AUDIO_IN.at(0), Synth::IndexStamp);
        for &(at, db_q8) in commands {
            h.command_at(
                at,
                Cmd::SetGain {
                    ch: 0,
                    db_q8,
                    ramp_ms: 0,
                },
            );
        }
        let run = h.run(0..192);
        [48, 96].map(|tick| run.audio(AUDIO_OUT, tick).to_vec())
    };
    let at_the_tick = run(&[(96, -1536)]);
    assert_eq!(run(&[(49, -1536)]), at_the_tick);
    assert_eq!(run(&[(95, -1536)]), at_the_tick);
    assert_eq!(run(&[(90, -256), (60, -1536)]), at_the_tick);
    assert_ne!(run(&[(48, -1536)]), at_the_tick);
}

#[test]
#[should_panic(expected = "a command at 145, after the start of the range's last tick")]
fn a_command_inside_the_last_block_is_refused() {
    let mut h = Harness::<Gain>::with_config(config(1)).members(AUDIO_IN, ["audio-in-00"]);
    let cmd = Cmd::SetGain {
        ch: 0,
        db_q8: 0,
        ramp_ms: 0,
    };
    h.command_at(145, cmd);
    h.run(0..192);
}

// A ramp's samples depend on the sample index alone, not on the block an
// instance gives: the same ramp at 48 and at 960 samples a tick writes
// the same channel.
#[test]
fn a_ramps_samples_do_not_depend_on_the_block() {
    let channel_1 = |block: u32| {
        let mut h = Harness::<Gain>::with_config(Config { block, ..config(2) })
            .members(AUDIO_IN, ["audio-in-00", "audio-in-01"])
            .input(AUDIO_IN.at(1), Synth::IndexStamp);
        h.command_at(
            4800,
            Cmd::SetGain {
                ch: 1,
                db_q8: -6 * 256,
                ramp_ms: 10,
            },
        );
        let run = h.run(0..5760);
        let bytes = 4 * block as usize;
        (4800..5760)
            .step_by(block as usize)
            .flat_map(|tick| run.audio(AUDIO_OUT, tick)[bytes..2 * bytes].to_vec())
            .collect::<Vec<u8>>()
    };
    let (fine, coarse) = (channel_1(48), channel_1(960));
    assert_eq!(fine.len(), 960 * 4);
    assert!(fine == coarse);
}
