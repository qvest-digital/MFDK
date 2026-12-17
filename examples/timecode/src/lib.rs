//! An ST 12-2 timecode generator: one L3 data output of ATC packets in
//! SMPTE 291 data grains, on a soft-rt pull domain at the grain rate. It
//! runs as a singleton, lockstep N or two engines and a witness, chosen
//! per booking, a singleton by default.
//!
//! This is its declaration; `mfdk.descriptor.json` beside this crate is
//! what it declares.

use mfdk::{
    Component, Data, Describe, Domain, Exec, Identity, Idx, Mode, Nmos, Out, Profile, Rate,
    Rational,
};

/// The timecode output.
pub const TC: Out<Data> = Out::new("timecode");
/// The clock domain of the output.
pub const TICK: Domain = Domain::new("tc");

#[derive(mfdk::Parameters, Clone, PartialEq, Debug)]
pub struct Config {
    /// Frame rate of the timecode grid.
    #[mfdk(
        change = breaking,
        default = "50/1",
        one_of = ["24/1", "25/1", "30000/1001", "30/1", "50/1", "60000/1001", "60/1"]
    )]
    pub grain_rate: Rational,
    /// Drop-frame labels (29.97 and 59.94 only).
    #[mfdk(change = breaking, default = false)]
    pub drop_frame: bool,
    /// TAI minus UTC in seconds, for time-of-day mode.
    #[mfdk(change = key, default = 37)]
    pub tai_utc_s: i32,
    /// Local offset from UTC in seconds, for time-of-day mode.
    #[mfdk(change = key, default = 0)]
    pub utc_offset_s: i32,
}

#[derive(mfdk::Commands, Clone, PartialEq, Debug)]
pub enum Cmd {
    /// Free-run from `tc_frames`, frames since midnight, at the apply
    /// point.
    #[mfdk(name = "jam", keys = ["/mode", "/at", "/tc_frames"], affects = [TC])]
    Jam { tc_frames: u32 },
    /// Follow the time of day.
    #[mfdk(name = "time_of_day", keys = ["/mode"], affects = [TC])]
    TimeOfDay {},
    /// Set the user bits of every label.
    #[mfdk(name = "set_user_bits", keys = ["/user_bits"], affects = [TC])]
    SetUserBits { bits: u32 },
}

/// `mode` is 0 for time of day and 1 for free-run; a `u32`, as the C
/// declaration of the same function has no enum.
#[derive(mfdk::State, Clone, Copy, PartialEq, Debug)]
#[mfdk(version = 1)]
pub struct State {
    pub mode: u32,
    pub at: Idx,
    pub tc_frames: u32,
    pub user_bits: u32,
}

#[mfdk::function(name = "tcgen", compute_version = 1)]
pub struct TcGen;

impl Component for TcGen {
    type Config = Config;
    type Command = Cmd;
    type State = State;

    fn describe(d: &mut Describe) {
        d.profile(Profile::per_booking(Mode::Lockstep).witness())
            .replicas(3, 3..=7);
        d.nmos(Nmos::on());
        d.domain(TICK)
            .rate(Rate::param(Config::GRAIN_RATE))
            .execution(Exec::SoftRtPull)
            .compute_us(1_000);
        d.output(TC)
            .domain(TICK)
            .format("video/smpte291")
            .identity(Identity::L3)
            .nmos_sender()
            .anc(&[(0x60, 0x60)]);
    }
}

#[cfg(test)]
mod tests {
    use super::TcGen;
    use mfdk::Function;

    #[test]
    fn the_function_attribute_names_the_function() {
        assert_eq!(<TcGen as Function>::NAME, "tcgen");
        assert_eq!(<TcGen as Function>::COMPUTE_VERSION, 1);
    }
}
