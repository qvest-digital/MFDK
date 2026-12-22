//! A per-channel gain with timed ramps: a hard-rt audio domain at 48 kHz
//! in blocks of 48 samples by default, an input family of mono flows, member `n`
//! feeding output channel `n`, and one output of `channels` channels. A
//! channel without a member is silent. `set_gain` ramps one channel to a
//! gain over a time. The gain is the command state alone, so a replica
//! that joins takes it with the state. It runs as a singleton, lockstep
//! N or two engines and a witness, at identity L3.
//!
//! `mfdk.descriptor.json` beside this crate is what it declares.

use mfdk::{
    ApplyCtx, Audio, Caps, Card, Component, Describe, Domain, Exec, Expr, Fill, Geometry, Identity,
    Idx, InFamily, Mode, Nmos, Out, Outcome, Profile, Rate, Read, Reject, StateClass, Tick,
};

/// The inputs: one mono flow per channel, member `n` on channel `n`.
pub const AUDIO_IN: InFamily<Audio> = InFamily::new("audio-in", "^audio-in-[0-9]{2}$");
/// The output, `channels` channels.
pub const AUDIO_OUT: Out<Audio> = Out::new("audio-out");
/// The clock domain of the ports.
pub const AUDIO: Domain = Domain::new("audio");

#[derive(mfdk::Parameters, Clone, PartialEq, Debug)]
pub struct Config {
    /// The output's channel count, and the most input members.
    #[mfdk(change = breaking, default = 16, range = 1..=64)]
    pub channels: u16,
    /// The longest ramp a set_gain may request.
    #[mfdk(change = key, default = 5000, range = 0..=60_000)]
    pub max_ramp_ms: u32,
    /// The samples a tick computes: 1 ms by default, at most 20 ms.
    #[mfdk(change = breaking, default = 48, range = 48..=960)]
    pub block: u32,
}

#[derive(mfdk::Commands, Clone, PartialEq, Debug)]
pub enum Cmd {
    /// Ramp channel `ch` to `db_q8` 1/256 dB over `ramp_ms`, from its gain
    /// at the apply point.
    #[mfdk(name = "set_gain", keys = ["/gain"], affects = [AUDIO_OUT])]
    SetGain {
        ch: u16,
        /// -144 dB to +24 dB, as `reduce` holds it.
        #[mfdk(range = -36_864..=6_144)]
        db_q8: i32,
        #[mfdk(default = 0)]
        ramp_ms: u32,
    },
}

#[derive(mfdk::State, Clone, PartialEq, Debug)]
#[mfdk(version = 1)]
pub struct State {
    /// Each channel's ramp; a channel past the last holds 0 dB.
    #[mfdk(max_len = 64)]
    pub gain: Vec<Ramp>,
}

/// A gain going from `from_q8` to `to_q8` 1/256 dB, linearly over the
/// `len` samples from sample `start`.
#[derive(mfdk::State, Clone, Copy, PartialEq, Debug)]
pub struct Ramp {
    pub from_q8: i32,
    pub to_q8: i32,
    pub start: Idx,
    pub len: u32,
}

impl Ramp {
    /// The gain at sample `i`, 1/256 dB.
    pub fn at(&self, i: u64) -> i32 {
        match i.checked_sub(self.start.0) {
            None => self.from_q8,
            Some(done) if done >= u64::from(self.len) => self.to_q8,
            Some(done) => {
                let moved = (i64::from(self.to_q8) - i64::from(self.from_q8)) * done as i64;
                self.from_q8 + (moved / i64::from(self.len)) as i32
            }
        }
    }
}

/// The linear factor of a gain of `q8` 1/256 dB, `10^(q8 / 5120)`.
/// Built from a floor, additions, multiplications and divisions, which
/// IEEE 754 rounds exactly and so every target alike, rather than from a
/// libm `pow`, whose rounding IEEE 754 leaves to each libm.
fn factor(q8: i32) -> f32 {
    // A whole power of two times 2^f, f in [0, 1); past 2^200 either way
    // the f32 is infinite or zero.
    let x = (f64::from(q8) * (std::f64::consts::LOG2_10 / 5120.0)).clamp(-200.0, 200.0);
    let n = x.floor();
    // 2^f = e^(f ln 2) by its series, to well below an f32's precision.
    let t = (x - n) * std::f64::consts::LN_2;
    let (mut sum, mut term) = (1.0, 1.0);
    for k in 1..=16 {
        term *= t / f64::from(k);
        sum += term;
    }
    let whole = f64::from_bits(((n as i64 + 1023) as u64) << 52);
    (sum * whole) as f32
}

#[mfdk::function(name = "gain", compute_version = 1)]
#[derive(Default)]
pub struct Gain;

impl Component for Gain {
    type Config = Config;
    type Command = Cmd;
    type State = State;
    type Params = State;

    fn describe(d: &mut Describe) {
        d.profile(Profile::per_booking(Mode::Lockstep).witness())
            .replicas(3, 3..=7)
            .state_class(StateClass::Stateless);
        d.nmos(Nmos::on());
        d.domain(AUDIO)
            .rate(Rate::lit(48_000, 1))
            .block(Expr::param(Config::BLOCK))
            .execution(Exec::HardRt)
            // At the largest block; 100 us at the default.
            .compute_us(2000);
        d.input(AUDIO_IN)
            .formats(["audio/float32"])
            .caps(Caps::audio(["audio/float32"]).channels(1))
            .card(Card::param(Config::CHANNELS))
            .fill(Fill::Silence)
            .nmos_receiver();
        d.output(AUDIO_OUT)
            .domain(AUDIO)
            .format("audio/float32")
            .identity(Identity::L3)
            .nmos_sender()
            .geometry(Geometry::audio(Expr::param(Config::CHANNELS)));
    }

    fn reduce(s: &mut State, cmd: &Cmd, ctx: &ApplyCtx<'_, Config>) -> Result<(), Reject> {
        let Cmd::SetGain { ch, db_q8, ramp_ms } = *cmd;
        if ch >= ctx.config().channels {
            return Err(Reject::new("channel_out_of_range"));
        }
        if ramp_ms > ctx.config().max_ramp_ms {
            return Err(Reject::new("ramp_too_long"));
        }
        // Within it, a ramp's arithmetic cannot overflow and every factor
        // is finite, so a silent sample stays 0 rather than a NaN whose
        // bits differ by target.
        if !(-36_864..=6_144).contains(&db_q8) {
            return Err(Reject::new("gain_out_of_range"));
        }
        let ch = usize::from(ch);
        if s.gain.len() <= ch {
            s.gain.resize(ch + 1, Ramp::default());
        }
        let start = ctx.index(AUDIO);
        s.gain[ch] = Ramp {
            from_q8: s.gain[ch].at(start),
            to_q8: db_q8,
            start: Idx(start),
            len: u32::try_from(ctx.samples(AUDIO, u64::from(ramp_ms))).unwrap_or(u32::MAX),
        };
        Ok(())
    }

    fn derive(s: &State, _: &Config) -> State {
        s.clone()
    }

    fn process(&mut self, t: &mut Tick<'_>, p: &State) -> Outcome {
        let first = t.index();
        let (ins, mut outs) = t.split();
        let out = outs.samples(AUDIO_OUT);
        for ch in 0..out.channels() {
            let ramp = p.gain.get(ch).copied().unwrap_or_default();
            let input = match ins.samples(AUDIO_IN.at(ch)) {
                Read::Ready(x) | Read::Filled(x) => x.channel(0),
                Read::Missing => [&[][..], &[][..]],
            };
            let mut input = input.into_iter().flat_map(|part| part.as_chunks::<4>().0);
            let [a, b] = out.channel(ch);
            let samples = a.as_chunks_mut::<4>().0.iter_mut();
            // Outside a ramp every sample has the same gain.
            let mut held = (ramp.at(first), factor(ramp.at(first)));
            for (i, sample) in (first..).zip(samples.chain(b.as_chunks_mut::<4>().0)) {
                let x = input.next().map_or(0.0, |x| f32::from_le_bytes(*x));
                let q8 = ramp.at(i);
                if q8 != held.0 {
                    held = (q8, factor(q8));
                }
                *sample = (x * held.1).to_le_bytes();
            }
        }
        Outcome::Write
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A ramp holds its start gain up to its start, moves linearly over its
    // length and holds its target after; a ramp of no length is a step.
    #[test]
    fn a_ramp_moves_linearly_from_its_start_over_its_length() {
        let ramp = Ramp {
            from_q8: -1000,
            to_q8: 1000,
            start: Idx(100),
            len: 4,
        };
        let at: Vec<i32> = (99..106).map(|i| ramp.at(i)).collect();
        assert_eq!(at, [-1000, -1000, -500, 0, 500, 1000, 1000]);
        let step = Ramp { len: 0, ..ramp };
        assert_eq!((step.at(99), step.at(100)), (-1000, 1000));
        // The span of two gains is wider than an i32.
        let wide = Ramp {
            from_q8: i32::MIN,
            to_q8: i32::MAX,
            start: Idx(0),
            len: 2,
        };
        assert_eq!(wide.at(1), -1);
    }

    #[test]
    fn a_gain_of_minus_six_db_about_halves() {
        assert_eq!(factor(0), 1.0);
        assert!((factor(-6 * 256) - 0.501).abs() < 0.001);
    }

    // The factor is the same bits on every target: CI runs this on each
    // arch it tests.
    #[test]
    fn the_factor_is_pinned_to_its_bits() {
        let bits =
            [-6 * 256, 20 * 256, 1, -144 * 256, i32::MAX, i32::MIN].map(|q8| factor(q8).to_bits());
        // -6 dB, 10.0 at 20 dB, 1/256 dB, -144 dB, infinity and zero.
        assert_eq!(
            bits,
            [
                0x3f004dce, 0x41200000, 0x3f800ebd, 0x33877f3f, 0x7f800000, 0x00000000
            ]
        );
    }
}
