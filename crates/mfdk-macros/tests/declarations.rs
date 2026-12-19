//! The derives over a timecode generator, a gain function and a switcher:
//! what each declares, and its values through the canonical codec.

use mfdk::{Commands, Idx, Param, Rational, State};
use mfdk_describe::codec::{self, ErrorKind};
use mfdk_describe::declare::{AsValue, OutputName, Vocabulary};
use mfdk_describe::vocab::Docs;
use serde_json::json;

struct Out(&'static str);

impl OutputName for Out {
    fn output_name(&self) -> &str {
        self.0
    }
}

const TC: Out = Out("timecode");
const AUDIO_OUT: Out = Out("audio-out");

#[derive(mfdk::Parameters, Clone, PartialEq, Debug)]
pub struct TcConfig {
    /// Frame rate of the timecode grid.
    #[mfdk(change = breaking, default = "50/1")]
    pub grain_rate: Rational,
    /// Drop-frame labels (29.97 and 59.94 only).
    #[mfdk(change = breaking, default = false)]
    pub drop_frame: bool,
    /// TAI minus UTC in seconds, for time-of-day mode.
    #[mfdk(change = key, default = 37)]
    pub tai_utc_s: i32,
    #[mfdk(change = roll, default = 0)]
    utc_offset_s: i32,
}

#[derive(mfdk::Commands, Clone, PartialEq, Debug)]
pub enum TcCmd {
    #[mfdk(name = "jam", keys = ["/mode", "/at", "/tc_frames"], affects = [TC])]
    Jam { tc_frames: u32 },
    #[mfdk(name = "time_of_day", keys = ["/mode"], affects = [TC])]
    TimeOfDay {},
    #[mfdk(name = "set_user_bits", keys = ["/user_bits"], affects = [TC])]
    SetUserBits { bits: u32 },
}

#[derive(mfdk::State, Clone, Copy, PartialEq, Debug)]
#[mfdk(version = 1)]
pub struct TcState {
    pub mode: u32,
    pub at: Idx,
    pub tc_frames: u32,
    pub user_bits: u32,
}

#[derive(mfdk::Parameters, Clone, PartialEq)]
pub struct GainConfig {
    /// Output channel count; part of the output geometry.
    #[mfdk(change = breaking, default = 16, range = 1..=64)]
    pub channels: u16,
    /// Longest ramp a set_gain may request.
    #[mfdk(change = key, default = 5000, range = 0..=60_000)]
    pub max_ramp_ms: u32,
}

#[derive(mfdk::Commands, Clone, PartialEq, Debug)]
pub enum GainCmd {
    /// Ramp one channel to a gain.
    #[mfdk(name = "set_gain", keys = ["/gain"], affects = [AUDIO_OUT])]
    SetGain {
        ch: u16,
        db_q8: i32,
        #[mfdk(default = 0)]
        ramp_ms: u32,
    },
    /// Mute or unmute one channel.
    #[mfdk(name = "set_mute", keys = ["/mute"], affects = [AUDIO_OUT], role = operator)]
    SetMute { ch: u16, mute: bool },
}

#[derive(mfdk::State, Clone, PartialEq, Debug)]
#[mfdk(version = 1)]
pub struct GainState {
    #[mfdk(max_len = 64)]
    pub gain: Vec<Ramp>,
    #[mfdk(max_len = 64)]
    pub mute: Vec<bool>,
}

#[derive(mfdk::State, Clone, Copy, PartialEq, Debug)]
pub struct Ramp {
    pub from_q8: i32,
    pub to_q8: i32,
    pub start: mfdk::Idx,
    pub len: u32,
}

#[derive(mfdk::State, Clone, PartialEq, Debug)]
#[mfdk(version = 1)]
pub struct SwitcherState {
    #[mfdk(range = 0..=15)]
    program: u8,
    #[mfdk(range = 0..=15)]
    preview: u8,
    transition: Option<Ramp>,
    #[mfdk(view = skip, max_len = 4096)]
    lut_cache: Vec<u8>,
    #[mfdk(default = Wipe::Mix)]
    wipe: Wipe,
}

#[derive(mfdk::State, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Debug)]
pub enum Wipe {
    #[default]
    Cut,
    Mix,
    BarnDoor,
}

#[derive(mfdk::Commands, Clone, PartialEq, Debug)]
pub enum SwitcherCmd {
    #[mfdk(name = "cut", keys = ["/program", "/preview", "/transition"], role = operator,
           ui(label = "Cut", group = "transition"))]
    Cut,
    #[mfdk(name = "tbar", keys = ["/program", "/preview", "/transition"], role = operator,
           ui(label = "T-bar", continuous, max_rate_hz = 50))]
    TBar {
        #[mfdk(range = 0..=1000)]
        position: u16,
    },
    #[mfdk(lock = scheduled, role = admin,
           timing(modes = [absolute, immediate], max_ahead_ms = 86_400_000, late = reject))]
    LoadLut {
        #[mfdk(max_len = 32)]
        name: Option<String>,
    },
    #[mfdk(effect = step, quantise = tick, keys = ["/program", "/preview"])]
    Next,
}

#[test]
fn parameters_carry_doc_default_change_and_range() {
    assert_eq!(
        TcConfig::ty().vocabulary(Docs::Include).unwrap(),
        json!({"struct": {
            "grain_rate": {
                "rational": {}, "default": {"numerator": 50, "denominator": 1},
                "change": "breaking", "description": "Frame rate of the timecode grid.",
            },
            "drop_frame": {
                "bool": {}, "default": false, "change": "breaking",
                "description": "Drop-frame labels (29.97 and 59.94 only).",
            },
            "tai_utc_s": {
                "i32": {}, "default": 37, "change": "key",
                "description": "TAI minus UTC in seconds, for time-of-day mode.",
            },
            "utc_offset_s": {"i32": {}, "default": 0, "change": "roll"},
        }})
    );
    TcConfig::ty().validate_parameters().unwrap();
    assert_eq!(
        GainConfig::ty().vocabulary(Docs::Omit).unwrap()["struct"]["channels"],
        json!({"u16": {"range": [1, 64]}, "default": 16, "change": "breaking"})
    );
}

#[test]
fn each_parameter_has_a_const_naming_it() {
    let rate: Param<Rational> = TcConfig::GRAIN_RATE;
    assert_eq!(rate.name(), "grain_rate");
    assert_eq!(GainConfig::CHANNELS.name(), "channels");
    assert_eq!(TcConfig::UTC_OFFSET_S.name(), "utc_offset_s");
}

#[test]
fn parameters_read_booking_values_with_their_defaults() {
    let bytes = codec::encode(&TcConfig::ty(), &json!({"tai_utc_s": 38})).unwrap();
    let config = TcConfig::decode(&bytes).unwrap();
    assert_eq!(config.grain_rate, Rational::new(50, 1));
    assert_eq!(config.tai_utc_s, 38);
    let e = codec::encode(&GainConfig::ty(), &json!({"channels": 65})).unwrap_err();
    assert_eq!(
        (e.kind, e.at.as_str()),
        (ErrorKind::OutOfRange, "/channels")
    );
}

#[test]
fn commands_render_their_entries() {
    let commands = GainCmd::commands();
    assert_eq!(
        commands[0].entry(Docs::Include).unwrap(),
        json!({
            "args": {"ch": {"u16": {}}, "db_q8": {"i32": {}}, "ramp_ms": {"u32": {}, "default": 0}},
            "keys": ["/gain"],
            "affects": ["audio-out"],
            "effect": "set",
            "quantise": {"mode": "tick"},
            "timing": {"modes": ["immediate", "absolute", "relative"], "maxAheadMs": 300000, "late": "earliest"},
            "lock": "none",
            "role": "operator",
            "description": "Ramp one channel to a gain.",
        })
    );
    assert_eq!(commands[1].name, "set_mute");
    let tc = TcCmd::commands();
    assert_eq!(tc[1].entry(Docs::Omit).unwrap()["args"], json!({}));
    assert_eq!(
        tc[0].entry(Docs::Omit).unwrap()["keys"],
        json!(["/at", "/mode", "/tc_frames"])
    );
}

#[test]
fn command_attributes_reach_the_entry() {
    let commands = SwitcherCmd::commands();
    let cut = commands[0].entry(Docs::Include).unwrap();
    assert_eq!(
        cut["ui"],
        json!({"label": "Cut", "group": "transition", "continuous": false})
    );
    assert!(cut.get("affects").is_none());
    let tbar = commands[1].entry(Docs::Include).unwrap();
    assert_eq!(
        tbar["ui"],
        json!({"label": "T-bar", "continuous": true, "maxRateHz": 50})
    );
    assert_eq!(
        tbar["args"]["position"],
        json!({"u16": {"range": [0, 1000]}})
    );
    assert!(commands[1].entry(Docs::Omit).unwrap().get("ui").is_none());
    let load = commands[2].entry(Docs::Omit).unwrap();
    assert_eq!(commands[2].name, "load_lut");
    assert_eq!(load["keys"], json!(["/load_lut"]));
    assert_eq!(
        load["timing"],
        json!({"modes": ["immediate", "absolute"], "maxAheadMs": 86400000, "late": "reject"})
    );
    assert_eq!(
        (load["lock"].clone(), load["role"].clone()),
        (json!("scheduled"), json!("admin"))
    );
    assert_eq!(
        load["args"]["name"],
        json!({"option": {"string": {"maxLen": 32}}})
    );
    assert_eq!(load["effect"], json!("set"));
    let next = commands[3].entry(Docs::Omit).unwrap();
    assert_eq!(next["effect"], json!("step"));
    assert_eq!(next["quantise"], json!({"mode": "tick"}));
}

#[test]
fn command_arguments_have_closed_schemas() {
    let schema = GainCmd::commands()[0].args_type().json_schema().unwrap();
    assert_eq!(schema["additionalProperties"], json!(false));
    assert_eq!(schema["required"], json!(["ch", "db_q8"]));
}

#[test]
fn commands_cross_by_name_and_arguments() {
    let cmd = GainCmd::SetGain {
        ch: 2,
        db_q8: -256,
        ramp_ms: 0,
    };
    assert_eq!(cmd.name(), "set_gain");
    let declared = &GainCmd::commands()[0];
    let bytes = codec::encode(&declared.args_type(), &cmd.args()).unwrap();
    assert_eq!(bytes, br#"{"ch":2,"db_q8":-256}"#);
    let full = codec::decode(&declared.args_type(), &bytes).unwrap();
    assert_eq!(GainCmd::from_args("set_gain", &full).unwrap().unwrap(), cmd);
    assert!(GainCmd::from_args("set_volume", &full).is_none());
    let unit = SwitcherCmd::from_args("cut", &json!({})).unwrap().unwrap();
    assert_eq!((unit.name(), unit.args()), ("cut", json!({})));
    let e = GainCmd::from_args("set_mute", &json!({"ch": 1}))
        .unwrap()
        .unwrap_err();
    assert_eq!((e.kind, e.at.as_str()), (ErrorKind::MissingField, "/mute"));
}

#[test]
fn state_defaults_come_from_default_or_the_attribute() {
    let ty = SwitcherState::ty();
    ty.validate_state().unwrap();
    assert_eq!(
        ty.vocabulary(Docs::Omit).unwrap(),
        json!({"struct": {
            "program": {"u8": {"range": [0, 15]}, "default": 0},
            "preview": {"u8": {"range": [0, 15]}, "default": 0},
            "transition": {"option": {"struct": {
                "from_q8": {"i32": {}, "default": 0},
                "to_q8": {"i32": {}, "default": 0},
                "start": {"idx": {}, "default": 0},
                "len": {"u32": {}, "default": 0},
            }}, "default": null},
            "lut_cache": {"list": {"u8": {}, "maxLen": 4096}, "default": [], "view": "skip"},
            "wipe": {"enum": {"values": ["cut", "mix", "barn_door"]}, "default": "mix"},
        }})
    );
    assert_eq!(<SwitcherState as State>::VERSION, Some(1));
    assert_eq!(<Ramp as State>::VERSION, None);
}

#[test]
fn decoding_nothing_gives_the_default_state() {
    // The attribute wins over the field type's own default, in both.
    assert_eq!(SwitcherState::default().wipe, Wipe::Mix);
    assert_eq!(Wipe::default(), Wipe::Cut);
    assert_eq!(
        SwitcherState::decode(b"{}").unwrap(),
        SwitcherState::default()
    );
    assert_eq!(SwitcherState::default().encode().unwrap(), b"{}");
    assert_eq!(GainState::decode(b"{}").unwrap(), GainState::default());
    assert_eq!(TcState::decode(b"{}").unwrap(), TcState::default());
}

#[test]
fn state_round_trips_through_the_codec() {
    let state = GainState {
        gain: vec![
            Ramp::default(),
            Ramp {
                to_q8: 5,
                start: Idx(100),
                ..Ramp::default()
            },
        ],
        mute: vec![false, true],
    };
    let bytes = state.encode().unwrap();
    assert_eq!(
        bytes,
        br#"{"gain":[{},{"start":100,"to_q8":5}],"mute":[false,true]}"#
    );
    assert_eq!(GainState::decode(&bytes).unwrap(), state);
    assert_eq!(TcState::default().encode().unwrap(), b"{}");
    let wiped = SwitcherState {
        wipe: Wipe::BarnDoor,
        ..SwitcherState::default()
    };
    assert_eq!(wiped.encode().unwrap(), br#"{"wipe":"barn_door"}"#);
    assert_eq!(Wipe::from_value(&json!("mix")).unwrap(), Wipe::Mix);
}

#[test]
fn state_values_outside_the_declaration_do_not_encode() {
    let too_long = GainState {
        mute: vec![false; 65],
        ..GainState::default()
    };
    assert_eq!(too_long.encode().unwrap_err().kind, ErrorKind::TooLong);
    let out_of_range = SwitcherState {
        program: 16,
        ..SwitcherState::default()
    };
    assert_eq!(
        out_of_range.encode().unwrap_err().kind,
        ErrorKind::OutOfRange
    );
    let beyond = TcState {
        at: Idx(1 << 60),
        ..TcState::default()
    };
    let e = beyond.encode().unwrap_err();
    assert_eq!((e.kind, e.at.as_str()), (ErrorKind::OutOfRange, "/at"));
}
