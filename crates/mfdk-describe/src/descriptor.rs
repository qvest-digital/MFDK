//! The descriptor `mfdk-descriptor/v1` and the lock `mfdk-lock/v1` of a
//! [`Component`], and the check of the files committed beside its crate.
//!
//! ```mermaid
//! flowchart LR
//!   types["Config, Command, State"] --> desc["descriptor (JCS bytes)"]
//!   describe["describe(&mut Describe)"] --> desc
//!   desc -- sha256 --> lock["lock"]
//!   desc --> files["mfdk.descriptor.json, mfdk.lock.json"]
//!   lock --> files
//! ```

use crate::codec::escape_pointer;
use crate::declare::{AsValue, Commands, Rational, State, Vocabulary};
use crate::describe::{self, Component, Describe, DescribeError, Rate, StateClass};
use crate::jcs;
use crate::vocab::{Docs, Refs, Type, VocabError};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::fmt::Write;
use std::path::Path;

pub const FORMAT: &str = "mfdk-descriptor/v1";
pub const LOCK_FORMAT: &str = "mfdk-lock/v1";
pub const DESCRIPTOR_FILE: &str = "mfdk.descriptor.json";
pub const LOCK_FILE: &str = "mfdk.lock.json";

fn vocab(at: &str) -> impl Fn(VocabError) -> DescribeError + '_ {
    move |e| DescribeError::new(format!("{at}{}", e.at), e.to_string())
}

/// The descriptor of `F`, every default resolved, descriptions included.
pub fn descriptor<F: Component>() -> Result<Value, DescribeError> {
    let mut d = Describe::default();
    F::describe(&mut d);
    describe::name("/function/name", F::NAME)?;
    let mut types = Refs::new();

    let params = F::Config::ty();
    params.validate_parameters().map_err(vocab("/parameters"))?;
    let parameters = params
        .vocabulary_refs(Docs::Include, &mut types)
        .map_err(vocab("/parameters"))?["struct"]
        .take();

    // A field of the state is a member of `struct` in the state's type.
    let state_fields = "/components/0/state/type/struct";
    let state = F::State::ty();
    state.validate_state().map_err(vocab(state_fields))?;
    let state_struct = match &state {
        Type::Named { ty, .. } => ty,
        other => other,
    };
    let mut state_entry = d.state_entry()?;
    state_entry["type"] = state_struct
        .vocabulary_refs(Docs::Include, &mut types)
        .map_err(vocab(state_fields))?;
    let Some(version) = <F::State as State>::VERSION else {
        return Err(DescribeError::new(
            "/components/0/state",
            "the state type needs #[mfdk(version = N)]",
        ));
    };
    state_entry["version"] = version.into();
    default_state_decodes::<F::State>()?;

    let mut commands = Map::new();
    for command in F::Command::commands() {
        let at = format!("/components/0/commands/{}", escape_pointer(&command.name));
        if command.keys.is_empty() {
            return Err(DescribeError::new(
                format!("{at}/keys"),
                "a command names at least one key it writes",
            ));
        }
        let entry = command
            .entry(Docs::Include)
            .map_err(vocab(&format!("{at}/args")))?;
        commands.insert(command.name, entry);
    }

    let (profile, replicas) = d.render_profile()?;
    let mut domains = Map::new();
    let mut hard_rt = false;
    if d.domains.len() != 1 {
        return Err(DescribeError::new(
            "/components/0/domains",
            "a component has one clock domain",
        ));
    }
    for domain in &d.domains {
        let at = domain.at();
        let rate = rate_of(domain.rate.as_ref(), &params, &at)?;
        let (block, largest) = domain.block.bounds(&params, &format!("{at}/block"))?;
        let entry = domain.render(rate, block)?;
        hard_rt |= entry["execution"] == "hard-rt";
        if d.state_class == StateClass::Unbounded && entry["execution"] == "soft-rt-pull" {
            return Err(DescribeError::new(
                format!("{at}/execution"),
                "an unbounded component has no pull domain: a pull loop holds its signal \
                 state with no tick boundary to snapshot it at",
            ));
        }
        domains.insert(domain.name().to_owned(), entry);
        if d.state_class == StateClass::Unbounded && d.profile_decl().redundant() {
            let Some(Rate::Lit(rate)) = domain.rate else {
                return Err(DescribeError::new(
                    format!("{at}/rate"),
                    "a rate parameter has no fastest rate, so an unbounded component offering \
                     lockstep or 2 + W takes a literal rate",
                ));
            };
            half_tick(domain.compute_us.unwrap_or(0), largest, rate, &at)?;
        }
    }

    d.ports_once()?;
    let mut inputs = Vec::new();
    for (i, input) in d.inputs.iter().enumerate() {
        inputs.push(input.render(&format!("/components/0/inputs/{i}"), &params)?);
    }
    let mut outputs = Vec::new();
    for (i, output) in d.outputs.iter().enumerate() {
        let at = format!("/components/0/outputs/{i}");
        let entry = output.render(&at, &params, &d.inputs)?;
        if entry["kind"] == "audio" && entry["identity"] != "L3" && d.profile_decl().redundant() {
            return Err(DescribeError::new(
                format!("{at}/identity"),
                "an audio output of a profile offering lockstep or 2 + W is L3: its members \
                 are merged page by page",
            ));
        }
        if !domains.contains_key(entry["domain"].as_str().expect("a name")) {
            return Err(DescribeError::new(
                at,
                "the output's domain is not declared",
            ));
        }
        outputs.push(entry);
    }
    let roles = d.inputs.iter().any(|i| i.nmos) || d.outputs.iter().any(|o| o.nmos);
    if roles && !d.nmos.is04 {
        return Err(DescribeError::new(
            "/nmos",
            "a port has an NMOS role while IS-04 is off",
        ));
    }

    let mut component = json!({
        "name": F::NAME,
        "profile": profile,
        "rt": {"mode": if hard_rt { "capabilities" } else { "none" }, "require": "none", "strict": false},
        "state": state_entry,
        "domains": domains,
        "inputs": inputs,
        "outputs": outputs,
        "commands": commands,
        "devices": d.devices()?,
    });
    if let Some(replicas) = replicas {
        component["replicas"] = replicas;
    }
    let mut descriptor = d.function_keys()?;
    if let Some(reference) = descriptor.get("referenceEssence")
        && !component["outputs"]
            .as_array()
            .expect("a list")
            .iter()
            .any(|o| o["name"] == *reference)
    {
        return Err(DescribeError::new(
            "/referenceEssence",
            "the reference names no output",
        ));
    }
    descriptor.insert("format".to_owned(), FORMAT.into());
    descriptor.insert(
        "function".to_owned(),
        json!({"name": F::NAME, "computeVersion": F::COMPUTE_VERSION}),
    );
    descriptor.insert("parameters".to_owned(), parameters);
    descriptor.insert(
        "types".to_owned(),
        Value::Object(types.into_iter().collect()),
    );
    descriptor.insert("components".to_owned(), json!([component]));
    Ok(Value::Object(descriptor))
}

/// The rate a domain's default execution class is taken at: the literal,
/// or the default of the `Rational` parameter it names. `domain` is the
/// domain's entry.
fn rate_of(rate: Option<&Rate>, params: &Type, domain: &str) -> Result<Rational, DescribeError> {
    let at = format!("{domain}/rate");
    let rate = match rate {
        None => return Err(DescribeError::new(at, "a domain needs a rate")),
        Some(Rate::Lit(r)) => *r,
        Some(Rate::Param(name)) => {
            let Type::Struct { fields } = params else {
                unreachable!("validated parameters are a struct")
            };
            let field = fields
                .iter()
                .find(|f| f.name == *name && f.ty == Type::Rational)
                .ok_or_else(|| DescribeError::new(&at, "the rate names no Rational parameter"))?;
            let default = field.default.as_ref().expect("a validated parameter");
            Rational::from_value(default).map_err(|e| DescribeError::new(&at, e.to_string()))?
        }
    };
    if rate.numerator <= 0 || rate.denominator <= 0 {
        return Err(DescribeError::new(at, "a rate above zero"));
    }
    Ok(rate)
}

/// A joiner of an `unbounded` component replays at twice real time, so in
/// a redundant mode its mean compute per tick is at most half the tick.
/// Compute is declared at the largest accepted block and scales linearly
/// with the block, as the tick does, so `2 * computeUs * rate <= 1000000 *
/// largest` is the bound at every accepted block. `domain` is the domain's
/// entry.
fn half_tick(
    compute_us: u32,
    block: u64,
    rate: Rational,
    domain: &str,
) -> Result<(), DescribeError> {
    let lhs = 2 * i128::from(compute_us) * i128::from(rate.numerator);
    let rhs = 1_000_000 * i128::from(block) * i128::from(rate.denominator);
    if lhs > rhs {
        return Err(DescribeError::new(
            format!("{domain}/computeUs"),
            "an unbounded component offering lockstep or 2 + W computes within half a tick",
        ));
    }
    Ok(())
}

/// Decoding `{}` gives `Default::default()`, so a default the type cannot
/// hold, such as one written as an expression outside its range, fails
/// here rather than when a replica starts.
fn default_state_decodes<S: State + Default>() -> Result<(), DescribeError> {
    let at = "/components/0/state/type";
    let decoded = S::decode(b"{}").map_err(|e| DescribeError::new(at, e.to_string()))?;
    if decoded.to_value() != S::default().to_value() {
        return Err(DescribeError::new(
            at,
            "decoding {} differs from Default::default()",
        ));
    }
    Ok(())
}

/// `sha256:` and the lowercase hex digest of `bytes`.
pub fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold("sha256:".to_owned(), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// The lock of the descriptor whose bytes are `descriptor`.
pub fn lock(descriptor: &[u8]) -> Value {
    json!({"format": LOCK_FORMAT, "descriptor": sha256(descriptor)})
}

/// A lock that is not the lock of the descriptor it ships with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockMismatch;

impl std::fmt::Display for LockMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the lock is not the lock of the descriptor")
    }
}

impl std::error::Error for LockMismatch {}

/// Compares a lock's bytes with the lock of the descriptor's bytes.
pub fn check_lock(lock_bytes: &[u8], descriptor: &[u8]) -> Result<(), LockMismatch> {
    let expected = jcs::to_vec(&lock(descriptor)).expect("a lock holds no number");
    if lock_bytes == expected {
        Ok(())
    } else {
        Err(LockMismatch)
    }
}

/// The entries that differ between two descriptors, one line each: `+` an
/// entry only in `new`, `-` one only in `old`, `~` one in both that
/// differs. Objects are compared member by member, arrays of one length
/// item by item, everything else whole.
pub fn diff(old: &Value, new: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    diff_at(String::new(), old, new, &mut lines);
    lines
}

fn diff_at(at: String, old: &Value, new: &Value, lines: &mut Vec<String>) {
    match (old, new) {
        (Value::Object(o), Value::Object(n)) => {
            let names: std::collections::BTreeSet<&String> = o.keys().chain(n.keys()).collect();
            for name in names {
                let here = format!("{at}/{}", crate::codec::escape_pointer(name));
                match (o.get(name), n.get(name)) {
                    (Some(a), Some(b)) => diff_at(here, a, b, lines),
                    (Some(a), None) => lines.push(format!("- {here}: {a}")),
                    (None, Some(b)) => lines.push(format!("+ {here}: {b}")),
                    (None, None) => unreachable!("a name of either"),
                }
            }
        }
        (Value::Array(o), Value::Array(n)) if o.len() == n.len() => {
            for (i, (a, b)) in o.iter().zip(n).enumerate() {
                diff_at(format!("{at}/{i}"), a, b, lines);
            }
        }
        _ if old != new => lines.push(format!("~ {at}: {old} -> {new}")),
        _ => {}
    }
}

/// Checks `F`'s descriptor and lock against the files in `dir`, or with
/// `bless` writes them. `describe` runs twice and must declare the same.
pub fn check<F: Component>(dir: &Path, bless: bool) -> Result<(), String> {
    let first = descriptor::<F>().map_err(|e| e.to_string())?;
    let second = descriptor::<F>().map_err(|e| e.to_string())?;
    if first != second {
        return Err(format!(
            "describe declared differently on a second call:\n{}",
            diff(&first, &second).join("\n")
        ));
    }
    let bytes = jcs::to_vec(&first).map_err(|e| e.to_string())?;
    let lock = jcs::to_vec(&lock(&bytes)).expect("a lock holds no number");
    let (descriptor_path, lock_path) = (dir.join(DESCRIPTOR_FILE), dir.join(LOCK_FILE));
    if bless {
        std::fs::write(&descriptor_path, &bytes).map_err(|e| e.to_string())?;
        return std::fs::write(&lock_path, &lock).map_err(|e| e.to_string());
    }
    let hint = "MFDK_BLESS=1 cargo test rewrites the descriptor and the lock";
    let committed = std::fs::read(&descriptor_path)
        .map_err(|e| format!("{}: {e}; {hint}", descriptor_path.display()))?;
    if committed != bytes {
        let old = serde_json::from_slice(&committed).unwrap_or(Value::Null);
        return Err(format!(
            "{} is stale; {hint}:\n{}",
            descriptor_path.display(),
            diff(&old, &first).join("\n")
        ));
    }
    let committed =
        std::fs::read(&lock_path).map_err(|e| format!("{}: {e}; {hint}", lock_path.display()))?;
    if committed != lock {
        return Err(format!("{} is stale; {hint}", lock_path.display()));
    }
    Ok(())
}

/// The test `#[mfdk::function]` emits: [`check`] in the crate's directory,
/// blessing when `MFDK_BLESS` is `1`.
pub fn assert_current<F: Component>(dir: &str) {
    let bless = std::env::var_os("MFDK_BLESS").is_some_and(|v| v == "1");
    if let Err(e) = check::<F>(Path::new(dir), bless) {
        panic!("{e}");
    }
}
