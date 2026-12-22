//! The `describe` builder: what a function declares beyond its parameter,
//! command and state types. [`Component::describe`] fills a [`Describe`],
//! which [`crate::descriptor`] renders into the descriptor.
//!
//! ```
//! use mfdk_describe::describe::*;
//!
//! const TC: Out<Data> = Out::new("timecode");
//! const TICK: Domain = Domain::new("tc");
//!
//! let mut d = Describe::default();
//! d.profile(Profile::per_booking(Mode::Lockstep).witness()).replicas(3, 3..=7);
//! d.nmos(Nmos::on());
//! d.domain(TICK).rate(Rate::lit(50, 1)).compute_us(1_000);
//! d.output(TC).domain(TICK).format("video/smpte291").identity(Identity::L3).nmos_sender();
//! assert_eq!(d.profile_decl().default_mode(), Mode::Singleton);
//! ```

use crate::codec::escape_pointer;
use crate::declare::{Commands, Function, OutputName, Param, Parameters, Rational, Role, State};
use crate::ext::Hooks;
use crate::family::Families;
use crate::vocab::{Change, Field, RESERVED_PARAMETER, Type};
use serde_json::{Map, Value, json};
use std::fmt;
use std::marker::PhantomData;
use std::ops::RangeInclusive;

/// A function's one component: its types and its declaration.
pub trait Component: Function {
    type Config: Parameters;
    type Command: Commands;
    type State: State + Default;

    /// What each tick reads, derived from the state.
    type Params;

    /// Declares the profile, the domain, the ports and the function-level
    /// keys. It reads no booking value and no environment, so two calls
    /// declare the same.
    fn describe(d: &mut Describe);

    /// The capabilities a booking gives each input declared
    /// `caps_from_plan`, or the refusal of a booking whose parameter
    /// values and family members, each within its declared bounds, cannot
    /// run together. A pure function of `config` and `flows`: the build
    /// calls it twice per sampled booking and refuses two different
    /// answers.
    fn plan(config: &Self::Config, flows: &InputFlows) -> Result<Plan, Refuse> {
        let _ = (config, flows);
        Ok(Plan::default())
    }

    /// Whether the input named `input`, a literal input or a family
    /// member, takes the committed flow `flow`, of which it gets the
    /// media fields alone: format, media type, rate, geometry and a data
    /// flow's `DID_SDID`, which every copy of the flow shares. A refusal leaves the input `Absent`
    /// with the reason, on every replica alike, so it reads nothing but
    /// its arguments.
    fn accept(input: &str, flow: &FlowDef, config: &Self::Config) -> Result<(), Refuse> {
        let _ = (input, flow, config);
        Ok(())
    }

    /// The content of `port`'s constant fill, an input or an output
    /// declared with [`Fill::Constant`]: one grain of the port's flow.
    /// The lane checks an output's against its flow's grain when it is
    /// built, and an input's only for being there, not against the
    /// input's flow. Called off RT for each such port before the first
    /// tick, and for an output again each time the lane is built again.
    /// Every replica must give the same bytes. The MFDK chooses no media
    /// content.
    fn constant(port: Port<'_>, config: &Self::Config) -> Vec<u8> {
        let _ = (port, config);
        Vec::new()
    }

    /// Applies one committed command to the state at its apply point. It
    /// reads nothing but its arguments: no clock, environment or
    /// randomness, and no I/O. `ctx` is its only source of time.
    fn reduce(
        s: &mut Self::State,
        cmd: &Self::Command,
        ctx: &crate::reduce::ApplyCtx<'_, Self::Config>,
    ) -> Result<(), crate::reduce::Reject>;

    /// The parameters each tick reads, from the state and the
    /// configuration alone.
    fn derive(s: &Self::State, cfg: &Self::Config) -> Self::Params;

    /// Computes one tick of the component's domain from the inputs and
    /// the params derived for it. `self` is the signal state: values the
    /// step carries from tick to tick, alike on every replica that
    /// computed the same ticks. A host calls it through the entry point
    /// `#[mfdk::function]` emits, never directly.
    fn process(&mut self, t: &mut crate::tick::Tick<'_>, p: &Self::Params) -> crate::tick::Outcome;
}

/// A port by name, a literal port or a family member, and its direction:
/// an input and an output may share a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Port<'a> {
    Input(&'a str),
    Output(&'a str),
}

/// A booking [`Component::plan`] refuses, or a flow [`Component::accept`]
/// refuses, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refuse {
    pub reason: String,
}

impl Refuse {
    /// A refusal for `reason`, which status and the log report.
    ///
    /// ```
    /// use mfdk_describe::describe::Refuse;
    ///
    /// assert_eq!(Refuse::new("odd_frame_width").reason, "odd_frame_width");
    /// ```
    pub fn new(reason: impl Into<String>) -> Self {
        Refuse {
            reason: reason.into(),
        }
    }
}

/// What [`Component::plan`] reads of a booking's claim: the member names
/// of each family, both directions. The build's sweep has no claim, so it
/// plans with none.
///
/// ```
/// use mfdk_describe::describe::{Audio, InFamily, InputFlows, OutFamily};
/// use mfdk_describe::family::Families;
///
/// const MICS: InFamily<Audio> = InFamily::new("mics", "^mic-[0-9]{2}$");
/// const OUTS: OutFamily<Audio> = OutFamily::new("mics", "^mic-[0-9]{2}$");
/// let mut families = Families::default();
/// families.inputs.insert("mics".into(), vec!["mic-00".into(), "mic-01".into()]);
/// let flows = InputFlows::new(families);
/// assert_eq!(flows.members(MICS), ["mic-00", "mic-01"]);
/// // A family of the other direction, though of the same name.
/// assert!(flows.members(OUTS).is_empty());
/// assert!(InputFlows::default().members(MICS).is_empty());
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InputFlows {
    families: Families,
}

impl InputFlows {
    /// The flows of a claim whose ports resolve into `families`.
    pub fn new(families: Families) -> Self {
        InputFlows { families }
    }

    /// The members of `family`, ordered byte-wise; none where the claim
    /// has no port of it.
    pub fn members(&self, family: impl FamilyRef) -> &[String] {
        family.members(&self.families).map_or(&[], Vec::as_slice)
    }
}

/// A committed input flow's media: the members of the JSON object libmxl
/// holds for the flow that every copy of it shares, such as `media_type`,
/// `grain_rate`, `frame_width` and a data flow's `DID_SDID`. Members such
/// as the label and the tags are left out.
#[derive(Debug, Clone, PartialEq)]
pub struct FlowDef(pub Value);

/// What [`Component::plan`] computes from a booking: the capabilities of
/// each input declared `caps_from_plan`, by input name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    caps: std::collections::BTreeMap<&'static str, Caps>,
}

impl Plan {
    /// Gives `input` the capabilities `caps`, in place of any given it
    /// before.
    ///
    /// ```
    /// use mfdk_describe::describe::{Audio, Caps, In, Plan};
    ///
    /// const MICS: In<Audio> = In::new("mics");
    /// let caps = |channels| Caps::audio(["audio/float32"]).channels(channels);
    /// let stereo = Plan::default().caps(MICS, caps(2));
    /// assert_ne!(stereo, Plan::default());
    /// assert_eq!(stereo.caps(MICS, caps(1)), Plan::default().caps(MICS, caps(1)));
    /// ```
    pub fn caps(mut self, input: impl InputPort, caps: Caps) -> Self {
        self.caps.insert(input.port().0, caps);
        self
    }

    /// The caps given the input or input family named `input`, as the
    /// descriptor writes static caps.
    ///
    /// ```
    /// use mfdk_describe::describe::{Audio, Caps, In, Plan};
    /// use serde_json::json;
    ///
    /// const MICS: In<Audio> = In::new("mics");
    /// let plan = Plan::default().caps(MICS, Caps::audio(["audio/float32"]).channels(2));
    /// assert_eq!(plan.entry("mics"), Some(json!({"formats": ["audio/float32"], "channels": 2})));
    /// assert_eq!(plan.entry("other"), None);
    /// ```
    pub fn entry(&self, input: &str) -> Option<Value> {
        let caps = self.caps.get(input)?;
        caps.render(caps.kind, "").ok()
    }
}

/// The values the sweep gives a parameter besides its default: both ends
/// of an integer range or kind, both booleans, every enum value and every allowed
/// rate. A string or an id keeps its default.
fn samples(field: &Field) -> Vec<Value> {
    match &field.ty {
        Type::Bool => vec![true.into(), false.into()],
        Type::Int { kind, range } => {
            let range = range.clone().unwrap_or_else(|| kind.bounds());
            vec![(*range.start()).into(), (*range.end()).into()]
        }
        Type::Enum { values } => values.iter().map(|v| v.as_str().into()).collect(),
        Type::Rational => field.rates.clone().unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// The change-class sweep: plans the default booking and, for each
/// parameter, the bookings that differ from it in that parameter alone.
/// A booking `plan` refuses is passed over. `plan` must answer the same
/// twice and give every booking the capabilities of exactly the inputs
/// declared `caps_from_plan`; a `roll` parameter must leave the plan
/// unchanged, since a roll reaches running replicas without a new
/// negotiation. The sweep has no claim, so a family has no members in it.
pub(crate) fn sweep<F: Component>(d: &Describe, params: &Type) -> Result<(), DescribeError> {
    use crate::declare::AsValue;
    let Type::Struct { fields } = params else {
        unreachable!("validated parameters are a struct")
    };
    let defaults: Map<String, Value> = fields
        .iter()
        .map(|f| {
            (
                f.name.clone(),
                f.default.clone().expect("a validated parameter"),
            )
        })
        .collect();
    let plan = |values: &Map<String, Value>, at: &str| -> Result<Option<Plan>, DescribeError> {
        let config = F::Config::from_value(&Value::Object(values.clone())).map_err(|e| {
            DescribeError::new(at, format!("a sampled booking does not decode: {e}"))
        })?;
        let flows = InputFlows::default();
        let planned = F::plan(&config, &flows);
        if F::plan(&config, &flows) != planned {
            return Err(DescribeError::new(
                at,
                "plan answered one booking twice differently; it reads nothing but the booking",
            ));
        }
        let Ok(planned) = planned else {
            return Ok(None);
        };
        planned_caps(d, &planned)?;
        Ok(Some(planned))
    };
    let base = plan(&defaults, "/parameters")?.ok_or_else(|| {
        DescribeError::new("/parameters", "plan refuses the booking of every default")
    })?;
    for field in fields {
        let at = format!("/parameters/{}", escape_pointer(&field.name));
        for value in samples(field) {
            let mut values = defaults.clone();
            values.insert(field.name.clone(), value.clone());
            let planned = plan(&values, &at).map_err(|e| {
                DescribeError::new(e.at, format!("{}, at {} = {value}", e.reason, field.name))
            })?;
            if planned.is_some_and(|p| p != base) && field.change == Some(Change::Roll) {
                return Err(DescribeError::new(
                    format!("{at}/change"),
                    "a roll parameter changes the planned caps; the caps need class key",
                ));
            }
        }
    }
    Ok(())
}

/// Refuses the plan of a booking of `F` unless it gives valid
/// capabilities, of each input's kind, to exactly the inputs declared
/// `caps_from_plan`: the check the sweep runs on the plans of its sampled
/// bookings, which have no family members.
pub fn check_plan<F: Component>(plan: &Plan) -> Result<(), DescribeError> {
    let mut d = Describe::default();
    F::describe(&mut d);
    planned_caps(&d, plan)
}

/// Refuses a plan unless it gives valid capabilities to exactly the inputs
/// of `d` declared `caps_from_plan`.
fn planned_caps(d: &Describe, plan: &Plan) -> Result<(), DescribeError> {
    for (i, input) in d.inputs.iter().enumerate() {
        let at = format!("/components/0/inputs/{i}/caps");
        match (&input.caps, plan.caps.get(input.name)) {
            (Some(None), Some(caps)) => {
                caps.check_formats(&input.formats, &at)?;
                caps.render(input.kind, &at)?;
            }
            (Some(None), None) => {
                return Err(DescribeError::new(at, "plan gives this input no caps"));
            }
            (_, Some(_)) => {
                return Err(DescribeError::new(
                    at,
                    "plan gives caps an input takes statically",
                ));
            }
            _ => {}
        }
    }
    if let Some(name) = plan
        .caps
        .keys()
        .find(|n| !d.inputs.iter().any(|i| i.name == **n))
    {
        return Err(DescribeError::new(
            "/components/0/inputs",
            format!("plan gives caps to {name:?}, which is no input"),
        ));
    }
    Ok(())
}

/// Refuses a parameter that sizes a rate, a block, a geometry or a
/// cardinality unless it is `breaking`: every replica allocates by it,
/// so no running set can move it. `component` is the rendered entry.
pub(crate) fn sizes_are_breaking(component: &Value, params: &Type) -> Result<(), DescribeError> {
    fn names(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(map) if map.len() == 1 && map.contains_key("param") => {
                out.extend(map["param"].as_str().map(str::to_owned));
            }
            Value::Object(map) => map.values().for_each(|v| names(v, out)),
            Value::Array(items) => items.iter().for_each(|v| names(v, out)),
            _ => {}
        }
    }
    let mut sized = Vec::new();
    for domain in component["domains"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.values())
    {
        names(&domain["rate"], &mut sized);
        names(&domain["block"], &mut sized);
    }
    for output in component["outputs"].as_array().into_iter().flatten() {
        names(&output["geometry"], &mut sized);
    }
    for input in component["inputs"].as_array().into_iter().flatten() {
        names(&input["cardinality"], &mut sized);
    }
    let Type::Struct { fields } = params else {
        unreachable!("validated parameters are a struct")
    };
    for name in sized {
        if let Some(f) = fields.iter().find(|f| f.name == name)
            && f.change != Some(Change::Breaking)
        {
            return Err(DescribeError::new(
                format!("/parameters/{}/change", escape_pointer(&name)),
                "a parameter that sizes a rate, block, geometry or cardinality is breaking",
            ));
        }
    }
    Ok(())
}

/// A declaration the descriptor refuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescribeError {
    /// Where in the descriptor, as a JSON Pointer.
    pub at: String,
    pub reason: String,
}

impl DescribeError {
    pub(crate) fn new(at: impl Into<String>, reason: impl Into<String>) -> Self {
        DescribeError {
            at: at.into(),
            reason: reason.into(),
        }
    }
}

impl fmt::Display for DescribeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at `{}`", self.reason, self.at)
    }
}

impl std::error::Error for DescribeError {}

/// Refuses an empty string where the descriptor writes a name.
pub(crate) fn name(at: &str, name: &str) -> Result<(), DescribeError> {
    if name.is_empty() {
        return Err(DescribeError::new(at, "an empty name"));
    }
    Ok(())
}

/// Refuses a family's name pattern at `at` unless it compiles, with
/// Unicode classes off, every match of it starts at `^` and ends at `$`,
/// and it holds no nested class and no class set operation (`&&`, `--`,
/// `~~`). RE2 has neither and reads their characters as members of the
/// class, so such a pattern would name other members in RE2.
fn pattern(at: &str, pattern: &str) -> Result<(), DescribeError> {
    use regex_syntax::ast::{self, Visitor};
    use regex_syntax::hir::Look;
    struct Re2Classes;
    impl Visitor for Re2Classes {
        type Output = ();
        type Err = &'static str;
        fn finish(self) -> Result<(), Self::Err> {
            Ok(())
        }
        fn visit_class_set_item_pre(&mut self, item: &ast::ClassSetItem) -> Result<(), Self::Err> {
            match item {
                ast::ClassSetItem::Bracketed(_) => Err("a nested class"),
                _ => Ok(()),
            }
        }
        fn visit_class_set_binary_op_pre(
            &mut self,
            _: &ast::ClassSetBinaryOp,
        ) -> Result<(), Self::Err> {
            Err("a class set operation")
        }
    }
    let compile = |e: &dyn fmt::Display| {
        DescribeError::new(at, format!("a name pattern that does not compile: {e}"))
    };
    let tree = ast::parse::Parser::new()
        .parse(pattern)
        .map_err(|e| compile(&e))?;
    ast::visit(&tree, Re2Classes).map_err(|what| {
        DescribeError::new(
            at,
            format!("a name pattern holds {what}, which RE2 reads as literal characters"),
        )
    })?;
    let hir = regex_syntax::ParserBuilder::new()
        .unicode(false)
        .utf8(false)
        .build()
        .parse(pattern)
        .map_err(|e| compile(&e))?;
    let props = hir.properties();
    if !props.look_set_prefix().contains(Look::Start)
        || !props.look_set_suffix().contains(Look::End)
    {
        return Err(DescribeError::new(
            at,
            "a name pattern is anchored at both ends, ^ to $, on every branch",
        ));
    }
    Ok(())
}

/// The index and the name of the first name that repeats an earlier one.
fn repeated<'a>(names: impl IntoIterator<Item = &'a str>) -> Option<(usize, &'a str)> {
    let mut seen = std::collections::BTreeSet::new();
    names
        .into_iter()
        .enumerate()
        .find(|(_, n)| !seen.insert(*n))
}

/// Refuses a name of `names`, the entries of the list at `at`, that
/// repeats an earlier one.
fn once<'a>(at: &str, names: impl IntoIterator<Item = &'a str>) -> Result<(), DescribeError> {
    match repeated(names) {
        Some((i, n)) => Err(DescribeError::new(
            format!("{at}/{i}"),
            format!("`{n}` is declared twice"),
        )),
        None => Ok(()),
    }
}

/// A redundancy mode a booking runs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// One pod.
    Singleton,
    /// N engines, N the class's value.
    Lockstep,
    /// Two engines and a witness.
    TwoPlusWitness,
}

impl Mode {
    /// The name the descriptor writes.
    pub fn name(self) -> &'static str {
        match self {
            Mode::Singleton => "singleton",
            Mode::Lockstep => "lockstep",
            Mode::TwoPlusWitness => "2w",
        }
    }
}

/// The modes a function offers, the default among them, and whether a
/// singleton keeps its state across restarts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    singleton: bool,
    lockstep: bool,
    /// [`Profile::witness`] was called.
    witness: bool,
    per_booking: Option<Mode>,
    default: Option<Mode>,
    persistent: bool,
    provisional: bool,
}

impl Profile {
    const fn of(singleton: bool, lockstep: bool) -> Self {
        Profile {
            singleton,
            lockstep,
            witness: false,
            per_booking: None,
            default: None,
            persistent: false,
            provisional: false,
        }
    }

    /// One pod.
    pub const fn singleton() -> Self {
        Profile::of(true, false)
    }

    /// N engines.
    pub const fn lockstep() -> Self {
        Profile::of(false, true)
    }

    /// The singleton and the redundant mode `mode`, chosen per booking:
    /// [`Mode::Lockstep`] or [`Mode::TwoPlusWitness`].
    /// [`Profile::witness`] adds 2 + W to the first.
    pub const fn per_booking(mode: Mode) -> Self {
        let mut p = Profile::of(true, matches!(mode, Mode::Lockstep));
        p.per_booking = Some(mode);
        p
    }

    /// Adds two engines and a witness to a profile offering lockstep.
    pub const fn witness(mut self) -> Self {
        self.witness = true;
        self
    }

    /// The singleton keeps its state across restarts on a volume.
    pub const fn persistent(mut self) -> Self {
        self.persistent = true;
        self
    }

    /// The mode a booking that sets no mode key runs in.
    pub const fn default(mut self, mode: Mode) -> Self {
        self.default = Some(mode);
        self
    }

    /// The profile is a default a template or a tool chose, not yet decided.
    pub const fn provisional(mut self) -> Self {
        self.provisional = true;
        self
    }

    fn offers_witness(&self) -> bool {
        self.witness || self.per_booking == Some(Mode::TwoPlusWitness)
    }

    /// The modes offered, in the order singleton, lockstep, 2 + W.
    pub fn modes(&self) -> Vec<Mode> {
        [
            (self.singleton, Mode::Singleton),
            (self.lockstep, Mode::Lockstep),
            (self.offers_witness(), Mode::TwoPlusWitness),
        ]
        .into_iter()
        .filter_map(|(offered, mode)| offered.then_some(mode))
        .collect()
    }

    /// The declared default, else the singleton where offered, else the
    /// first mode named.
    pub fn default_mode(&self) -> Mode {
        self.default.unwrap_or(if self.singleton {
            Mode::Singleton
        } else {
            Mode::Lockstep
        })
    }

    /// Whether a booking can run replicated: lockstep or 2 + W offered.
    pub fn redundant(&self) -> bool {
        self.lockstep || self.offers_witness()
    }

    /// The MFDK's parameter group `redundancy` that selects the mode of a
    /// booking, with a key only for the modes offered: none for one mode,
    /// `enabled` for the singleton and one redundant mode, `witness` for
    /// lockstep and 2 + W, both for all three. Each key defaults from the
    /// default mode, and `enabled: false` runs a singleton whatever
    /// `witness` says.
    pub fn redundancy(&self) -> Option<Field> {
        if self.modes().len() < 2 {
            return None;
        }
        let default = self.default_mode();
        let key = |name: &str, value: bool, doc: &str| {
            Field::new(name, Type::Bool)
                .with_default(value.into())
                .with_change(Change::Breaking)
                .with_doc(doc)
        };
        let mut fields = Vec::new();
        if self.singleton {
            let doc = if self.lockstep {
                "Run replicated; false runs a singleton."
            } else {
                "Run two engines and a witness; false runs a singleton."
            };
            fields.push(key("enabled", default != Mode::Singleton, doc));
        }
        if self.lockstep && self.offers_witness() {
            let doc = if self.singleton {
                "Two engines and a witness instead of lockstep N; ignored when enabled is false."
            } else {
                "Two engines and a witness instead of lockstep N."
            };
            fields.push(key("witness", default == Mode::TwoPlusWitness, doc));
        }
        let defaults: Map<String, Value> = fields
            .iter()
            .map(|f| (f.name.clone(), f.default.clone().expect("a default")))
            .collect();
        Some(
            Field::new(RESERVED_PARAMETER, Type::Struct { fields })
                .with_default(Value::Object(defaults))
                .with_change(Change::Breaking)
                .with_doc("The redundancy mode of the booking."),
        )
    }

    fn check(&self) -> Result<(), &'static str> {
        match self.per_booking {
            Some(Mode::Singleton) => {
                return Err("per_booking takes Mode::Lockstep or Mode::TwoPlusWitness");
            }
            Some(Mode::TwoPlusWitness) if self.witness => {
                return Err("per_booking(Mode::TwoPlusWitness) offers 2 + W; witness() repeats it");
            }
            _ => {}
        }
        if self.witness && !self.lockstep {
            return Err("witness() adds 2 + W to a profile offering lockstep");
        }
        if !self.modes().contains(&self.default_mode()) {
            return Err("the default mode is not one the profile offers");
        }
        if self.persistent && !self.singleton {
            return Err("persistent needs a profile offering the singleton");
        }
        Ok(())
    }

    fn render(&self) -> Value {
        let values: Vec<&str> = self
            .modes()
            .into_iter()
            .filter(|m| *m != Mode::TwoPlusWitness)
            .map(Mode::name)
            .collect();
        let mut profile = json!({
            "values": values,
            "witness": self.offers_witness(),
            "default": self.default_mode().name(),
            "persistent": self.persistent,
        });
        if self.provisional {
            profile["provisional"] = true.into();
        }
        profile
    }
}

/// The class a component's state belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StateClass {
    /// A joiner takes a snapshot and resumes at the next tick.
    #[default]
    Stateless,
    /// A joiner replays the log from its snapshot to catch up.
    Unbounded,
}

/// A clock domain's handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Domain(&'static str);

impl Domain {
    pub const fn new(name: &'static str) -> Self {
        Domain(name)
    }
}

/// A domain's grain rate: a literal, or a top-level `Rational` parameter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rate {
    Lit(Rational),
    Param(&'static str),
}

impl Rate {
    pub const fn lit(numerator: i64, denominator: i64) -> Self {
        Rate::Lit(Rational::new(numerator, denominator))
    }

    pub const fn param(p: Param<Rational>) -> Self {
        Rate::Param(p.name())
    }
}

/// The execution class of a domain's step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exec {
    HardRt,
    SoftRtPull,
    Control,
}

impl Exec {
    fn name(self) -> &'static str {
        match self {
            Exec::HardRt => "hard-rt",
            Exec::SoftRtPull => "soft-rt-pull",
            Exec::Control => "control",
        }
    }
}

/// The default bound on a domain's params pool: 16 MiB.
pub const DEFAULT_PARAMS_POOL_BYTES: u64 = 16 << 20;

/// A clock domain as declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainDecl {
    name: &'static str,
    pub(crate) rate: Option<Rate>,
    pub(crate) block: Expr,
    execution: Option<Exec>,
    pub(crate) depth: u8,
    pub(crate) compute_us: Option<u32>,
    params_pool_bytes: u64,
    ahead_ms: Option<u32>,
}

impl DomainDecl {
    pub fn rate(&mut self, rate: Rate) -> &mut Self {
        self.rate = Some(rate);
        self
    }

    /// Grains or samples per tick; 1 unless given. A parameter's range
    /// gives the block sizes the function accepts.
    pub fn block(&mut self, block: impl Into<Expr>) -> &mut Self {
        self.block = block.into();
        self
    }

    /// Soft-rt pull for a tick of 10 ms or more, else hard-rt, unless given.
    pub fn execution(&mut self, exec: Exec) -> &mut Self {
        self.execution = Some(exec);
        self
    }

    /// Ticks in flight, 1 or 2; 1 unless given.
    pub fn depth(&mut self, depth: u8) -> &mut Self {
        self.depth = depth;
        self
    }

    /// The p99.99 compute per tick at the largest accepted block, in
    /// microseconds; a smaller block takes it scaled linearly.
    pub fn compute_us(&mut self, us: u32) -> &mut Self {
        self.compute_us = Some(us);
        self
    }

    /// The bound on the params pool; [`DEFAULT_PARAMS_POOL_BYTES`] unless
    /// given.
    pub fn params_pool_max_bytes(&mut self, bytes: u64) -> &mut Self {
        self.params_pool_bytes = bytes;
        self
    }

    /// The domain may write ahead of the clock by up to `max_ms`; a booking
    /// sets how far with `timing.aheadMs` ([`crate::timing`]). None of its
    /// inputs may read in Follow mode, which this version has none of.
    pub fn ahead_ms(&mut self, max_ms: u32) -> &mut Self {
        self.ahead_ms = Some(max_ms);
        self
    }

    /// The domain's entry; `rate` and `block` are what the default
    /// execution class is taken at.
    pub(crate) fn render(&self, rate: Rational, block: u64) -> Result<Value, DescribeError> {
        let at = self.at();
        name(&at, self.name)?;
        let declared = self
            .rate
            .as_ref()
            .ok_or_else(|| DescribeError::new(&at, "a domain needs a rate"))?;
        let compute = self
            .compute_us
            .ok_or_else(|| DescribeError::new(&at, "a domain needs compute_us"))?;
        if !(1..=2).contains(&self.depth) {
            return Err(DescribeError::new(&at, "depth is 1 or 2"));
        }
        if self.params_pool_bytes == 0 {
            return Err(DescribeError::new(
                format!("{at}/paramsPool/maxBytes"),
                "a params pool of zero bytes",
            ));
        }
        // A tick of block / rate seconds is 10 ms or more.
        let long_tick =
            100 * i128::from(block) * i128::from(rate.denominator) >= i128::from(rate.numerator);
        let exec = self.execution.unwrap_or(if long_tick {
            Exec::SoftRtPull
        } else {
            Exec::HardRt
        });
        let rate = match declared {
            Rate::Lit(r) => json!({"lit": [r.numerator, r.denominator]}),
            Rate::Param(p) => json!({"param": p}),
        };
        let mut domain = json!({
            "rate": rate,
            "block": self.block.render(),
            "execution": exec.name(),
            "depth": self.depth,
            "computeUs": compute,
            "paramsPool": {"maxBytes": self.params_pool_bytes},
        });
        match self.ahead_ms {
            Some(0) => {
                return Err(DescribeError::new(
                    format!("{at}/ahead/maxMs"),
                    "a domain written ahead by at most 0 ms declares no ahead",
                ));
            }
            Some(ms) => domain["ahead"] = json!({"maxMs": ms}),
            None => {}
        }
        Ok(domain)
    }

    pub(crate) fn name(&self) -> &'static str {
        self.name
    }

    /// The domain's entry as a JSON Pointer.
    pub(crate) fn at(&self) -> String {
        format!("/components/0/domains/{}", escape_pointer(self.name))
    }
}

/// The essence kinds a port carries.
pub trait Kind {
    const NAME: &'static str;
}

macro_rules! kinds {
    ($($(#[$doc:meta])* $kind:ident = $name:literal),*) => {$(
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum $kind {}

        impl Kind for $kind {
            const NAME: &'static str = $name;
        }
    )*};
}

kinds!(
    /// Audio samples.
    Audio = "audio",
    /// Video grains.
    Video = "video",
    /// Data grains of SMPTE 291 ancillary data.
    Data = "data",
    /// Event envelopes in data grains.
    Event = "event"
);

macro_rules! ports {
    ($($(#[$doc:meta])* $port:ident),*) => {$(
        $(#[$doc])*
        pub struct $port<K> {
            name: &'static str,
            pattern: Option<&'static str>,
            kind: PhantomData<fn() -> K>,
        }

        impl<K> Clone for $port<K> {
            fn clone(&self) -> Self {
                *self
            }
        }

        impl<K> Copy for $port<K> {}

        impl<K> fmt::Debug for $port<K> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({})", stringify!($port), self.name)
            }
        }

        impl<K: Kind> PortRef for $port<K> {
            fn port(&self) -> (&'static str, &'static str, Option<&'static str>) {
                (self.name, K::NAME, self.pattern)
            }
        }
    )*};
}

ports!(
    /// An input port, by the name a claim's port carries.
    In,
    /// An output port, by the name a claim's port carries.
    Out,
    /// The claim's input ports whose names match a pattern.
    InFamily,
    /// The claim's output ports whose names match a pattern.
    OutFamily
);

/// A port handle: its name, kind and, for a family, its name pattern.
pub trait PortRef {
    fn port(&self) -> (&'static str, &'static str, Option<&'static str>);
}

/// An input handle: a port or a family.
pub trait InputPort: PortRef {}
/// An output handle: a port or a family.
pub trait OutputPort: PortRef {}
impl<K: Kind> InputPort for In<K> {}
impl<K: Kind> InputPort for InFamily<K> {}
impl<K: Kind> OutputPort for Out<K> {}
impl<K: Kind> OutputPort for OutFamily<K> {}

/// A family handle, of inputs or of outputs.
pub trait FamilyRef: PortRef {
    /// The family's members among `families`.
    fn members<'a>(&self, families: &'a Families) -> Option<&'a Vec<String>>;
}

impl<K: Kind> FamilyRef for InFamily<K> {
    fn members<'a>(&self, families: &'a Families) -> Option<&'a Vec<String>> {
        families.inputs.get(self.name)
    }
}

impl<K: Kind> FamilyRef for OutFamily<K> {
    fn members<'a>(&self, families: &'a Families) -> Option<&'a Vec<String>> {
        families.outputs.get(self.name)
    }
}

impl<K> In<K> {
    pub const fn new(name: &'static str) -> Self {
        In {
            name,
            pattern: None,
            kind: PhantomData,
        }
    }
}

impl<K> Out<K> {
    pub const fn new(name: &'static str) -> Self {
        Out {
            name,
            pattern: None,
            kind: PhantomData,
        }
    }
}

/// Member `n` of a family, `n` counted in the byte-wise order of its
/// members' names: [`InFamily::at`] and [`OutFamily::at`].
///
/// A member at or past the family's length is one the booking does not
/// have. A tick never asks the host for it and never panics on it:
///
/// | accessor | what the member gives |
/// |---|---|
/// | an input's `get`, `samples` and `events` | `Read::Missing` |
/// | an input's `input_state` | `InputState::Unbooked` |
/// | an input's `source` | `None` |
/// | an output's `get_mut` | an empty grain |
/// | an output's `samples` | a block without channels |
/// | an output's `events` | a writer that refuses every event as full |
pub struct Member<F> {
    family: F,
    n: usize,
}

impl<F: FamilyRef> Member<F> {
    /// The member's port name among `families`; `None` past the family's
    /// last member.
    pub fn name<'a>(&self, families: &'a Families) -> Option<&'a str> {
        self.family
            .members(families)?
            .get(self.n)
            .map(String::as_str)
    }
}

impl<K> InFamily<K> {
    /// A family named `name` whose members are the claim's input ports
    /// matching the anchored RE2 `pattern`.
    pub const fn new(name: &'static str, pattern: &'static str) -> Self {
        InFamily {
            name,
            pattern: Some(pattern),
            kind: PhantomData,
        }
    }

    /// Member `n`, for `n` below [`Ins::len`](crate::tick::Ins::len).
    pub const fn at(self, n: usize) -> Member<Self> {
        Member { family: self, n }
    }
}

impl<K> OutFamily<K> {
    /// A family named `name` whose members are the claim's output ports
    /// matching the anchored RE2 `pattern`.
    pub const fn new(name: &'static str, pattern: &'static str) -> Self {
        OutFamily {
            name,
            pattern: Some(pattern),
            kind: PhantomData,
        }
    }

    /// Member `n`, for `n` below [`Outs::len`](crate::tick::Outs::len).
    pub const fn at(self, n: usize) -> Member<Self> {
        Member { family: self, n }
    }
}

impl<K> OutputName for Out<K> {
    fn output_name(&self) -> &str {
        self.name
    }
}

impl<K> OutputName for OutFamily<K> {
    fn output_name(&self) -> &str {
        self.name
    }
}

/// A count or a dimension: a literal, or a top-level parameter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    Lit(u32),
    Param(&'static str),
}

impl From<u32> for Expr {
    fn from(n: u32) -> Self {
        Expr::Lit(n)
    }
}

impl Expr {
    pub const fn lit(n: u32) -> Self {
        Expr::Lit(n)
    }

    pub const fn param<T>(p: Param<T>) -> Self {
        Expr::Param(p.name())
    }

    pub(crate) fn render(&self) -> Value {
        match self {
            Expr::Lit(n) => (*n).into(),
            Expr::Param(p) => json!({"param": p}),
        }
    }

    /// The default and the values of a count at `at`: the literal, or
    /// those of the integer parameter of `params` it names, which declares
    /// a range. A count is at least 1.
    pub(crate) fn bounds(
        &self,
        params: &Type,
        at: &str,
    ) -> Result<(u64, RangeInclusive<u64>), DescribeError> {
        let name = match self {
            Expr::Lit(0) => return Err(DescribeError::new(at, "a count of zero")),
            Expr::Lit(n) => return Ok((u64::from(*n), u64::from(*n)..=u64::from(*n))),
            Expr::Param(name) => *name,
        };
        let Type::Struct { fields } = params else {
            unreachable!("validated parameters are a struct")
        };
        let field = fields.iter().find(|f| f.name == name);
        let Some((Type::Int { range, .. }, Some(default))) = field.map(|f| (&f.ty, &f.default))
        else {
            return Err(DescribeError::new(
                at,
                "the count names no integer parameter",
            ));
        };
        let Some(range) = range else {
            return Err(DescribeError::new(
                at,
                "a count parameter declares a range: the admission checks and the chart \
                 take a count at its largest value",
            ));
        };
        if *range.start() < 1 {
            return Err(DescribeError::new(
                at,
                "a count parameter's values are at least 1",
            ));
        }
        let default = default.as_u64().expect("a validated default");
        let bound = |n: i64| u64::try_from(n).expect("at least 1");
        Ok((default, bound(*range.start())..=bound(*range.end())))
    }
}

/// How many members a family has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    min: u32,
    max: Expr,
}

impl Card {
    pub const fn range(min: u32, max: u32) -> Self {
        Card {
            min,
            max: Expr::Lit(max),
        }
    }

    /// One to the parameter's value.
    pub const fn param<T>(p: Param<T>) -> Self {
        Card {
            min: 1,
            max: Expr::param(p),
        }
    }
}

/// What a read that fails at the due time yields, or what an output
/// writes when withheld locally. A port takes the fills of its kind:
///
/// | fill | input | output |
/// |---|---|---|
/// | `Repeat` | video, data, event | video, data, event |
/// | `Black` | video | video |
/// | `Silence` | audio | audio |
/// | `Empty` | video, data, event | data, event |
/// | `Constant` | video, data | video, data |
/// | `None` | every kind | every kind |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fill {
    Repeat,
    Black,
    Silence,
    Empty,
    Constant,
    None,
}

impl Fill {
    const ALL: [Fill; 6] = [
        Fill::Repeat,
        Fill::Black,
        Fill::Silence,
        Fill::Empty,
        Fill::Constant,
        Fill::None,
    ];

    fn name(self) -> &'static str {
        match self {
            Fill::Repeat => "repeat",
            Fill::Black => "black",
            Fill::Silence => "silence",
            Fill::Empty => "empty",
            Fill::Constant => "constant",
            Fill::None => "none",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Fills {
    options: Vec<Fill>,
    default: Fill,
}

impl Fills {
    /// The entry of the fill at `at` of a port of `kind`, `port` an input
    /// or an output. It takes the fills the lane has content for: see
    /// `Input` and `Writing::withhold` in `mfdk_rt::lane`.
    fn render(&self, port: &str, kind: &str, at: &str) -> Result<Value, DescribeError> {
        let options: Vec<_> = self.options.iter().map(|f| f.name()).collect();
        once(&format!("{at}/options"), options.iter().copied())?;
        if !self.options.contains(&self.default) {
            return Err(DescribeError::new(
                format!("{at}/default"),
                "the fill default is not an option",
            ));
        }
        let (video, audio) = (kind == Video::NAME, kind == Audio::NAME);
        let taken = |fill: &Fill| match fill {
            Fill::None => true,
            Fill::Repeat => !audio,
            Fill::Black => video,
            Fill::Silence => audio,
            // A video output writes a grain of its one size.
            Fill::Empty => !audio && !(video && port == "output"),
            Fill::Constant => video || kind == Data::NAME,
        };
        if let Some(i) = self.options.iter().position(|fill| !taken(fill)) {
            let mut allowed = Fill::ALL.to_vec();
            allowed.retain(taken);
            let allowed: Vec<_> = allowed.iter().map(|f| f.name()).collect();
            return Err(DescribeError::new(
                format!("{at}/options/{i}"),
                format!(
                    "`{}` is no fill of {kind} {port}s, which take {}",
                    options[i],
                    allowed.join(", ")
                ),
            ));
        }
        Ok(json!({"options": options, "default": self.default.name()}))
    }
}

/// The input's arrival margin: derived, or a floor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Margin {
    #[default]
    Auto,
    FloorMs(u32),
}

/// BCP-004 receiver capabilities of a video or audio input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caps {
    kind: &'static str,
    formats: Vec<String>,
    frame: Option<(u32, u32)>,
    channels: Option<u32>,
}

impl Caps {
    fn check_formats(&self, allowed: &[String], at: &str) -> Result<(), DescribeError> {
        if self
            .formats
            .iter()
            .any(|f| !f.is_empty() && !allowed.contains(f))
        {
            return Err(DescribeError::new(
                format!("{at}/formats"),
                "caps name an undeclared format",
            ));
        }
        Ok(())
    }

    fn new<'a>(kind: &'static str, formats: impl IntoIterator<Item = &'a str>) -> Self {
        Caps {
            kind,
            formats: formats.into_iter().map(str::to_owned).collect(),
            frame: None,
            channels: None,
        }
    }

    pub fn video<'a>(formats: impl IntoIterator<Item = &'a str>) -> Self {
        Caps::new(Video::NAME, formats)
    }

    pub fn audio<'a>(formats: impl IntoIterator<Item = &'a str>) -> Self {
        Caps::new(Audio::NAME, formats)
    }

    /// The largest frame, a maximum; video only.
    pub fn frame(mut self, width: u32, height: u32) -> Self {
        self.frame = Some((width, height));
        self
    }

    /// Audio only.
    pub fn channels(mut self, channels: u32) -> Self {
        self.channels = Some(channels);
        self
    }

    /// The entry at `at` of the caps of an input of `kind`.
    fn render(&self, kind: &str, at: &str) -> Result<Value, DescribeError> {
        let refuse = |at: String, reason: &str| Err(DescribeError::new(at, reason));
        if self.kind != kind {
            return refuse(at.to_owned(), "the caps are another kind's");
        }
        if self.formats.is_empty() {
            return refuse(format!("{at}/formats"), "caps need formats");
        }
        for (i, format) in self.formats.iter().enumerate() {
            name(&format!("{at}/formats/{i}"), format)?;
        }
        let mut caps = json!({"formats": self.formats});
        if let Some((width, height)) = self.frame {
            if kind != Video::NAME {
                return refuse(format!("{at}/frame"), "a frame is a video input's");
            }
            if width == 0 || height == 0 {
                return refuse(format!("{at}/frame"), "a frame needs positive dimensions");
            }
            caps["frame"] = json!({"width": width, "height": height});
        }
        if let Some(channels) = self.channels {
            if kind != Audio::NAME {
                return refuse(format!("{at}/channels"), "channels are an audio input's");
            }
            if channels == 0 {
                return refuse(format!("{at}/channels"), "a channel count must be positive");
            }
            caps["channels"] = channels.into();
        }
        Ok(caps)
    }
}

/// An input as declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputDecl {
    name: &'static str,
    kind: &'static str,
    pattern: Option<&'static str>,
    formats: Vec<String>,
    caps: Option<Option<Caps>>,
    card: Option<Card>,
    offset: u64,
    margin: Margin,
    fill: Option<Fills>,
    group: Option<&'static str>,
    role: Option<&'static str>,
    pub(crate) nmos: bool,
}

/// Whether an IS-04 receiver of this kind can list the media type.
///
/// ```
/// use mfdk_describe::describe::receiver_media_type;
/// assert!(receiver_media_type("data", "video/smpte291"));
/// assert!(!receiver_media_type("audio", "video/v210"));
/// ```
pub fn receiver_media_type(kind: &str, media: &str) -> bool {
    let Some((top, sub)) = media.split_once('/') else {
        return false;
    };
    if top.is_empty()
        || sub.is_empty()
        || sub.contains('/')
        || media.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return false;
    }
    match kind {
        "video" => top == "video" && media != "video/smpte291",
        "audio" => top == "audio",
        "data" | "event" => media == "video/smpte291" || !matches!(top, "audio" | "video"),
        _ => false,
    }
}

fn grouping(
    port: &mut Value,
    at: &str,
    group: Option<&str>,
    role: Option<&str>,
) -> Result<(), DescribeError> {
    for (key, value) in [("group", group), ("role", role)] {
        if let Some(value) = value {
            if value.trim().is_empty() || value.contains(':') {
                return Err(DescribeError::new(
                    format!("{at}/{key}"),
                    "a group or role needs text without a colon",
                ));
            }
            port[key] = value.into();
        }
    }
    Ok(())
}

impl InputDecl {
    /// Set the group shared by related ports. Defaults to the member name.
    pub fn group(&mut self, group: &'static str) -> &mut Self {
        self.group = Some(group);
        self
    }

    /// Override the default group role (Video, Audio or Data).
    pub fn role(&mut self, role: &'static str) -> &mut Self {
        self.role = Some(role);
        self
    }

    pub fn formats<'a>(&mut self, formats: impl IntoIterator<Item = &'a str>) -> &mut Self {
        self.formats = formats.into_iter().map(str::to_owned).collect();
        self
    }

    /// Static capabilities; every format in `formats` unless given.
    pub fn caps(&mut self, caps: Caps) -> &mut Self {
        self.caps = Some(Some(caps));
        self
    }

    /// Capabilities `plan` computes from the booking.
    pub fn caps_from_plan(&mut self) -> &mut Self {
        self.caps = Some(None);
        self
    }

    /// A family's member count; one to one unless given.
    pub fn card(&mut self, card: Card) -> &mut Self {
        self.card = Some(card);
        self
    }

    /// The initial content offset in grains; 0 unless given.
    pub fn offset(&mut self, initial: u64) -> &mut Self {
        self.offset = initial;
        self
    }

    pub fn margin(&mut self, margin: Margin) -> &mut Self {
        self.margin = margin;
        self
    }

    /// `fill` as the one option and the default.
    pub fn fill(&mut self, fill: Fill) -> &mut Self {
        self.fill_options(&[fill], fill)
    }

    pub fn fill_options(&mut self, options: &[Fill], default: Fill) -> &mut Self {
        self.fill = Some(Fills {
            options: options.to_vec(),
            default,
        });
        self
    }

    /// The input is an IS-05 receiver.
    pub fn nmos_receiver(&mut self) -> &mut Self {
        self.nmos = true;
        self
    }

    /// The entry at `at`; a cardinality's parameter is one of `params`.
    pub(crate) fn render(&self, at: &str, params: &Type) -> Result<Value, DescribeError> {
        name(&format!("{at}/name"), self.name)?;
        if self.formats.is_empty() {
            return Err(DescribeError::new(at, "an input needs formats"));
        }
        for (i, format) in self.formats.iter().enumerate() {
            name(&format!("{at}/formats/{i}"), format)?;
            if self.nmos && !receiver_media_type(self.kind, format) {
                return Err(DescribeError::new(
                    format!("{at}/formats/{i}"),
                    "invalid receiver media type for this kind",
                ));
            }
        }
        if self.card.is_some() && self.pattern.is_none() {
            return Err(DescribeError::new(at, "a cardinality bounds a family"));
        }
        let caps_at = format!("{at}/caps");
        let caps = match &self.caps {
            Some(None) => json!("plan"),
            Some(Some(caps)) => {
                caps.check_formats(&self.formats, &caps_at)?;
                caps.render(self.kind, &caps_at)?
            }
            None => {
                let formats = self.formats.iter().map(String::as_str);
                Caps::new(self.kind, formats).render(self.kind, &caps_at)?
            }
        };
        let mut input = json!({
            "name": self.name,
            "kind": self.kind,
            "formats": self.formats,
            "caps": caps,
            "offset": {"initial": self.offset},
            "margin": match self.margin {
                Margin::Auto => json!("auto"),
                Margin::FloorMs(ms) => json!({"floorMs": ms}),
            },
        });
        if let Some(pattern) = self.pattern {
            self::pattern(&format!("{at}/namePattern"), pattern)?;
            input["namePattern"] = pattern.into();
            let card = self.card.clone().unwrap_or(Card::range(1, 1));
            let (_, max) = card.max.bounds(params, &format!("{at}/cardinality/max"))?;
            if u64::from(card.min) > *max.end() {
                return Err(DescribeError::new(
                    format!("{at}/cardinality"),
                    "a cardinality's min is above its max",
                ));
            }
            input["cardinality"] = json!({"min": card.min, "max": card.max.render()});
        }
        if let Some(fill) = &self.fill {
            input["fill"] = fill.render("input", self.kind, &format!("{at}/fill"))?;
        }
        grouping(&mut input, at, self.group, self.role)?;
        if self.nmos {
            input["nmos"] = "receiver".into();
        }
        Ok(input)
    }
}

/// How identical every replica's output is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Identity {
    /// Equal by fingerprint.
    L2,
    /// Equal bit for bit.
    L3,
}

/// How much of each video grain verification hashes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verify {
    Sampled,
    Full,
}

/// Video scan order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Interlace {
    #[default]
    Progressive,
    Tff,
    Bff,
}

/// An output's geometry: a literal, a parameter expression, or that of an
/// input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Geometry {
    form: GeometryForm,
    interlace: Option<Interlace>,
    colorimetry: Option<(String, String)>,
    provisional: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GeometryForm {
    Audio(Expr),
    Video { width: Expr, height: Expr },
    Follow(&'static str),
}

impl Geometry {
    fn of(form: GeometryForm) -> Self {
        Geometry {
            form,
            interlace: None,
            colorimetry: None,
            provisional: false,
        }
    }

    pub fn audio(channels: Expr) -> Self {
        Geometry::of(GeometryForm::Audio(channels))
    }

    /// Progressive, BT709 and SDR unless given.
    pub fn video(width: Expr, height: Expr) -> Self {
        Geometry::of(GeometryForm::Video { width, height })
    }

    /// The geometry of the input `src`, from its committed flow.
    pub fn follow(src: In<Video>) -> Self {
        Geometry::of(GeometryForm::Follow(src.name))
    }

    /// Video only. Interlaced, a grain is one field and the domain's rate
    /// the field rate: 50/1 or 60000/1001, all libmxl takes.
    pub fn interlace(mut self, scan: Interlace) -> Self {
        self.interlace = Some(scan);
        self
    }

    /// IS-04's colorspace and transfer characteristic; video only.
    pub fn colorimetry(mut self, space: &str, characteristic: &str) -> Self {
        self.colorimetry = Some((space.to_owned(), characteristic.to_owned()));
        self
    }

    pub fn provisional(mut self) -> Self {
        self.provisional = true;
        self
    }

    fn kind(&self) -> &'static str {
        match self.form {
            GeometryForm::Audio(_) => Audio::NAME,
            GeometryForm::Video { .. } | GeometryForm::Follow(_) => Video::NAME,
        }
    }

    /// The entry at `at`: a dimension's parameter is one of `params`, and
    /// a followed input one of `inputs`.
    fn render(
        &self,
        at: &str,
        params: &Type,
        inputs: &[InputDecl],
    ) -> Result<Value, DescribeError> {
        let mut geometry = match &self.form {
            GeometryForm::Video { width, height } => {
                width.bounds(params, &format!("{at}/width"))?;
                height.bounds(params, &format!("{at}/height"))?;
                let (colorspace, transfer) = self
                    .colorimetry
                    .clone()
                    .unwrap_or(("BT709".to_owned(), "SDR".to_owned()));
                name(&format!("{at}/colorspace"), &colorspace)?;
                name(&format!("{at}/transfer"), &transfer)?;
                json!({
                    "width": width.render(),
                    "height": height.render(),
                    "interlace": match self.interlace.unwrap_or_default() {
                        Interlace::Progressive => "progressive",
                        Interlace::Tff => "tff",
                        Interlace::Bff => "bff",
                    },
                    "colorspace": colorspace,
                    "transfer": transfer,
                })
            }
            _ if self.interlace.is_some() || self.colorimetry.is_some() => {
                return Err(DescribeError::new(
                    at,
                    "interlace and colorimetry are a video geometry's",
                ));
            }
            GeometryForm::Audio(channels) => {
                channels.bounds(params, &format!("{at}/channels"))?;
                json!({"channels": channels.render()})
            }
            GeometryForm::Follow(src) => {
                let declared = inputs
                    .iter()
                    .any(|i| i.name == *src && i.kind == Video::NAME && i.pattern.is_none());
                if !declared {
                    return Err(DescribeError::new(
                        format!("{at}/follow"),
                        "the geometry follows no declared video input",
                    ));
                }
                let capped = inputs.iter().any(|i| {
                    i.name == *src && matches!(&i.caps, Some(Some(Caps { frame: Some(_), .. })))
                });
                if !capped {
                    return Err(DescribeError::new(
                        format!("{at}/follow"),
                        "a followed input declares a static frame cap, which sizes the \
                         output's ring",
                    ));
                }
                json!({"follow": src})
            }
        };
        if self.provisional {
            geometry["provisional"] = true.into();
        }
        Ok(geometry)
    }
}

/// The size libmxl fixes data and event grains at.
pub const DATA_GRAIN_BYTES: u32 = 4096;

/// The bytes of an event envelope's header: a 4-byte magic, a version
/// byte, a reserved byte and a 16-bit event count.
pub const ENVELOPE_HEADER_BYTES: u32 = 8;

/// The bytes in front of each event of an envelope: its 16-bit length.
pub const EVENT_HEADER_BYTES: u32 = 2;

/// An output as declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputDecl {
    name: &'static str,
    pub(crate) kind: &'static str,
    pattern: Option<&'static str>,
    pub(crate) domain: Option<&'static str>,
    format: Option<String>,
    identity: Option<Identity>,
    verify: Option<Verify>,
    geometry: Option<Geometry>,
    max_bytes: Option<u32>,
    anc: Vec<(u8, u8)>,
    capacity: Option<(u32, u32)>,
    fill: Option<Fills>,
    group: Option<&'static str>,
    role: Option<&'static str>,
    pub(crate) nmos: bool,
}

impl OutputDecl {
    /// Set the group shared by related ports. Defaults to the member name.
    pub fn group(&mut self, group: &'static str) -> &mut Self {
        self.group = Some(group);
        self
    }

    /// Override the default group role (Video, Audio or Data).
    pub fn role(&mut self, role: &'static str) -> &mut Self {
        self.role = Some(role);
        self
    }

    pub fn domain(&mut self, domain: Domain) -> &mut Self {
        self.domain = Some(domain.0);
        self
    }

    pub fn format(&mut self, format: &str) -> &mut Self {
        self.format = Some(format.to_owned());
        self
    }

    pub fn identity(&mut self, identity: Identity) -> &mut Self {
        self.identity = Some(identity);
        self
    }

    /// Video at L3 only; sampled unless given.
    pub fn verify(&mut self, verify: Verify) -> &mut Self {
        self.verify = Some(verify);
        self
    }

    /// Required on audio and video outputs.
    pub fn geometry(&mut self, geometry: Geometry) -> &mut Self {
        self.geometry = Some(geometry);
        self
    }

    /// The bytes of a data grain the step writes, at most
    /// [`DATA_GRAIN_BYTES`], which it is unless given.
    pub fn max_bytes(&mut self, bytes: u32) -> &mut Self {
        self.max_bytes = Some(bytes);
        self
    }

    /// The ANC packets a data output carries, as `(DID, SDID)`.
    pub fn anc(&mut self, packets: &[(u8, u8)]) -> &mut Self {
        self.anc = packets.to_vec();
        self
    }

    /// Events per grain and the bytes of one event; required on an event
    /// output.
    pub fn capacity(&mut self, events: u32, max_event_bytes: u32) -> &mut Self {
        self.capacity = Some((events, max_event_bytes));
        self
    }

    pub fn fill(&mut self, fill: Fill) -> &mut Self {
        self.fill_options(&[fill], fill)
    }

    pub fn fill_options(&mut self, options: &[Fill], default: Fill) -> &mut Self {
        self.fill = Some(Fills {
            options: options.to_vec(),
            default,
        });
        self
    }

    /// The output is an IS-04 sender.
    pub fn nmos_sender(&mut self) -> &mut Self {
        self.nmos = true;
        self
    }

    /// The entry at `at`; a geometry's parameter is one of `params`, and
    /// a followed input one of `inputs`.
    pub(crate) fn render(
        &self,
        at: &str,
        params: &Type,
        inputs: &[InputDecl],
    ) -> Result<Value, DescribeError> {
        let refuse = |reason: &str| Err(DescribeError::new(at, reason));
        name(&format!("{at}/name"), self.name)?;
        let Some(domain) = self.domain else {
            return refuse("an output names its domain");
        };
        let Some(format) = &self.format else {
            return refuse("an output needs a format");
        };
        name(&format!("{at}/format"), format)?;
        let media = self.kind == Audio::NAME || self.kind == Video::NAME;
        match &self.geometry {
            None if media => return refuse("an audio or video output needs a geometry"),
            Some(_) if !media => return refuse("a data or event output takes no geometry"),
            Some(g) if g.kind() != self.kind => return refuse("the geometry is another kind's"),
            _ => {}
        }
        let data = self.kind == Data::NAME || self.kind == Event::NAME;
        if !data && (self.max_bytes.is_some() || !self.anc.is_empty()) {
            return refuse("max_bytes and anc are a data output's");
        }
        let verified = self.kind == Video::NAME && self.identity == Some(Identity::L3);
        if self.verify.is_some() && !verified {
            return refuse("verify is an L3 video output's");
        }
        let max_bytes = self.max_bytes.unwrap_or(DATA_GRAIN_BYTES);
        match (self.kind == Event::NAME, self.capacity) {
            (true, None) => return refuse("an event output needs a capacity"),
            (true, Some((0, _) | (_, 0))) => return refuse("a capacity of zero"),
            (true, Some((events, bytes)))
                if u64::from(ENVELOPE_HEADER_BYTES)
                    + u64::from(events) * (u64::from(EVENT_HEADER_BYTES) + u64::from(bytes))
                    > u64::from(max_bytes) =>
            {
                return refuse(
                    "the envelope, 8 + capacity x (2 + maxEventBytes) bytes, exceeds maxBytes",
                );
            }
            (false, Some(_)) => return refuse("a capacity is an event output's"),
            _ => {}
        }
        let mut output = json!({
            "name": self.name,
            "kind": self.kind,
            "domain": domain,
            "format": format,
        });
        if let Some(pattern) = self.pattern {
            self::pattern(&format!("{at}/namePattern"), pattern)?;
            output["namePattern"] = pattern.into();
        }
        if let Some(identity) = self.identity {
            output["identity"] = match identity {
                Identity::L2 => "L2",
                Identity::L3 => "L3",
            }
            .into();
        }
        if let Some(geometry) = &self.geometry {
            output["geometry"] = geometry.render(&format!("{at}/geometry"), params, inputs)?;
        }
        if verified {
            output["verify"] = match self.verify.unwrap_or(Verify::Sampled) {
                Verify::Sampled => "sampled",
                Verify::Full => "full",
            }
            .into();
        }
        if data {
            if max_bytes == 0 || max_bytes > DATA_GRAIN_BYTES {
                return refuse("max_bytes is 1 to 4096");
            }
            output["maxBytes"] = max_bytes.into();
        }
        if !self.anc.is_empty() {
            let packets: Vec<_> = self
                .anc
                .iter()
                .map(|(did, sdid)| json!({"did": did, "sdid": sdid}))
                .collect();
            output["anc"] = json!({"packets": packets});
        }
        if let Some((events, bytes)) = self.capacity {
            output["capacity"] = events.into();
            output["maxEventBytes"] = bytes.into();
        }
        if let Some(fill) = &self.fill {
            output["fill"] = fill.render("output", self.kind, &format!("{at}/fill"))?;
        }
        grouping(&mut output, at, self.group, self.role)?;
        if self.nmos {
            output["nmos"] = "sender".into();
        }
        Ok(output)
    }
}

/// Which NMOS interfaces the function serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Nmos {
    pub is04: bool,
    pub is05: bool,
    pub is12: bool,
}

impl Nmos {
    /// IS-04, IS-05 and IS-12.
    pub const fn on() -> Self {
        Nmos {
            is04: true,
            is05: true,
            is12: true,
        }
    }
}

/// A platform a function is built and runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Platform {
    LinuxAmd64,
    LinuxArm64,
}

impl Platform {
    fn name(self) -> &'static str {
        match self {
            Platform::LinuxAmd64 => "linux/amd64",
            Platform::LinuxArm64 => "linux/arm64",
        }
    }

    fn arch(self) -> &'static str {
        match self {
            Platform::LinuxAmd64 => "amd64",
            Platform::LinuxArm64 => "arm64",
        }
    }
}

/// What kind of value a metric reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricKind {
    Counter,
    Gauge,
    Histogram,
}

/// The backend a device runs content on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    /// An accelerator of a kind and an architecture.
    Accelerator { kind: String, arch: Arch },
    /// A programmable device loaded with a bitstream.
    Bitstream { digest: String },
}

/// An accelerator's architecture: a literal, or a top-level `key`
/// parameter, since the architecture enters the compatibility key and a
/// `key` value is the one a booking adds to it.
///
/// ```
/// use mfdk_describe::declare::Param;
/// use mfdk_describe::describe::Arch;
///
/// // The Parameters derive declares a `gpu_arch: String` field this way.
/// const GPU_ARCH: Param<String> = Param::new("gpu_arch");
/// assert_eq!(Arch::param(GPU_ARCH), Arch::Param("gpu_arch"));
/// assert_eq!(Arch::lit("sm_90"), Arch::Lit("sm_90".into()));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Arch {
    Lit(String),
    Param(&'static str),
}

impl Arch {
    pub fn lit(arch: &str) -> Self {
        Arch::Lit(arch.to_owned())
    }

    pub const fn param(p: Param<String>) -> Self {
        Arch::Param(p.name())
    }

    /// The entry at `at`; a parameter is one of `params`.
    fn render(&self, at: &str, params: &Type) -> Result<Value, DescribeError> {
        let name = match self {
            Arch::Lit(arch) => {
                self::name(at, arch)?;
                return Ok(arch.as_str().into());
            }
            Arch::Param(name) => *name,
        };
        let Type::Struct { fields } = params else {
            unreachable!("validated parameters are a struct")
        };
        let field = fields.iter().find(|f| f.name == name);
        match field {
            Some(f) if matches!(f.ty, Type::String { .. }) && f.change == Some(Change::Key) => {
                Ok(json!({"param": name}))
            }
            _ => Err(DescribeError::new(
                at,
                "the architecture names no string parameter of class key",
            )),
        }
    }
}

/// A device the function requests, as a Kubernetes extended resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    resource: String,
    count: u32,
    memory_mib: Option<u32>,
    backend: Option<Backend>,
}

impl Device {
    pub fn new(resource: &str, count: u32) -> Self {
        Device {
            resource: resource.to_owned(),
            count,
            memory_mib: None,
            backend: None,
        }
    }

    pub fn memory_mib(mut self, mib: u32) -> Self {
        self.memory_mib = Some(mib);
        self
    }

    pub fn backend(mut self, backend: Backend) -> Self {
        self.backend = Some(backend);
        self
    }

    /// The entry at `at`; an architecture's parameter is one of `params`.
    fn render(&self, at: &str, params: &Type) -> Result<Value, DescribeError> {
        name(&format!("{at}/resource"), &self.resource)?;
        if self.count == 0 || self.memory_mib == Some(0) {
            return Err(DescribeError::new(at, "a device count or memory of zero"));
        }
        let mut device = json!({"resource": self.resource, "count": self.count});
        if let Some(mib) = self.memory_mib {
            device["memoryMib"] = mib.into();
        }
        let backend = format!("{at}/backend");
        match &self.backend {
            Some(Backend::Accelerator { kind, arch }) => {
                name(&format!("{backend}/accelerator/kind"), kind)?;
                let arch = arch.render(&format!("{backend}/accelerator/arch"), params)?;
                device["backend"] = json!({"accelerator": {"kind": kind, "arch": arch}});
            }
            Some(Backend::Bitstream { digest }) => {
                name(&format!("{backend}/bitstream/digest"), digest)?;
                device["backend"] = json!({"bitstream": {"digest": digest}});
            }
            None => {}
        }
        Ok(device)
    }
}

/// A runtime extension registered by the function. It counts as changing
/// content, and so enters the compatibility key, unless it declares
/// otherwise.
#[derive(Clone)]
pub struct Extension {
    name: String,
    content_affecting: bool,
    hooks: Option<&'static dyn Hooks>,
    version: Option<String>,
    package: Option<String>,
}

impl Extension {
    pub fn new(name: &str) -> Self {
        Extension {
            name: name.to_owned(),
            content_affecting: true,
            hooks: None,
            version: None,
            package: None,
        }
    }

    /// The Cargo package the extension is, by `env!("CARGO_PKG_NAME")` and
    /// `env!("CARGO_PKG_VERSION")` in its own crate. The lock pins that
    /// version and the checksum `Cargo.lock` records for it.
    pub fn package(mut self, name: &str, version: &str) -> Self {
        self.package = Some(name.to_owned());
        self.version = Some(version.to_owned());
        self
    }

    /// The extension's version, which changes whenever the content it
    /// computes changes; the lock pins it. A content-affecting extension
    /// without one is refused at start.
    pub fn version(mut self, version: &str) -> Self {
        self.version = Some(version.to_owned());
        self
    }

    /// The version the extension declares.
    pub fn version_of(&self) -> Option<&str> {
        self.version.as_deref()
    }

    /// The Cargo package the extension declares.
    pub fn package_of(&self) -> Option<&str> {
        self.package.as_deref()
    }

    /// The extension changes no content, so it stays out of the
    /// compatibility key.
    pub fn not_content_affecting(mut self) -> Self {
        self.content_affecting = false;
        self
    }

    /// The hooks the runtime calls; without them the extension only
    /// declares.
    pub fn hooks(mut self, hooks: &'static dyn Hooks) -> Self {
        self.hooks = Some(hooks);
        self
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn hooks_of(&self) -> Option<&'static dyn Hooks> {
        self.hooks
    }
}

impl fmt::Debug for Extension {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Extension")
            .field("name", &self.name)
            .field("content_affecting", &self.content_affecting)
            .field("hooks", &self.hooks.is_some())
            .field("version", &self.version)
            .field("package", &self.package)
            .finish()
    }
}

/// Two registrations are equal with the same hooks object.
impl PartialEq for Extension {
    fn eq(&self, other: &Self) -> bool {
        let hooks = match (self.hooks, other.hooks) {
            (Some(a), Some(b)) => std::ptr::addr_eq(a, b),
            (a, b) => a.is_none() && b.is_none(),
        };
        self.name == other.name
            && self.content_affecting == other.content_affecting
            && self.version == other.version
            && self.package == other.package
            && hooks
    }
}

impl Eq for Extension {}

/// The function's own web UI, served at `/` on the API's listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ui {
    /// Files in the binary, each by its path.
    Embedded(&'static [(&'static str, &'static [u8])]),
    /// A directory of the image, read once at start.
    Dir(String),
}

impl Ui {
    /// The files `mfdk::include_ui!` reads when the function is built.
    pub fn embedded(files: &'static [(&'static str, &'static [u8])]) -> Ui {
        Ui::Embedded(files)
    }

    /// The files of the directory `path`, read once as the function starts.
    pub fn dir(path: impl Into<String>) -> Ui {
        Ui::Dir(path.into())
    }
}

/// The most integer fields a log event carries.
pub const MAX_LOG_EVENT_FIELDS: usize = 5;

/// The series a function's metrics export unless it declares a budget.
pub const SERIES_BUDGET: u32 = 500;

/// The series a histogram metric exports: 16 buckets, `+Inf`, its sum and
/// its count.
pub const HISTOGRAM_SERIES: u32 = 19;

/// Function names the runtime's own series and log events take: a
/// function's series are `<function>_<name>` and its events
/// `<function>.<name>`. The metric namespaces, also with a hyphen after
/// them, and every subsystem of the runtime's event catalogue a function
/// name can spell. `schemas/mfdk-descriptor-v1.schema.json` refuses the
/// same names.
pub const RESERVED_FUNCTION_NAMES: [&str; 23] = [
    "mfdk",
    "mxl",
    "otlp",
    "ops",
    "rt",
    "readiness",
    "signal",
    "exit",
    "input",
    "output",
    "tick",
    "clock",
    "verifier",
    "arrivals",
    "replica",
    "fault",
    "departure",
    "remedy",
    "contact",
    "function",
    "auth",
    "audit",
    "nmos",
];

/// Refuses a function name that [`RESERVED_FUNCTION_NAMES`] holds, or
/// that starts with a metric namespace and a hyphen, whose series would
/// then join the runtime's.
pub fn function_name(name: &str) -> Result<(), DescribeError> {
    let namespace = RESERVED_FUNCTION_NAMES[..3].iter().any(|n| {
        name.strip_prefix(n)
            .is_some_and(|rest| rest.starts_with('-'))
    });
    if RESERVED_FUNCTION_NAMES.contains(&name) || namespace {
        return Err(DescribeError::new(
            "/function/name",
            format!("{name}: the runtime's own series or log events take this name"),
        ));
    }
    Ok(())
}

/// The keys every log record carries, which a field cannot be named.
pub const RESERVED_LOG_FIELDS: [&str; 9] = [
    "ts",
    "level",
    "event",
    "msg",
    "kind",
    "function",
    "namespace",
    "pod",
    "index",
];

/// A fixed-size scalar a telemetry value is made of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scalar {
    Bool,
    U8,
    U16,
    U32,
    U64,
    I8,
    I16,
    I32,
    I64,
    F32,
    F64,
}

impl Scalar {
    fn name(self) -> &'static str {
        match self {
            Scalar::Bool => "bool",
            Scalar::U8 => "u8",
            Scalar::U16 => "u16",
            Scalar::U32 => "u32",
            Scalar::U64 => "u64",
            Scalar::I8 => "i8",
            Scalar::I16 => "i16",
            Scalar::I32 => "i32",
            Scalar::I64 => "i64",
            Scalar::F32 => "f32",
            Scalar::F64 => "f64",
        }
    }
}

/// A telemetry topic's value type: a scalar, or a fixed array of one,
/// written `f32` and `f32[2]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelemetryType {
    Scalar(Scalar),
    Array(Scalar, u32),
}

/// A telemetry topic's highest rate unless given, in hertz.
pub const DEFAULT_TELEMETRY_HZ: u32 = 25;
/// The highest rate a telemetry topic can declare, in hertz.
pub const MAX_TELEMETRY_HZ: u32 = 60;

/// A telemetry topic as declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelemetryDecl {
    topic: String,
    ty: TelemetryType,
    max_hz: u32,
}

impl TelemetryDecl {
    /// The highest rate the stream sends the topic at, 1 to
    /// [`MAX_TELEMETRY_HZ`]; [`DEFAULT_TELEMETRY_HZ`] unless given.
    pub fn max_hz(&mut self, hz: u32) -> &mut Self {
        self.max_hz = hz;
        self
    }

    /// The entry at `at`.
    fn render(&self, at: &str) -> Result<Value, DescribeError> {
        let ty = match self.ty {
            TelemetryType::Scalar(s) => s.name().to_owned(),
            TelemetryType::Array(_, 0) => {
                return Err(DescribeError::new(
                    format!("{at}/type"),
                    "an array of no items",
                ));
            }
            TelemetryType::Array(s, len) => format!("{}[{len}]", s.name()),
        };
        if !(1..=MAX_TELEMETRY_HZ).contains(&self.max_hz) {
            return Err(DescribeError::new(
                format!("{at}/maxHz"),
                "a telemetry rate is 1 to 60 Hz",
            ));
        }
        Ok(json!({"type": ty, "maxHz": self.max_hz}))
    }
}

/// The declaration `describe` fills.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Describe {
    profile: Option<Profile>,
    replicas: Option<(u32, RangeInclusive<u32>)>,
    pub(crate) state_class: StateClass,
    state_max_bytes: Option<u64>,
    pub(crate) signal_max_bytes: Option<u64>,
    pub(crate) domains: Vec<DomainDecl>,
    pub(crate) inputs: Vec<InputDecl>,
    pub(crate) outputs: Vec<OutputDecl>,
    pub(crate) nmos: Nmos,
    pub(crate) nmos_workers: Vec<String>,
    roles: Option<Vec<Role>>,
    secrets: Vec<(String, Vec<String>)>,
    metrics: Vec<(String, MetricKind)>,
    series_budget: Option<u32>,
    log_events: Vec<(String, Vec<String>)>,
    targets: Option<(u32, u32)>,
    ui: Option<(Ui, Option<String>)>,
    telemetry: Vec<TelemetryDecl>,
    platforms: Option<(Vec<Platform>, String)>,
    cpu_baselines: Vec<(Platform, String, String)>,
    devices: Vec<Device>,
    extensions: Vec<Extension>,
    clock_guard_ms: Option<u32>,
    pub(crate) rt_require_fifo: bool,
    pub(crate) rt_strict: bool,
    reference: Option<&'static str>,
    image_flavour: Option<String>,
}

impl Describe {
    /// The modes the function offers; a singleton unless given.
    pub fn profile(&mut self, profile: Profile) -> &mut Self {
        self.profile = Some(profile);
        self
    }

    /// The profile as declared.
    pub fn profile_decl(&self) -> Profile {
        self.profile.clone().unwrap_or(Profile::singleton())
    }

    /// N for a lockstep booking, its default and range, each 3, 5 or 7;
    /// 3 within 3 to 7 unless given.
    pub fn replicas(&mut self, default: u32, range: RangeInclusive<u32>) -> &mut Self {
        self.replicas = Some((default, range));
        self
    }

    pub fn state_class(&mut self, class: StateClass) -> &mut Self {
        self.state_class = class;
        self
    }

    /// The bound on the state's canonical encoding; 1 MiB unless given.
    pub fn state_max_bytes(&mut self, bytes: u64) -> &mut Self {
        self.state_max_bytes = Some(bytes);
        self
    }

    /// The largest signal state, the bytes `Snapshot` copies of the
    /// component's `self`: required of an `unbounded` component, refused
    /// on a `stateless` one.
    pub fn signal_state_max_bytes(&mut self, bytes: u64) -> &mut Self {
        self.signal_max_bytes = Some(bytes);
        self
    }

    /// The clock domain `domain`, declared on first use.
    pub fn domain(&mut self, domain: Domain) -> &mut DomainDecl {
        let i = match self.domains.iter().position(|d| d.name == domain.0) {
            Some(i) => i,
            None => {
                self.domains.push(DomainDecl {
                    name: domain.0,
                    rate: None,
                    block: Expr::Lit(1),
                    execution: None,
                    depth: 1,
                    compute_us: None,
                    params_pool_bytes: DEFAULT_PARAMS_POOL_BYTES,
                    ahead_ms: None,
                });
                self.domains.len() - 1
            }
        };
        &mut self.domains[i]
    }

    pub fn input(&mut self, port: impl InputPort) -> &mut InputDecl {
        let (name, kind, pattern) = port.port();
        self.inputs.push(InputDecl {
            name,
            kind,
            pattern,
            formats: Vec::new(),
            caps: None,
            card: None,
            offset: 0,
            margin: Margin::Auto,
            fill: None,
            group: None,
            role: None,
            nmos: false,
        });
        self.inputs.last_mut().expect("pushed")
    }

    pub fn output(&mut self, port: impl OutputPort) -> &mut OutputDecl {
        let (name, kind, pattern) = port.port();
        self.outputs.push(OutputDecl {
            name,
            kind,
            pattern,
            domain: None,
            format: None,
            identity: None,
            verify: None,
            geometry: None,
            max_bytes: None,
            anc: Vec::new(),
            capacity: None,
            fill: None,
            group: None,
            role: None,
            nmos: false,
        });
        self.outputs.last_mut().expect("pushed")
    }

    /// The NMOS interfaces served; none unless given.
    pub fn nmos(&mut self, nmos: Nmos) -> &mut Self {
        self.nmos = nmos;
        self
    }

    /// An IS-12 worker of role `role` in the device model, after those
    /// declared before it. Needs IS-12. A controller's write of its
    /// `enabled` is stored and served, and does not reach the function.
    pub fn nmos_worker(&mut self, role: &str) -> &mut Self {
        self.nmos_workers.push(role.into());
        self
    }

    /// The roles a token may carry; viewer, operator and admin unless
    /// given.
    pub fn roles(&mut self, roles: &[Role]) -> &mut Self {
        self.roles = Some(roles.to_vec());
        self
    }

    /// A Secret the function reads, by name and keys.
    pub fn secret(&mut self, name: &str, keys: &[&str]) -> &mut Self {
        let keys = keys.iter().map(|k| (*k).to_owned()).collect();
        self.secrets.push((name.to_owned(), keys));
        self
    }

    pub fn metric(&mut self, name: &str, kind: MetricKind) -> &mut Self {
        self.metrics.push((name.to_owned(), kind));
        self
    }

    /// The most series the function's metrics export, [`SERIES_BUDGET`]
    /// unless declared: a counter or a gauge one, a histogram
    /// [`HISTOGRAM_SERIES`].
    pub fn series_budget(&mut self, series: u32) -> &mut Self {
        self.series_budget = Some(series);
        self
    }

    /// A log event with up to [`MAX_LOG_EVENT_FIELDS`] integer fields.
    pub fn log_event(&mut self, name: &str, fields: &[&str]) -> &mut Self {
        let fields = fields.iter().map(|f| (*f).to_owned()).collect();
        self.log_events.push((name.to_owned(), fields));
        self
    }

    /// The latency targets for media and for commands, in milliseconds.
    pub fn targets(&mut self, media_ms: u32, command_ms: u32) -> &mut Self {
        self.targets = Some((media_ms, command_ms));
        self
    }

    /// The function's web UI and its Content-Security-Policy, `None` for
    /// `default-src 'self'; frame-ancestors 'self'; base-uri 'self'`. One
    /// declared replaces that whole.
    pub fn ui(&mut self, ui: Ui, csp: Option<&str>) -> &mut Self {
        self.ui = Some((ui, csp.map(str::to_owned)));
        self
    }

    /// The UI declared, with its policy.
    pub fn declared_ui(&self) -> Option<(&Ui, Option<&str>)> {
        self.ui.as_ref().map(|(ui, csp)| (ui, csp.as_deref()))
    }

    /// A telemetry topic and its value type.
    pub fn telemetry(&mut self, topic: &str, ty: TelemetryType) -> &mut TelemetryDecl {
        self.telemetry.push(TelemetryDecl {
            topic: topic.to_owned(),
            ty,
            max_hz: DEFAULT_TELEMETRY_HZ,
        });
        self.telemetry.last_mut().expect("pushed")
    }

    /// Narrows the platforms from linux/amd64 and linux/arm64, for a
    /// reason.
    pub fn platforms(&mut self, platforms: &[Platform], reason: &str) -> &mut Self {
        self.platforms = Some((platforms.to_vec(), reason.to_owned()));
        self
    }

    /// Raises a platform's CPU baseline above the BOM's, for a reason.
    pub fn cpu_baseline(&mut self, platform: Platform, baseline: &str, reason: &str) -> &mut Self {
        self.cpu_baselines
            .push((platform, baseline.to_owned(), reason.to_owned()));
        self
    }

    pub fn device(&mut self, device: Device) -> &mut Self {
        self.devices.push(device);
        self
    }

    pub fn extension(&mut self, extension: Extension) -> &mut Self {
        self.extensions.push(extension);
        self
    }

    /// The extensions registered, in registration order.
    pub fn extensions(&self) -> &[Extension] {
        &self.extensions
    }

    /// The clock guard g this function requires, in milliseconds.
    pub fn clock_guard_ms(&mut self, ms: u32) -> &mut Self {
        self.clock_guard_ms = Some(ms);
        self
    }

    /// `rt.require: fifo`: the function is not ready while a thread that
    /// asked for SCHED_FIFO runs without it.
    pub fn rt_require_fifo(&mut self) -> &mut Self {
        self.rt_require_fifo = true;
        self
    }

    /// `rt.strict`: a degraded RT set-up step refuses the start.
    pub fn rt_strict(&mut self) -> &mut Self {
        self.rt_strict = true;
        self
    }

    /// The output whose tick the function's timing refers to.
    pub fn reference(&mut self, output: Out<impl Kind>) -> &mut Self {
        self.reference = Some(output.name);
        self
    }

    /// The image flavour; `base` unless given.
    pub fn image_flavour(&mut self, flavour: &str) -> &mut Self {
        self.image_flavour = Some(flavour.to_owned());
        self
    }

    pub(crate) fn render_profile(&self) -> Result<(Value, Option<Value>), DescribeError> {
        let profile = self.profile_decl();
        profile
            .check()
            .map_err(|reason| DescribeError::new("/components/0/profile", reason))?;
        if !profile.lockstep {
            if self.replicas.is_some() {
                return Err(DescribeError::new(
                    "/components/0/replicas",
                    "replicas need a profile offering lockstep",
                ));
            }
            return Ok((profile.render(), None));
        }
        let (default, range) = self.replicas.clone().unwrap_or((3, 3..=7));
        let odd = |n: u32| matches!(n, 3 | 5 | 7);
        if ![default, *range.start(), *range.end()].into_iter().all(odd)
            || !range.contains(&default)
        {
            return Err(DescribeError::new(
                "/components/0/replicas",
                "N is 3, 5 or 7, its default within its range",
            ));
        }
        let replicas = json!({"default": default, "min": range.start(), "max": range.end()});
        Ok((profile.render(), Some(replicas)))
    }

    pub(crate) fn state_entry(&self) -> Result<Value, DescribeError> {
        let max_bytes = self
            .state_max_bytes
            .unwrap_or(crate::codec::DEFAULT_MAX_STATE_BYTES);
        if max_bytes == 0 {
            return Err(DescribeError::new(
                "/components/0/state/maxBytes",
                "a state bound of zero bytes",
            ));
        }
        let mut entry = json!({
            "class": match self.state_class {
                StateClass::Stateless => "stateless",
                StateClass::Unbounded => "unbounded",
            },
            "maxBytes": max_bytes,
        });
        let at = "/components/0/state/signalMaxBytes";
        match (self.state_class, self.signal_max_bytes) {
            (StateClass::Unbounded, None) => {
                return Err(DescribeError::new(
                    at,
                    "an unbounded component declares its largest signal state with \
                     signal_state_max_bytes",
                ));
            }
            (StateClass::Stateless, Some(_)) => {
                return Err(DescribeError::new(
                    at,
                    "a stateless component transfers no signal state",
                ));
            }
            (_, Some(0)) => {
                return Err(DescribeError::new(at, "a signal state bound of zero bytes"));
            }
            (_, Some(bytes)) => entry["signalMaxBytes"] = bytes.into(),
            (StateClass::Stateless, None) => {}
        }
        Ok(entry)
    }

    /// The function-level keys, defaults resolved.
    pub(crate) fn function_keys(&self) -> Result<Map<String, Value>, DescribeError> {
        let mut keys = Map::new();
        let mut put = |name: &str, value: Value| {
            keys.insert(name.to_owned(), value);
        };
        let mut nmos =
            json!({"is04": self.nmos.is04, "is05": self.nmos.is05, "is12": self.nmos.is12});
        if !self.nmos_workers.is_empty() {
            nmos["workers"] = json!(self.nmos_workers);
        }
        put("nmos", nmos);
        let roles = self
            .roles
            .clone()
            .unwrap_or(vec![Role::Viewer, Role::Operator, Role::Admin]);
        let roles: Vec<_> = roles.into_iter().map(Role::name).collect();
        if roles.is_empty() {
            return Err(DescribeError::new("/auth/roles", "no role"));
        }
        once("/auth/roles", roles.iter().copied())?;
        put("auth", json!({"roles": roles}));
        self.image_keys(&mut put)?;
        let mut secrets = Vec::new();
        for (i, (secret, keys)) in self.secrets.iter().enumerate() {
            let at = format!("/secrets/{i}");
            name(&format!("{at}/name"), secret)?;
            if keys.is_empty() {
                return Err(DescribeError::new(
                    format!("{at}/keys"),
                    "a secret of no keys",
                ));
            }
            for (k, key) in keys.iter().enumerate() {
                name(&format!("{at}/keys/{k}"), key)?;
            }
            secrets.push(json!({"name": secret, "keys": keys}));
        }
        once("/secrets", self.secrets.iter().map(|(n, _)| n.as_str()))?;
        put("secrets", secrets.into());
        // Exported as `<function>_<name>`, which Prometheus must accept.
        let metric_name = |n: &str| {
            n.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
                && n.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        };
        let mut metrics = Vec::new();
        for (i, (metric, kind)) in self.metrics.iter().enumerate() {
            name(&format!("/metrics/{i}/name"), metric)?;
            if !metric_name(metric) {
                return Err(DescribeError::new(
                    format!("/metrics/{i}/name"),
                    "a metric name is lower-case letters, digits and underscores",
                ));
            }
            let kind = match kind {
                MetricKind::Counter => "counter",
                MetricKind::Gauge => "gauge",
                MetricKind::Histogram => "histogram",
            };
            metrics.push(json!({"name": metric, "kind": kind}));
        }
        once("/metrics", self.metrics.iter().map(|(n, _)| n.as_str()))?;
        let series: u32 = (self.metrics.iter())
            .map(|(_, k)| match k {
                MetricKind::Histogram => HISTOGRAM_SERIES,
                _ => 1,
            })
            .sum();
        let budget = self.series_budget.unwrap_or(SERIES_BUDGET);
        if series > budget {
            return Err(DescribeError::new(
                "/metrics",
                format!("the metrics export {series} series, over the budget of {budget}"),
            ));
        }
        if let Some(budget) = self.series_budget {
            put("seriesBudget", budget.into());
        }
        put("metrics", metrics.into());
        let mut events = Vec::new();
        for (i, (event, fields)) in self.log_events.iter().enumerate() {
            let at = format!("/logEvents/{i}");
            name(&format!("{at}/name"), event)?;
            if !metric_name(event) {
                return Err(DescribeError::new(
                    format!("{at}/name"),
                    "an event name is lower-case letters, digits and underscores",
                ));
            }
            if fields.len() > MAX_LOG_EVENT_FIELDS {
                return Err(DescribeError::new(
                    format!("{at}/fields"),
                    "a log event carries at most five fields",
                ));
            }
            for (f, field) in fields.iter().enumerate() {
                name(&format!("{at}/fields/{f}"), field)?;
                if RESERVED_LOG_FIELDS.contains(&field.as_str()) {
                    return Err(DescribeError::new(
                        format!("{at}/fields/{f}"),
                        "every log record carries this key",
                    ));
                }
            }
            once(&format!("{at}/fields"), fields.iter().map(String::as_str))?;
            events.push(json!({"name": event, "fields": fields}));
        }
        once(
            "/logEvents",
            self.log_events.iter().map(|(n, _)| n.as_str()),
        )?;
        put("logEvents", events.into());
        let mut telemetry = Map::new();
        for topic in &self.telemetry {
            let at = format!("/telemetry/{}", escape_pointer(&topic.topic));
            name(&at, &topic.topic)?;
            if telemetry.contains_key(&topic.topic) {
                return Err(DescribeError::new(at, "the topic is declared twice"));
            }
            telemetry.insert(topic.topic.clone(), topic.render(&at)?);
        }
        put("telemetry", Value::Object(telemetry));
        let mut extensions = Vec::new();
        for (i, e) in self.extensions.iter().enumerate() {
            name(&format!("/extensions/{i}/name"), &e.name)?;
            if e.version.as_deref() == Some("") {
                let at = format!("/extensions/{i}/version");
                return Err(DescribeError::new(at, "the version is empty"));
            }
            extensions.push(json!({"name": e.name, "contentAffecting": e.content_affecting}));
        }
        once(
            "/extensions",
            self.extensions.iter().map(|e| e.name.as_str()),
        )?;
        put("extensions", extensions.into());
        if let Some((media, command)) = self.targets {
            put("targets", json!({"mediaMs": media, "commandMs": command}));
        }
        if let Some((bundle, csp)) = &self.ui {
            let mut ui = match bundle {
                Ui::Embedded(_) => json!({"bundle": "embedded"}),
                Ui::Dir(dir) => {
                    name("/ui/dir", dir)?;
                    json!({"bundle": "dir", "dir": dir})
                }
            };
            if let Some(csp) = csp {
                ui["csp"] = csp.as_str().into();
            }
            put("ui", ui);
        }
        if let Some(ms) = self.clock_guard_ms {
            put("clock", json!({"guardMs": ms}));
        }
        if let Some(output) = self.reference {
            put("referenceEssence", output.into());
        }
        Ok(keys)
    }
    fn image_keys(&self, put: &mut impl FnMut(&str, Value)) -> Result<(), DescribeError> {
        let flavour = self.image_flavour.as_deref().unwrap_or("base");
        name("/image/flavour", flavour)?;
        put("image", json!({"flavour": flavour}));
        let platforms = match &self.platforms {
            None => json!({"values": ["linux/amd64", "linux/arm64"]}),
            Some((values, reason)) => {
                if values.is_empty() {
                    return Err(DescribeError::new("/platforms/values", "no platform"));
                }
                once("/platforms/values", values.iter().map(|p| p.name()))?;
                if values.len() == 2 {
                    return Err(DescribeError::new(
                        "/platforms/values",
                        "both platforms are the default, not a narrowing",
                    ));
                }
                if reason.trim().is_empty() {
                    return Err(DescribeError::new(
                        "/platforms/reason",
                        "a narrowing needs a reason",
                    ));
                }
                let mut values = values.clone();
                values.sort();
                let values: Vec<_> = values.into_iter().map(Platform::name).collect();
                json!({"values": values, "reason": reason})
            }
        };
        put("platforms", platforms);
        if !self.cpu_baselines.is_empty() {
            let mut baselines = Map::new();
            for (platform, baseline, reason) in &self.cpu_baselines {
                let at = format!("/cpuBaseline/{}", platform.arch());
                if baselines.contains_key(platform.arch()) {
                    return Err(DescribeError::new(at, "a second baseline for the platform"));
                }
                name(&format!("{at}/baseline"), baseline)?;
                if reason.trim().is_empty() {
                    return Err(DescribeError::new(
                        format!("{at}/reason"),
                        "a raised baseline needs a reason",
                    ));
                }
                let entry = json!({"baseline": baseline, "reason": reason});
                baselines.insert(platform.arch().to_owned(), entry);
            }
            put("cpuBaseline", Value::Object(baselines));
        }
        Ok(())
    }

    /// Refuses a port name declared twice in one direction: a claim's
    /// port resolves by its name within its direction.
    pub(crate) fn ports_once(&self) -> Result<(), DescribeError> {
        for (at, names) in [
            (
                "/components/0/inputs",
                self.inputs.iter().map(|i| i.name).collect::<Vec<_>>(),
            ),
            (
                "/components/0/outputs",
                self.outputs.iter().map(|o| o.name).collect(),
            ),
        ] {
            if let Some((i, n)) = repeated(names) {
                return Err(DescribeError::new(
                    format!("{at}/{i}/name"),
                    format!("port `{n}` is declared twice"),
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn devices(&self, params: &Type) -> Result<Value, DescribeError> {
        let at = "/components/0/devices";
        let devices = self
            .devices
            .iter()
            .enumerate()
            .map(|(i, d)| d.render(&format!("{at}/{i}"), params))
            .collect::<Result<Vec<_>, _>>()?;
        once(at, self.devices.iter().map(|d| d.resource.as_str()))?;
        Ok(devices.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A function named after a metric namespace or a subsystem of the
    // event catalogue would export into the runtime's series or share an
    // event id with it.
    #[test]
    fn a_function_name_the_runtime_takes_is_refused() {
        for name in [
            "mfdk",
            "mfdk-sync",
            "mxl-gen",
            "otlp",
            "replica",
            "exit",
            "rt",
            "nmos",
        ] {
            assert_eq!(
                function_name(name).unwrap_err().at,
                "/function/name",
                "{name}"
            );
        }
        for name in ["tcgen", "frame-sync", "mfdkx", "replicas", "exit-gate"] {
            assert!(function_name(name).is_ok(), "{name}");
        }
    }

    fn no_params() -> Type {
        Type::Struct { fields: Vec::new() }
    }

    fn keys(p: Profile) -> Option<Value> {
        p.redundancy().map(|f| {
            let defaults = f.default.clone().unwrap();
            let Type::Struct { fields } = f.ty else {
                unreachable!()
            };
            let names: Vec<_> = fields.iter().map(|f| f.name.clone()).collect();
            json!({"keys": names, "defaults": defaults})
        })
    }

    #[test]
    fn a_port_declares_only_the_fills_its_kind_can_hand_over() {
        use Fill::*;
        let p = params();
        let (video, data) = ("video/v210", "video/smpte291");
        let refused = |rendered: Result<Value, DescribeError>| match rendered {
            Ok(_) => false,
            Err(e) => {
                assert_eq!(e.at, "/p/fill/options/1", "{e}");
                assert!(e.reason.ends_with("none"), "{e}");
                true
            }
        };
        for (fill, inputs, outputs) in [
            // Whether video, data, audio and event ports take the fill.
            (Repeat, [true, true, false, true], [true, true, false, true]),
            (
                Black,
                [true, false, false, false],
                [true, false, false, false],
            ),
            (
                Silence,
                [false, false, true, false],
                [false, false, true, false],
            ),
            // A video output's grain has one size, so none is empty.
            (Empty, [true, true, false, true], [false, true, false, true]),
            (
                Constant,
                [true, true, false, false],
                [true, true, false, false],
            ),
        ] {
            let mut d = Describe::default();
            let options = &[None, fill];
            let input = |i: &mut InputDecl, format| {
                !refused(
                    i.formats([format])
                        .fill_options(options, None)
                        .render("/p", &p),
                )
            };
            let taken = [
                input(d.input(In::<Video>::new("p")), video),
                input(d.input(In::<Data>::new("p")), data),
                input(d.input(In::<Audio>::new("p")), "audio/float32"),
                input(d.input(In::<Event>::new("p")), data),
            ];
            assert_eq!(taken, inputs, "{fill:?} on an input");
            let output = |o: &mut OutputDecl, format| {
                let o = o.domain(Domain::new("d")).format(format);
                !refused(o.fill_options(options, None).render("/p", &p, &[]))
            };
            let frame = Geometry::video(Expr::lit(1920), Expr::lit(1080));
            let taken = [
                output(d.output(Out::<Video>::new("p")).geometry(frame), video),
                output(d.output(Out::<Data>::new("p")), data),
                output(
                    d.output(Out::<Audio>::new("p"))
                        .geometry(Geometry::audio(Expr::lit(2))),
                    "audio/float32",
                ),
                output(d.output(Out::<Event>::new("p")).capacity(1, 8), data),
            ];
            assert_eq!(taken, outputs, "{fill:?} on an output");
        }
    }

    #[test]
    fn a_profile_renders_a_mode_key_only_where_it_tells_modes_apart() {
        assert_eq!(keys(Profile::singleton()), None);
        assert_eq!(keys(Profile::lockstep()), None);
        assert_eq!(
            keys(Profile::per_booking(Mode::Lockstep)),
            Some(json!({"keys": ["enabled"], "defaults": {"enabled": false}}))
        );
        assert_eq!(
            keys(Profile::lockstep().witness()),
            Some(json!({"keys": ["witness"], "defaults": {"witness": false}}))
        );
        assert_eq!(
            keys(Profile::per_booking(Mode::TwoPlusWitness)),
            Some(json!({"keys": ["enabled"], "defaults": {"enabled": false}}))
        );
        assert_eq!(
            keys(Profile::per_booking(Mode::Lockstep).witness()),
            Some(json!({
                "keys": ["enabled", "witness"],
                "defaults": {"enabled": false, "witness": false},
            }))
        );
    }

    #[test]
    fn mode_key_defaults_follow_the_default_mode() {
        let all = Profile::per_booking(Mode::Lockstep).witness();
        assert_eq!(
            keys(all.clone().default(Mode::TwoPlusWitness)).unwrap()["defaults"],
            json!({"enabled": true, "witness": true})
        );
        assert_eq!(
            keys(all.default(Mode::Lockstep)).unwrap()["defaults"],
            json!({"enabled": true, "witness": false})
        );
        let pair = Profile::lockstep().witness().default(Mode::TwoPlusWitness);
        assert_eq!(pair.default_mode(), Mode::TwoPlusWitness);
        assert_eq!(keys(pair).unwrap()["defaults"], json!({"witness": true}));
        let witnessed = Profile::per_booking(Mode::TwoPlusWitness).default(Mode::TwoPlusWitness);
        assert!(witnessed.check().is_ok());
        assert_eq!(
            keys(witnessed).unwrap()["defaults"],
            json!({"enabled": true})
        );
    }

    #[test]
    fn the_default_is_the_singleton_where_offered_else_the_first_mode() {
        assert_eq!(
            Profile::per_booking(Mode::Lockstep)
                .witness()
                .default_mode(),
            Mode::Singleton
        );
        assert_eq!(Profile::lockstep().witness().default_mode(), Mode::Lockstep);
        assert_eq!(
            Profile::per_booking(Mode::Lockstep)
                .witness()
                .persistent()
                .provisional()
                .render(),
            json!({
                "values": ["singleton", "lockstep"], "witness": true,
                "default": "singleton", "persistent": true, "provisional": true,
            })
        );
        assert_eq!(
            Profile::lockstep().render(),
            json!({"values": ["lockstep"], "witness": false, "default": "lockstep", "persistent": false})
        );
        let witnessed = Profile::per_booking(Mode::TwoPlusWitness);
        assert_eq!(witnessed.modes(), [Mode::Singleton, Mode::TwoPlusWitness]);
        assert!(witnessed.redundant());
        assert_eq!(
            witnessed.render(),
            json!({"values": ["singleton"], "witness": true, "default": "singleton", "persistent": false})
        );
    }

    #[test]
    fn a_profile_refuses_modes_it_cannot_offer() {
        for p in [
            Profile::singleton().witness(),
            Profile::per_booking(Mode::TwoPlusWitness).witness(),
            Profile::per_booking(Mode::TwoPlusWitness).default(Mode::Lockstep),
            Profile::per_booking(Mode::Singleton),
            Profile::per_booking(Mode::Lockstep).default(Mode::TwoPlusWitness),
            Profile::lockstep().default(Mode::Singleton),
            Profile::lockstep().witness().persistent(),
        ] {
            assert!(p.check().is_err(), "{p:?}");
        }
        assert!(Profile::singleton().persistent().check().is_ok());
    }

    fn replicas(d: &mut Describe) -> Result<Option<Value>, DescribeError> {
        d.render_profile().map(|(_, r)| r)
    }

    #[test]
    fn replicas_are_odd_within_three_to_seven_and_lockstep_only() {
        let mut d = Describe::default();
        d.profile(Profile::lockstep());
        assert_eq!(
            replicas(&mut d).unwrap(),
            Some(json!({"default": 3, "min": 3, "max": 7}))
        );
        for (default, range) in [(4, 3..=7), (3, 3..=6), (9, 3..=9), (7, 3..=5)] {
            d.replicas(default, range);
            assert!(replicas(&mut d).is_err());
        }
        d.replicas(5, 5..=5);
        assert_eq!(
            replicas(&mut d).unwrap(),
            Some(json!({"default": 5, "min": 5, "max": 5}))
        );
        let mut single = Describe::default();
        assert_eq!(replicas(&mut single).unwrap(), None);
        single.replicas(3, 3..=7);
        assert!(replicas(&mut single).is_err());
    }

    #[test]
    fn a_domain_defaults_its_execution_by_its_tick() {
        let mut d = Describe::default();
        let audio = d
            .domain(Domain::new("a"))
            .rate(Rate::lit(48_000, 1))
            .block(48);
        assert!(audio.render(Rational::new(48_000, 1), 48).is_err());
        audio.compute_us(1_000);
        assert_eq!(
            audio.render(Rational::new(48_000, 1), 48).unwrap(),
            json!({
                "rate": {"lit": [48000, 1]}, "block": 48, "execution": "hard-rt",
                "depth": 1, "computeUs": 1000, "paramsPool": {"maxBytes": 16777216},
            })
        );
        audio.block(480);
        assert_eq!(
            audio.render(Rational::new(48_000, 1), 480).unwrap()["execution"],
            "soft-rt-pull"
        );
        // 100100/1001 is 100 Hz, a 10 ms tick; one more numerator unit is
        // under 10 ms.
        for (numerator, execution) in [(100_100, "soft-rt-pull"), (100_101, "hard-rt")] {
            let rate = Rational::new(numerator, 1001);
            assert_eq!(audio.render(rate, 1).unwrap()["execution"], execution);
        }
        audio.params_pool_max_bytes(0);
        assert_eq!(
            audio.render(Rational::new(48_000, 1), 480).unwrap_err().at,
            "/components/0/domains/a/paramsPool/maxBytes"
        );
        audio.params_pool_max_bytes(1 << 20).depth(4);
        assert!(audio.render(Rational::new(48_000, 1), 480).is_err());
    }

    #[test]
    fn a_domain_needs_a_name() {
        let mut d = Describe::default();
        let domain = d
            .domain(Domain::new(""))
            .rate(Rate::lit(50, 1))
            .compute_us(1_000);
        let err = domain.render(Rational::new(50, 1), 1).unwrap_err();
        assert_eq!(err.at, "/components/0/domains/");
        assert_eq!(err.reason, "an empty name");
    }

    // Depth 3 is refused: above depth 1 a discrete tick computes within
    // tau - w at any depth, so a third tick in flight adds latency and
    // no compute.
    #[test]
    fn a_domain_at_depth_3_is_refused() {
        let render = |depth| {
            let mut d = Describe::default();
            let domain = d
                .domain(Domain::new("video"))
                .rate(Rate::lit(50, 1))
                .compute_us(1_000)
                .depth(depth);
            domain.render(Rational::new(50, 1), 1)
        };
        assert!(render(2).is_ok());
        let err = render(3).unwrap_err();
        assert_eq!(err.at, "/components/0/domains/video");
        assert_eq!(err.reason, "depth is 1 or 2");
    }

    /// A parameter set with `channels`, an integer of 1 to 16, and `gain`,
    /// one of -16 to 16.
    fn params() -> Type {
        let int = |name: &str, range| {
            Field::new(name, Type::int_in(crate::vocab::IntKind::I16, range))
                .with_default(json!(2))
                .with_change(Change::Breaking)
        };
        Type::Struct {
            fields: vec![int("channels", 1..=16), int("gain", -16..=16)],
        }
    }

    const SRC: In<Video> = In::new("src");
    const MICS: InFamily<Audio> = InFamily::new("mics", "^mic-[0-9]{2}$");
    const CHANNELS: Param<u16> = Param::new("channels");

    #[test]
    fn receivers_require_media_types_of_the_declared_kind() {
        let mut d = Describe::default();
        let input = d.input(SRC).nmos_receiver().formats(["audio/float32"]);
        assert!(input.render("/i", &params()).is_err());
        input.caps(Caps::video(["audio/float32"]));
        assert!(input.render("/i", &params()).is_err());
        input.caps_from_plan();
        assert!(input.render("/i", &params()).is_err());
    }

    #[test]
    fn groups_and_limits_are_checked_before_publication() {
        let mut d = Describe::default();
        let input = d.input(SRC).formats(["video/v210"]);
        assert!(input.group("mix:A").render("/i", &params()).is_err());
        assert!(
            input
                .group("mix")
                .role(" ")
                .render("/i", &params())
                .is_err()
        );
        input.role("Main").caps(Caps::video(["video/raw"]));
        assert!(input.render("/i", &params()).is_err());
        input.caps(Caps::video(["video/v210"]).frame(0, 720));
        assert!(input.render("/i", &params()).is_err());
        input.caps_from_plan();
        assert!(planned_caps(&d, &Plan::default().caps(SRC, Caps::video(["video/raw"]))).is_err());
    }

    #[test]
    fn inputs_render_their_defaults() {
        let p = params();
        let mut d = Describe::default();
        let input = d.input(SRC).formats(["video/v210"]);
        assert_eq!(
            input.render("/i", &p).unwrap(),
            json!({
                "name": "src", "kind": "video", "formats": ["video/v210"],
                "caps": {"formats": ["video/v210"]}, "offset": {"initial": 0}, "margin": "auto",
            })
        );
        input
            .caps(Caps::video(["video/v210"]).frame(1920, 1080))
            .margin(Margin::FloorMs(5))
            .offset(2)
            .fill_options(&[Fill::Black, Fill::None], Fill::Black)
            .nmos_receiver();
        let entry = input.render("/i", &p).unwrap();
        assert_eq!(
            entry["caps"]["frame"],
            json!({"width": 1920, "height": 1080})
        );
        assert_eq!(entry["margin"], json!({"floorMs": 5}));
        assert_eq!(
            entry["fill"],
            json!({"options": ["black", "none"], "default": "black"})
        );
        assert_eq!(entry["nmos"], "receiver");
        input.fill_options(&[Fill::Black, Fill::Black], Fill::Black);
        assert_eq!(input.render("/i", &p).unwrap_err().at, "/i/fill/options/1");
        input.fill(Fill::Black);
        for (caps, at) in [
            (Caps::audio(["video/v210"]), "/i/caps"),
            (Caps::video([]), "/i/caps/formats"),
            (Caps::video([""]), "/i/caps/formats/0"),
            (Caps::video(["video/v210"]).channels(2), "/i/caps/channels"),
        ] {
            input.caps(caps);
            assert_eq!(input.render("/i", &p).unwrap_err().at, at);
        }
        input.caps_from_plan().card(Card::range(1, 2));
        assert!(input.render("/i", &p).is_err(), "a card on a single port");

        let family = d.input(MICS).formats(["audio/float32"]);
        let entry = family.render("/i", &p).unwrap();
        assert_eq!(entry["namePattern"], "^mic-[0-9]{2}$");
        assert_eq!(entry["cardinality"], json!({"min": 1, "max": 1}));
        family.card(Card::param(CHANNELS));
        assert_eq!(
            family.render("/i", &p).unwrap()["cardinality"],
            json!({"min": 1, "max": {"param": "channels"}})
        );
        for (card, at) in [
            (
                Card::param(Param::<u16>::new("missing")),
                "/i/cardinality/max",
            ),
            (Card::param(Param::<i16>::new("gain")), "/i/cardinality/max"),
            (Card::range(3, 2), "/i/cardinality"),
            (Card::range(0, 0), "/i/cardinality/max"),
        ] {
            family.card(card);
            assert_eq!(family.render("/i", &p).unwrap_err().at, at);
        }
        family
            .card(Card::range(2, 8))
            .fill_options(&[Fill::Silence], Fill::Repeat);
        assert_eq!(family.render("/i", &p).unwrap_err().at, "/i/fill/default");
        assert!(d.input(SRC).render("/i", &p).is_err(), "no formats");
        assert_eq!(
            d.input(In::<Video>::new(""))
                .formats(["video/v210"])
                .render("/i", &p)
                .unwrap_err()
                .at,
            "/i/name"
        );
        assert_eq!(
            d.input(InFamily::<Audio>::new("mics", ""))
                .formats(["audio/float32"])
                .render("/i", &p)
                .unwrap_err()
                .at,
            "/i/namePattern"
        );
        assert_eq!(
            d.input(MICS)
                .formats(["audio/float32"])
                .caps(Caps::audio(["audio/float32"]).frame(1, 1))
                .render("/i", &p)
                .unwrap_err()
                .at,
            "/i/caps/frame"
        );
        assert_eq!(
            d.input(SRC).formats([""]).render("/i", &p).unwrap_err().at,
            "/i/formats/0"
        );
    }

    const PGM: Out<Video> = Out::new("pgm");
    const MIX: Out<Audio> = Out::new("mix");
    const TALLY: Out<Event> = Out::new("tally");
    const ANC: Out<Data> = Out::new("anc");
    const AUX: OutFamily<Video> = OutFamily::new("aux", "^aux-[0-9]$");
    const V: Domain = Domain::new("v");

    #[test]
    fn outputs_render_their_defaults_and_refuse_keys_of_other_kinds() {
        let p = params();
        let mut sources = Describe::default();
        sources
            .input(SRC)
            .formats(["video/v210"])
            .caps(Caps::video(["video/v210"]).frame(1920, 1080));
        sources
            .input(In::<Audio>::new("line"))
            .formats(["audio/float32"]);
        sources
            .input(In::<Video>::new("planned"))
            .formats(["video/v210"])
            .caps_from_plan();
        let inputs = sources.inputs;
        let mut d = Describe::default();
        let pgm = d.output(PGM).domain(V).format("video/v210");
        assert!(
            pgm.render("/o", &p, &inputs).is_err(),
            "video without geometry"
        );
        pgm.geometry(Geometry::video(Expr::lit(1920), Expr::lit(1080)).interlace(Interlace::Tff));
        assert_eq!(
            pgm.render("/o", &p, &inputs).unwrap(),
            json!({
                "name": "pgm", "kind": "video", "domain": "v", "format": "video/v210",
                "geometry": {
                    "width": 1920, "height": 1080, "interlace": "tff",
                    "colorspace": "BT709", "transfer": "SDR",
                },
            })
        );
        pgm.verify(Verify::Full);
        assert!(pgm.render("/o", &p, &inputs).is_err(), "verify without L3");
        pgm.identity(Identity::L2);
        assert!(pgm.render("/o", &p, &inputs).is_err(), "verify at L2");
        pgm.identity(Identity::L3);
        assert_eq!(pgm.render("/o", &p, &inputs).unwrap()["verify"], "full");
        pgm.geometry(
            Geometry::video(Expr::param(CHANNELS), Expr::lit(1080)).colorimetry("BT2020", "PQ"),
        );
        let entry = pgm.render("/o", &p, &inputs).unwrap();
        assert_eq!(
            (
                entry["geometry"]["width"].clone(),
                entry["geometry"]["colorspace"].clone()
            ),
            (json!({"param": "channels"}), json!("BT2020"))
        );
        pgm.geometry(Geometry::follow(SRC).provisional());
        let entry = pgm.render("/o", &p, &inputs).unwrap();
        assert_eq!(
            entry["geometry"],
            json!({"follow": "src", "provisional": true})
        );
        assert_eq!(
            (entry["verify"].clone(), entry["identity"].clone()),
            (json!("full"), json!("L3"))
        );
        let e = pgm
            .clone()
            .geometry(Geometry::follow(In::new("planned")))
            .render("/o", &p, &inputs)
            .unwrap_err();
        assert_eq!(e.at, "/o/geometry/follow");
        assert!(e.reason.contains("static frame cap"), "{e}");
        for (geometry, at) in [
            (Geometry::audio(Expr::lit(2)), "/o"),
            (Geometry::follow(In::new("missing")), "/o/geometry/follow"),
            (Geometry::follow(In::new("line")), "/o/geometry/follow"),
            (
                Geometry::follow(SRC).interlace(Interlace::Bff),
                "/o/geometry",
            ),
            (
                Geometry::video(Expr::lit(0), Expr::lit(1)),
                "/o/geometry/width",
            ),
            (
                Geometry::video(Expr::lit(1), Expr::param(Param::<i16>::new("gain"))),
                "/o/geometry/height",
            ),
            (
                Geometry::video(Expr::lit(1), Expr::lit(1)).colorimetry("", "SDR"),
                "/o/geometry/colorspace",
            ),
            (
                Geometry::video(Expr::lit(1), Expr::lit(1)).colorimetry("BT709", ""),
                "/o/geometry/transfer",
            ),
        ] {
            pgm.geometry(geometry);
            assert_eq!(pgm.render("/o", &p, &inputs).unwrap_err().at, at);
        }

        let mix = d.output(MIX).domain(V).format("audio/float32");
        mix.geometry(Geometry::audio(Expr::param(CHANNELS)));
        assert_eq!(
            mix.render("/o", &p, &inputs).unwrap()["geometry"],
            json!({"channels": {"param": "channels"}})
        );
        mix.geometry(Geometry::audio(Expr::lit(2)).colorimetry("BT709", "SDR"));
        assert_eq!(mix.render("/o", &p, &inputs).unwrap_err().at, "/o/geometry");
        mix.geometry(Geometry::audio(Expr::lit(2)))
            .verify(Verify::Full);
        assert!(mix.render("/o", &p, &inputs).is_err(), "verify on audio");

        let anc = d.output(ANC).domain(V).format("video/smpte291");
        assert_eq!(anc.render("/o", &p, &inputs).unwrap()["maxBytes"], 4096);
        anc.max_bytes(4097);
        assert!(anc.render("/o", &p, &inputs).is_err());
        anc.max_bytes(64).geometry(Geometry::audio(Expr::lit(1)));
        assert!(anc.render("/o", &p, &inputs).is_err(), "geometry on data");

        let tally = d.output(TALLY).domain(V).format("video/smpte291");
        assert!(
            tally.render("/o", &p, &inputs).is_err(),
            "event without capacity"
        );
        tally.capacity(8, 64);
        let entry = tally.render("/o", &p, &inputs).unwrap();
        assert_eq!(
            (entry["capacity"].clone(), entry["maxEventBytes"].clone()),
            (json!(8), json!(64))
        );
        // 8 + 64 x (2 + 61) = 4040 fits a grain, 8 + 64 x (2 + 62) = 4104
        // does not: the headers count.
        tally.capacity(64, 61);
        tally.render("/o", &p, &inputs).unwrap();
        let e = tally
            .capacity(64, 62)
            .render("/o", &p, &inputs)
            .unwrap_err();
        assert!(e.reason.contains("exceeds maxBytes"), "{e}");
        // 8 + 2 x (2 + 10) = 32 is the most a 32-byte grain holds.
        tally.capacity(2, 10).max_bytes(32);
        tally.render("/o", &p, &inputs).unwrap();
        assert!(tally.capacity(2, 11).render("/o", &p, &inputs).is_err());
        tally.max_bytes(DATA_GRAIN_BYTES);
        for capacity in [(0, 64), (8, 0)] {
            tally.capacity(capacity.0, capacity.1);
            assert!(tally.render("/o", &p, &inputs).is_err(), "{capacity:?}");
        }

        let aux = d
            .output(AUX)
            .domain(V)
            .format("video/v210")
            .geometry(Geometry::follow(SRC));
        assert_eq!(
            aux.render("/o", &p, &inputs).unwrap()["namePattern"],
            "^aux-[0-9]$"
        );
        aux.format("");
        assert_eq!(aux.render("/o", &p, &inputs).unwrap_err().at, "/o/format");
        assert_eq!(
            d.output(Out::<Video>::new(""))
                .render("/o", &p, &inputs)
                .unwrap_err()
                .at,
            "/o/name"
        );
        assert_eq!(
            d.output(OutFamily::<Video>::new("aux", ""))
                .domain(V)
                .format("video/v210")
                .geometry(Geometry::follow(SRC))
                .render("/o", &p, &inputs)
                .unwrap_err()
                .at,
            "/o/namePattern"
        );
        assert!(
            d.output(MIX).render("/o", &p, &inputs).is_err(),
            "no domain"
        );
    }

    #[test]
    fn a_port_name_is_declared_once_per_direction() {
        let mut d = Describe::default();
        d.input(SRC);
        d.output(Out::<Video>::new("src"));
        d.ports_once().unwrap();
        d.input(InFamily::<Video>::new("src", "^src-[0-9]$"));
        assert_eq!(
            d.ports_once().unwrap_err().at,
            "/components/0/inputs/1/name"
        );
        let mut d = Describe::default();
        d.output(PGM);
        d.output(PGM);
        assert_eq!(
            d.ports_once().unwrap_err().at,
            "/components/0/outputs/1/name"
        );
    }

    #[test]
    fn function_keys_render_their_defaults() {
        let d = Describe::default();
        assert_eq!(
            Value::Object(d.function_keys().unwrap()),
            json!({
                "nmos": {"is04": false, "is05": false, "is12": false},
                "auth": {"roles": ["viewer", "operator", "admin"]},
                "image": {"flavour": "base"},
                "platforms": {"values": ["linux/amd64", "linux/arm64"]},
                "secrets": [], "metrics": [], "logEvents": [], "telemetry": {}, "extensions": [],
            })
        );
    }

    // Workers render in declaration order, and a descriptor without any
    // keeps the key it had.
    #[test]
    fn nmos_workers_render_only_when_declared() {
        let mut d = Describe::default();
        d.nmos(Nmos::on());
        assert!(d.function_keys().unwrap()["nmos"].get("workers").is_none());
        d.nmos_worker("keyer").nmos_worker("fader");
        assert_eq!(
            d.function_keys().unwrap()["nmos"]["workers"],
            json!(["keyer", "fader"])
        );
    }

    #[test]
    fn function_keys_render_what_is_declared() {
        let mut d = Describe::default();
        d.nmos(Nmos::on())
            .roles(&[Role::Operator, Role::Admin])
            .secret("license", &["key"])
            .metric("frames_total", MetricKind::Counter)
            .series_budget(40)
            .log_event("jam", &["frames"])
            .targets(40, 200)
            .ui(Ui::dir("/srv/ui"), Some("default-src 'self'"))
            .platforms(&[Platform::LinuxArm64], "an arm64-only device stack")
            .cpu_baseline(Platform::LinuxAmd64, "x86-64-v4", "wide vectors")
            .extension(Extension::new("ext"))
            .extension(Extension::new("meter").not_content_affecting())
            .clock_guard_ms(2)
            .reference(PGM)
            .image_flavour("accelerator")
            .device(
                Device::new("example.com/accelerator", 1)
                    .memory_mib(512)
                    .backend(Backend::Accelerator {
                        kind: "gpu".into(),
                        arch: Arch::lit("a1"),
                    }),
            )
            .device(
                Device::new("example.com/fpga", 1).backend(Backend::Bitstream {
                    digest: "sha256:00".into(),
                }),
            );
        d.telemetry("level", TelemetryType::Array(Scalar::F32, 2))
            .max_hz(60);
        d.telemetry("peak", TelemetryType::Scalar(Scalar::I16));
        let keys = Value::Object(d.function_keys().unwrap());
        assert_eq!(keys["auth"], json!({"roles": ["operator", "admin"]}));
        assert_eq!(
            keys["secrets"],
            json!([{"name": "license", "keys": ["key"]}])
        );
        assert_eq!(
            keys["metrics"],
            json!([{"name": "frames_total", "kind": "counter"}])
        );
        assert_eq!(keys["seriesBudget"], 40);
        assert_eq!(
            keys["logEvents"],
            json!([{"name": "jam", "fields": ["frames"]}])
        );
        assert_eq!(keys["targets"], json!({"mediaMs": 40, "commandMs": 200}));
        assert_eq!(
            keys["ui"],
            json!({"bundle": "dir", "dir": "/srv/ui", "csp": "default-src 'self'"})
        );
        assert_eq!(
            keys["telemetry"],
            json!({
                "level": {"type": "f32[2]", "maxHz": 60},
                "peak": {"type": "i16", "maxHz": 25},
            })
        );
        assert_eq!(
            keys["platforms"],
            json!({"values": ["linux/arm64"], "reason": "an arm64-only device stack"})
        );
        assert_eq!(
            keys["cpuBaseline"],
            json!({"amd64": {"baseline": "x86-64-v4", "reason": "wide vectors"}})
        );
        assert_eq!(
            keys["extensions"],
            json!([
                {"name": "ext", "contentAffecting": true},
                {"name": "meter", "contentAffecting": false},
            ])
        );
        assert_eq!(keys["clock"], json!({"guardMs": 2}));
        assert_eq!(
            (keys["referenceEssence"].clone(), keys["image"].clone()),
            (json!("pgm"), json!({"flavour": "accelerator"}))
        );
        assert_eq!(
            d.devices(&no_params()).unwrap(),
            json!([
                {"resource": "example.com/accelerator", "count": 1, "memoryMib": 512,
                 "backend": {"accelerator": {"kind": "gpu", "arch": "a1"}}},
                {"resource": "example.com/fpga", "count": 1,
                 "backend": {"bitstream": {"digest": "sha256:00"}}},
            ])
        );
    }

    /// Each declaration the schema refuses, refused by the builder at the
    /// entry it would write.
    #[test]
    fn function_keys_refuse_what_the_schema_refuses() {
        type Declare = fn(&mut Describe);
        let cases: [(Declare, &str); 35] = [
            (
                |d| {
                    d.roles(&[]);
                },
                "/auth/roles",
            ),
            (
                |d| {
                    d.roles(&[Role::Admin, Role::Admin]);
                },
                "/auth/roles/1",
            ),
            (
                |d| {
                    d.image_flavour("");
                },
                "/image/flavour",
            ),
            (
                |d| {
                    d.platforms(&[], "none");
                },
                "/platforms/values",
            ),
            (
                |d| {
                    d.platforms(&[Platform::LinuxArm64, Platform::LinuxArm64], "one");
                },
                "/platforms/values/1",
            ),
            (
                |d| {
                    d.cpu_baseline(Platform::LinuxArm64, "", "r");
                },
                "/cpuBaseline/arm64/baseline",
            ),
            (
                |d| {
                    d.cpu_baseline(Platform::LinuxArm64, "armv9-a", " ");
                },
                "/cpuBaseline/arm64/reason",
            ),
            (
                |d| {
                    d.platforms(&[Platform::LinuxAmd64], "");
                },
                "/platforms/reason",
            ),
            (
                |d| {
                    d.platforms(&[Platform::LinuxAmd64, Platform::LinuxArm64], "both");
                },
                "/platforms/values",
            ),
            (
                |d| {
                    d.cpu_baseline(Platform::LinuxArm64, "a", "r");
                    d.cpu_baseline(Platform::LinuxArm64, "b", "r");
                },
                "/cpuBaseline/arm64",
            ),
            (
                |d| {
                    d.secret("", &["k"]);
                },
                "/secrets/0/name",
            ),
            (
                |d| {
                    d.secret("s", &[]);
                },
                "/secrets/0/keys",
            ),
            (
                |d| {
                    d.secret("s", &[""]);
                },
                "/secrets/0/keys/0",
            ),
            (
                |d| {
                    d.secret("s", &["k"]).secret("s", &["j"]);
                },
                "/secrets/1",
            ),
            (
                |d| {
                    d.metric("", MetricKind::Gauge);
                },
                "/metrics/0/name",
            ),
            (
                |d| {
                    d.metric("m", MetricKind::Gauge)
                        .metric("m", MetricKind::Counter);
                },
                "/metrics/1",
            ),
            (
                |d| {
                    d.metric("frames-total", MetricKind::Counter);
                },
                "/metrics/0/name",
            ),
            (
                |d| {
                    d.metric("Frames", MetricKind::Counter);
                },
                "/metrics/0/name",
            ),
            (
                |d| {
                    d.log_event("", &[]);
                },
                "/logEvents/0/name",
            ),
            (
                |d| {
                    d.log_event("e", &[""]);
                },
                "/logEvents/0/fields/0",
            ),
            (
                |d| {
                    d.log_event("e", &[]).log_event("e", &[]);
                },
                "/logEvents/1",
            ),
            (
                |d| {
                    d.log_event("wide", &["a", "b", "c", "d", "e", "f"]);
                },
                "/logEvents/0/fields",
            ),
            (
                |d| {
                    d.log_event("e", &["index"]);
                },
                "/logEvents/0/fields/0",
            ),
            (
                |d| {
                    d.log_event("e", &["a", "a"]);
                },
                "/logEvents/0/fields/1",
            ),
            (
                |d| {
                    d.log_event("Wrapped", &[]);
                },
                "/logEvents/0/name",
            ),
            (
                |d| {
                    d.metric("h", MetricKind::Histogram).series_budget(18);
                },
                "/metrics",
            ),
            (
                |d| {
                    for i in 0..27 {
                        d.metric(&format!("h{i}"), MetricKind::Histogram);
                    }
                },
                "/metrics",
            ),
            (
                |d| {
                    d.telemetry("", TelemetryType::Scalar(Scalar::F32));
                },
                "/telemetry/",
            ),
            (
                |d| {
                    d.telemetry("t", TelemetryType::Scalar(Scalar::F32));
                    d.telemetry("t", TelemetryType::Scalar(Scalar::F64));
                },
                "/telemetry/t",
            ),
            (
                |d| {
                    d.telemetry("t", TelemetryType::Array(Scalar::F32, 0));
                },
                "/telemetry/t/type",
            ),
            (
                |d| {
                    d.telemetry("t", TelemetryType::Scalar(Scalar::F32))
                        .max_hz(61);
                },
                "/telemetry/t/maxHz",
            ),
            (
                |d| {
                    d.extension(Extension::new(""));
                },
                "/extensions/0/name",
            ),
            (
                |d| {
                    d.extension(Extension::new("x"))
                        .extension(Extension::new("x"));
                },
                "/extensions/1",
            ),
            (
                |d| {
                    d.extension(Extension::new("x").version(""));
                },
                "/extensions/0/version",
            ),
            (
                |d| {
                    d.ui(Ui::dir(""), None);
                },
                "/ui/dir",
            ),
        ];
        for (declare, at) in cases {
            let mut d = Describe::default();
            declare(&mut d);
            assert_eq!(d.function_keys().unwrap_err().at, at);
        }
        let mut d = Describe::default();
        d.telemetry("t", TelemetryType::Scalar(Scalar::F32))
            .max_hz(0);
        assert_eq!(d.function_keys().unwrap_err().at, "/telemetry/t/maxHz");
        for (device, at) in [
            (Device::new("", 1), "/components/0/devices/0/resource"),
            (Device::new("r", 0), "/components/0/devices/0"),
            (Device::new("r", 1).memory_mib(0), "/components/0/devices/0"),
            (
                Device::new("r", 1).backend(Backend::Bitstream {
                    digest: String::new(),
                }),
                "/components/0/devices/0/backend/bitstream/digest",
            ),
            (
                Device::new("r", 1).backend(Backend::Accelerator {
                    kind: String::new(),
                    arch: Arch::lit("a1"),
                }),
                "/components/0/devices/0/backend/accelerator/kind",
            ),
            (
                Device::new("r", 1).backend(Backend::Accelerator {
                    kind: "gpu".into(),
                    arch: Arch::lit(""),
                }),
                "/components/0/devices/0/backend/accelerator/arch",
            ),
        ] {
            let mut d = Describe::default();
            d.device(device);
            assert_eq!(d.devices(&no_params()).unwrap_err().at, at);
        }
        for change in [Change::Roll, Change::Breaking, Change::Key] {
            let params = Type::Struct {
                fields: vec![
                    Field::new("gpu_arch", Type::String { max_len: 16 })
                        .with_default("a1".into())
                        .with_change(change),
                ],
            };
            let arch = Arch::param(Param::<String>::new("gpu_arch"));
            let rendered = arch.render("/arch", &params);
            assert_eq!(rendered.is_ok(), change == Change::Key, "{change:?}");
        }
        let mut d = Describe::default();
        d.device(Device::new("r", 1)).device(Device::new("r", 2));
        assert_eq!(
            d.devices(&no_params()).unwrap_err().at,
            "/components/0/devices/1"
        );
        d.state_max_bytes(0);
        assert_eq!(
            d.state_entry().unwrap_err().at,
            "/components/0/state/maxBytes"
        );
    }

    // An unbounded component declares its largest signal state, a
    // stateless one none; the entry records it beside the class.
    #[test]
    fn the_largest_signal_state_is_an_unbounded_components() {
        let at = "/components/0/state/signalMaxBytes";
        let mut d = Describe::default();
        assert!(d.state_entry().unwrap().get("signalMaxBytes").is_none());
        d.state_class(StateClass::Unbounded);
        assert_eq!(d.state_entry().unwrap_err().at, at);
        d.signal_state_max_bytes(0);
        assert_eq!(d.state_entry().unwrap_err().at, at);
        d.signal_state_max_bytes(4 << 20);
        assert_eq!(d.state_entry().unwrap()["signalMaxBytes"], 4 << 20);
        d.state_class(StateClass::Stateless);
        assert_eq!(d.state_entry().unwrap_err().at, at);
    }

    #[test]
    fn a_name_pattern_is_anchored_on_every_branch_and_compiles() {
        for ok in [
            "^mic-[0-9]{2}$",
            "^(?:mic|line)-[0-9]+$",
            "^(a|b)$",
            "^[[:alpha:]_-]+$",
        ] {
            pattern("/p", ok).unwrap();
        }
        for (bad, reason) in [
            ("mic-[0-9]+", "anchored"),
            ("^mic-[0-9]+", "anchored"),
            ("^a|b$", "anchored"),
            ("^(a$", "compile"),
            ("^[a-z&&[^x]]$", "class set operation"),
            ("^[a-z--x]$", "class set operation"),
            ("^[a-z~~x]$", "class set operation"),
            ("^[a[0-9]]$", "nested class"),
        ] {
            let e = pattern("/p", bad).unwrap_err();
            assert!(e.reason.contains(reason), "{bad}: {e}");
        }
    }
}
