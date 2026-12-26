//! The derives that declare a function's parameters, commands, state,
//! signal state and telemetry values, and the attribute that names the
//! function and emits its entry points.
//! The `mfdk` crate re-exports them; the code they emit names it, so a
//! function depends on `mfdk` alone.
//!
//! ```
//! use mfdk::{Commands, Idx, Parameters, Rational, State};
//!
//! #[derive(mfdk::Parameters, Clone, PartialEq)]
//! pub struct Config {
//!     /// Frame rate of the timecode grid.
//!     #[mfdk(change = breaking, default = "50/1")]
//!     pub grain_rate: Rational,
//!     #[mfdk(change = key, default = 0, range = -86_400..=86_400)]
//!     pub utc_offset_s: i32,
//! }
//!
//! #[derive(mfdk::Commands, Clone, PartialEq)]
//! pub enum Cmd {
//!     /// Free-run from `tc_frames` at the apply point.
//!     #[mfdk(keys = ["/mode", "/at", "/tc_frames"])]
//!     Jam { tc_frames: u32 },
//!     TimeOfDay {},
//! }
//!
//! #[derive(mfdk::State, Clone, Copy, PartialEq)]
//! #[mfdk(version = 1)]
//! pub struct Tc { pub mode: u32, pub at: Idx, pub tc_frames: u32 }
//!
//! #[mfdk::function(name = "tcgen", compute_version = 1)]
//! pub struct TcGen;
//!
//! impl mfdk::Component for TcGen {
//!     type Config = Config;
//!     type Command = Cmd;
//!     type State = Tc;
//!     type Params = Tc;
//!     fn describe(_: &mut mfdk::Describe) {}
//!     fn reduce(s: &mut Tc, cmd: &Cmd, _: &mfdk::ApplyCtx<'_, Config>) -> Result<(), mfdk::Reject> {
//!         match *cmd {
//!             Cmd::Jam { tc_frames } => (s.mode, s.tc_frames) = (1, tc_frames),
//!             Cmd::TimeOfDay {} => s.mode = 0,
//!         }
//!         Ok(())
//!     }
//!     fn derive(s: &Tc, _: &Config) -> Tc {
//!         *s
//!     }
//!     fn process(&mut self, _: &mut mfdk::Tick<'_>, _: &Tc) -> mfdk::Outcome {
//!         mfdk::Outcome::Write
//!     }
//! }
//!
//! assert_eq!(Config::GRAIN_RATE.name(), "grain_rate");
//! assert_eq!(Cmd::commands()[1].name, "time_of_day");
//! assert_eq!(<Tc as State>::VERSION, Some(1));
//! assert_eq!(<TcGen as mfdk::Function>::NAME, "tcgen");
//! ```
//!
//! A field type outside the vocabulary does not compile. The derive names
//! floats, `HashMap`, `HashSet` and an unbounded `String` or `Vec` itself;
//! the compiler names the rest, such as a list of strings, whose items have
//! no bound:
//!
//! ```compile_fail,E0277
//! #[derive(mfdk::State)]
//! pub struct Names { #[mfdk(max_len = 8)] pub names: Vec<String> }
//! ```
//!
//! or a state field with no default, neither from `#[mfdk(default = ..)]`
//! nor from its type's `Default`:
//!
//! ```compile_fail,E0277
//! #[derive(mfdk::State, Clone, Copy)]
//! pub enum Mode { Free, Locked }
//!
//! #[derive(mfdk::State)]
//! pub struct Clock { pub mode: Mode }
//! ```
//!
//! The derive implements `Default` for a state struct from those defaults,
//! so decoding `{}` gives `Default::default()`. Literal defaults are
//! checked against the declaration when compiled, for a field type written
//! by its name rather than through an alias. A second `Default` for the
//! struct conflicts:
//!
//! ```compile_fail,E0119
//! #[derive(mfdk::State, Default)]
//! pub struct Counter { pub count: u32 }
//! ```
//!
//! or a set of values without one order:
//!
//! ```compile_fail,E0277
//! #[derive(mfdk::State)]
//! pub struct Flags { pub flags: std::collections::BTreeSet<bool> }
//! ```
//!
//! or a map keyed by integers, whose keys are strings on the wire:
//!
//! ```compile_fail,E0277
//! #[derive(mfdk::State)]
//! pub struct Levels { pub levels: std::collections::BTreeMap<u8, bool> }
//! ```
//!
//! or an integer whose width depends on the platform:
//!
//! ```compile_fail,E0277
//! #[derive(mfdk::State)]
//! pub struct Count { pub count: usize }
//! ```
//!
//! or a tuple:
//!
//! ```compile_fail,E0277
//! #[derive(mfdk::State)]
//! pub struct Pair { pub pair: (u8, u8) }
//! ```

mod attrs;
mod expand;
mod ui;

use proc_macro::TokenStream;
use syn::{DeriveInput, parse_macro_input};

/// Declares a function's parameter set on a struct. Each field carries
/// `default` and `change = roll | key | breaking`, and may carry `range`
/// (an integer's) or `max_len` (a string's or list's); its doc comment is
/// its description. Each field gets a const, `CHANNELS` for `channels`,
/// that names the parameter.
#[proc_macro_derive(Parameters, attributes(mfdk))]
pub fn derive_parameters(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    into(expand::parameters(&input))
}

/// Declares a component's commands on an enum, one variant per command,
/// its named fields the arguments. A variant carries `name`, `keys`,
/// `affects`, `effect`, `timing(modes, max_ahead_ms, late)`, `lock`, `role` and
/// `ui(label, unit, group, order, continuous, max_rate_hz)`; an argument
/// `default`, `range` and `max_len`.
#[proc_macro_derive(Commands, attributes(mfdk))]
pub fn derive_commands(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    into(expand::commands(&input))
}

/// Declares a state type on a struct, or a type within one on a struct or
/// a fieldless enum. The type carries `version`; a field `default`,
/// `range`, `max_len` and `view = skip`. A field without `default` takes
/// its type's `Default`. A state struct gets `Default` from these
/// defaults.
#[proc_macro_derive(State, attributes(mfdk))]
pub fn derive_state(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    into(expand::state(&input))
}

/// Declares a signal state, the `self` of `process`, on a struct that
/// implements `Default`, which a joiner builds the state with and a list of
/// the struct grows by. `Snapshot` copies the raw bytes of every field in
/// declaration order, leaving out a field marked `#[mfdk(skip)]`, which a
/// joiner takes from `Default`. A field copied is an integer, a float, a
/// `bool`, an array, a `Vec` or a `Box<[T]>` of one, or a type deriving
/// `Snapshot`.
///
/// The core carries each list's capacity and each boxed slice's length, so
/// a joiner holds the donor's even where the tick thread moved an
/// allocation between fields, with `mem::swap` for one. The lists and
/// boxed slices of one state hold at most 256 MiB of items in all.
///
/// A run of integers, floats or `bool`s copies in one `memcpy`, at the
/// 2 GB/s admission takes for the copy. A list of a type deriving
/// `Snapshot` copies field by field for each item, slower than that, and
/// admission does not see it.
///
/// ```
/// #[derive(mfdk::Snapshot, Default)]
/// pub struct Delay {
///     pub gain: f32,
///     pub line: Vec<f32>,
///     #[mfdk(skip)]
///     pub scratch: String,
/// }
/// ```
///
/// Any other field type does not compile:
///
/// ```compile_fail,E0277
/// #[derive(mfdk::Snapshot, Default)]
/// pub struct Named { pub name: String }
/// ```
#[proc_macro_derive(Snapshot, attributes(mfdk))]
pub fn derive_snapshot(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    into(expand::snapshot(&input))
}

/// Declares the value of a telemetry topic on a `Copy` struct with named
/// fields, each a `bool`, an integer of 8 to 64 bits, `f32`, `f64`, a
/// fixed array of one, or a type deriving `Telemetry`.
///
/// ```
/// #[derive(Clone, Copy, mfdk::Telemetry)]
/// pub struct Meters {
///     pub peak: [f32; 2],
///     pub rms: [f32; 2],
/// }
/// const METERS: mfdk::Topic<Meters> = mfdk::Topic::new("meters");
/// ```
///
/// Any other field type does not compile:
///
/// ```compile_fail,E0277
/// #[derive(Clone, Copy, mfdk::Telemetry)]
/// pub struct Named { pub name: &'static str }
/// ```
#[proc_macro_derive(Telemetry)]
pub fn derive_telemetry(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    into(expand::telemetry(&input))
}

/// Names the function, `#[mfdk::function(name = "..", compute_version =
/// N)]`, on its component type, which implements `Component`. Emits the
/// entry points `mfdk_reduce`, `mfdk_derive` and `mfdk_process`, which
/// every binary that runs the function calls, and the test
/// `mfdk_descriptor_is_current`, which checks the descriptor and
/// lock committed in the crate's directory.
#[proc_macro_attribute]
pub fn function(args: TokenStream, item: TokenStream) -> TokenStream {
    into(expand::function(args.into(), item.into()))
}

/// The files of a directory, relative to the crate's own, as the table
/// `Ui::embedded` takes: `include_ui!("web/dist")`. It fails the build
/// without the directory or an `index.html` in it, and for a symlink that
/// leaves it. A changed file rebuilds the crate; an added one alone does
/// not, so a build script that prints
/// `cargo::rerun-if-changed=web/dist` covers a file no other file names.
///
/// ```compile_fail
/// let files = mfdk::include_ui!("web/none");
/// ```
#[proc_macro]
pub fn include_ui(input: TokenStream) -> TokenStream {
    into(ui::include(&parse_macro_input!(input as syn::LitStr)))
}

fn into(result: syn::Result<proc_macro2::TokenStream>) -> TokenStream {
    result.unwrap_or_else(syn::Error::into_compile_error).into()
}
