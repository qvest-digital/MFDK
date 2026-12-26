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
use crate::declare::{self, AsValue, Commands, Rational, State, Vocabulary};
use crate::describe::Kind;
use crate::describe::{self, Component, Describe, DescribeError, Extension, Rate, StateClass};
use crate::jcs;
use crate::key::{self, ExtensionPin};
use crate::signal::{CORE_COPY_BYTES_PER_S, CORE_MAX_BYTES};
use crate::timing;
use crate::vocab::{Docs, Refs, Type, VocabError};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt::Write;
use std::ops::RangeInclusive;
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
    describe::name("/function/name", F::mfdk_name())?;
    let mut types = Refs::new();

    let params = F::Config::ty();
    params.validate_parameters().map_err(vocab("/parameters"))?;
    let parameters = params
        .vocabulary_refs(Docs::Include, &mut types)
        .map_err(vocab("/parameters"))?["struct"]
        .take();

    // A field of the state is a member of `struct` in the state's type.
    let state_entry = state_schema::<F>(&d, &mut types)?;
    let commands = command_schema::<F>()?;
    let (profile, replicas) = d.render_profile()?;
    let redundant = d.profile_decl().redundant();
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
        let unbounded = d.state_class == StateClass::Unbounded;
        let (rate, rates) = rates_of(domain.rate.as_ref(), &params, &at)?;
        let (block, blocks) = domain.block.bounds(&params, &format!("{at}/block"))?;
        let entry = domain.render(rate, block)?;
        hard_rt |= entry["execution"] == "hard-rt";
        if unbounded && entry["execution"] == "soft-rt-pull" {
            return Err(DescribeError::new(
                format!("{at}/execution"),
                "an unbounded component has no pull domain: a pull loop holds its signal \
                 state with no tick boundary to snapshot it at",
            ));
        }
        let admission = Admission {
            compute_us: domain.compute_us.expect("a rendered domain"),
            block_max: *blocks.end(),
            depth: domain.depth,
            discrete: d
                .outputs
                .iter()
                .any(|o| o.domain == Some(domain.name()) && o.kind != describe::Audio::NAME),
            half_tick: unbounded && redundant,
        };
        // The lane gates a domain without outputs as it gates video, so a
        // donor's copy there has the slack of a discrete domain.
        let outputs = d.outputs.iter().any(|o| o.domain == Some(domain.name()));
        let copying = Admission {
            discrete: admission.discrete || !outputs,
            ..admission
        };
        // A donor's tick thread copies the signal state: only a redundant
        // instance has a donor.
        let copied = d.signal_max_bytes.filter(|_| redundant);
        let signal_at = "/components/0/state/signalMaxBytes";
        if copied.is_some_and(|bytes| bytes > CORE_MAX_BYTES) {
            return Err(DescribeError::new(
                signal_at,
                "a profile offering lockstep or 2 + W declares at most 256 MiB of signal \
                 state, the largest core a donor sends",
            ));
        }
        for rate in &rates {
            for block in [*blocks.start(), *blocks.end()] {
                admission
                    .check(*rate, block)
                    .map_err(|(key, reason)| DescribeError::new(format!("{at}/{key}"), reason))?;
            }
            if let Some(bytes) = copied {
                for block in copying.copy_blocks(*rate, &blocks) {
                    copying
                        .check_copy(*rate, block, bytes)
                        .map_err(|reason| DescribeError::new(signal_at, reason))?;
                }
            }
        }
        domains.insert(domain.name().to_owned(), entry);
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
    if let Err(why) = check_workers(d.nmos, &d.nmos_workers) {
        return Err(DescribeError::new("/nmos/workers", why));
    }
    let roles = d.inputs.iter().any(|i| i.nmos) || d.outputs.iter().any(|o| o.nmos);
    if roles && !d.nmos.is04 {
        return Err(DescribeError::new(
            "/nmos",
            "a port has an NMOS role while IS-04 is off",
        ));
    }

    let mut component = json!({
        "name": F::mfdk_name(),
        "profile": profile,
        "rt": {
            "mode": if hard_rt { "capabilities" } else { "none" },
            "require": if d.rt_require_fifo { "fifo" } else { "none" },
            "strict": d.rt_strict,
        },
        "state": state_entry,
        "domains": domains,
        "inputs": inputs,
        "outputs": outputs,
        "commands": commands,
        "devices": d.devices(&params)?,
    });
    if let Some(replicas) = replicas {
        component["replicas"] = replicas;
    }
    describe::sizes_are_breaking(&component, &params)?;
    describe::sweep::<F>(&d, &params)?;
    describe::function_name(F::mfdk_name())?;
    let mut descriptor = d.function_keys()?;
    descriptor.insert("format".to_owned(), FORMAT.into());
    descriptor.insert(
        "function".to_owned(),
        json!({"name": F::mfdk_name(), "computeVersion": F::mfdk_compute_version()}),
    );
    descriptor.insert("parameters".to_owned(), parameters);
    descriptor.insert(
        "types".to_owned(),
        Value::Object(types.into_iter().collect()),
    );
    descriptor.insert("components".to_owned(), json!([component]));
    Ok(Value::Object(descriptor))
}

/// A domain's rates: the default its execution class is taken at, and
/// every rate an instance can run it at. A literal is both. A `Rational`
/// parameter gives its default and its allowed-rate set, and is refused
/// without the set, which the admission checks and the chart's ring sizes
/// are taken at. `domain` is the domain's entry.
fn rates_of(
    rate: Option<&Rate>,
    params: &Type,
    domain: &str,
) -> Result<(Rational, Vec<Rational>), DescribeError> {
    let at = format!("{domain}/rate");
    let read =
        |v: &Value| Rational::from_value(v).map_err(|e| DescribeError::new(&at, e.to_string()));
    let (default, rates) = match rate {
        None => return Err(DescribeError::new(at, "a domain needs a rate")),
        Some(Rate::Lit(r)) => (*r, vec![*r]),
        Some(Rate::Param(name)) => {
            let Type::Struct { fields } = params else {
                unreachable!("validated parameters are a struct")
            };
            let field = fields
                .iter()
                .find(|f| f.name == *name && f.ty == Type::Rational)
                .ok_or_else(|| DescribeError::new(&at, "the rate names no Rational parameter"))?;
            let default = read(field.default.as_ref().expect("a validated parameter"))?;
            let values = field.rates.as_ref().ok_or_else(|| {
                DescribeError::new(
                    &at,
                    "a rate parameter declares its allowed rates with rates, so that the \
                     output rings have a rate to be sized at",
                )
            })?;
            (default, values.iter().map(read).collect::<Result<_, _>>()?)
        }
    };
    if rates.iter().any(|r| r.numerator <= 0 || r.denominator <= 0) {
        return Err(DescribeError::new(at, "a rate above zero"));
    }
    Ok((default, rates))
}

/// The contact window w the admission checks take, in nanoseconds: the
/// longest a set starts with, before measurements raise it.
pub const CONTACT_WINDOW_NS: i128 = mfdk_time::WINDOW_NS as i128;
/// The longest hold D, in nanoseconds.
pub const MAX_HOLD_NS: i128 = mfdk_time::MAX_HOLD_NS as i128;

/// The admission checks of one clock domain. The build checks every rate an
/// instance can choose at the smallest and the largest block; the bounds
/// are linear in the block or the minimum of linear terms, so those two
/// blocks hold the extremes. The donor's copy is checked at
/// [`Admission::copy_blocks`] as well.
///
/// ```
/// use mfdk_describe::declare::Rational;
/// use mfdk_describe::descriptor::Admission;
///
/// // 48 kHz audio in blocks of up to 1024 samples, a 21.3 ms tick at
/// // 1024, replicated with a joiner replaying the log.
/// let mixer = Admission {
///     compute_us: 10_000,
///     block_max: 1024,
///     depth: 1,
///     discrete: false,
///     half_tick: true,
/// };
/// let rate = Rational::new(48_000, 1);
/// assert!(mixer.check(rate, 48).is_ok());
/// assert!(mixer.check(rate, 1024).is_ok());
/// // Above the 10 ms hold of a depth-1 audio domain.
/// let over = Admission { compute_us: 10_001, ..mixer };
/// assert_eq!(over.check(rate, 1024).unwrap_err().0, "computeUs");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Admission {
    /// The p99.99 compute per tick at `block_max`; a smaller block takes
    /// it scaled linearly.
    pub compute_us: u32,
    /// The largest block the function accepts.
    pub block_max: u64,
    pub depth: u8,
    /// The domain has a video, data or event output, whose grain is held
    /// whole rather than in an audio ring, and whose commit blocks at
    /// depth above 1.
    pub discrete: bool,
    /// The component is `unbounded` and offers lockstep or 2 + W, so a
    /// joiner replays at twice real time and a donor copies at depth 1.
    pub half_tick: bool,
}

impl Admission {
    /// Checks the domain at `rate` and the configured `block`; a refusal names
    /// the domain key it is about and why. The wake jitter J is measured
    /// where the function runs, so this check takes it as zero, as it does
    /// the staging copy; [`Admission::check_jitter`] takes a measured J.
    /// A discrete domain above depth 1 commits
    /// blocking: the commit of tick k returns at the latest at its
    /// withhold instant `due(k) + K + D + w`, and tick k + 1 is fenced by
    /// `due(k + 1) + K + D`, so tick k + 1 computes within tau - w at
    /// every depth above 1, and the time f from the end of the compute to
    /// the fence is taken at its bound w. An audio commit returns once the
    /// block is in the ring, so audio keeps K + D and C <= tau at every
    /// depth. An `unbounded` component offering lockstep or 2 + W is
    /// refused above depth 1: its donor copies once a tick has settled and
    /// before the next one computes, and above depth 1 a tick settles at
    /// the earliest at the next one's due. A product too large for 128 bits
    /// is refused at `rate`.
    pub fn check(&self, rate: Rational, block: u64) -> Result<(), (&'static str, String)> {
        self.check_jitter(rate, block, 0)
    }

    /// [`Admission::check`] with the wake jitter J measured where the
    /// function runs, `jitter_ns`, in the latency bound `C + J`.
    pub fn check_jitter(
        &self,
        rate: Rational,
        block: u64,
        jitter_ns: u64,
    ) -> Result<(), (&'static str, String)> {
        let (num, den) = (i128::from(rate.numerator), i128::from(rate.denominator));
        let (b, b_max, c_us) = (
            i128::from(block),
            i128::from(self.block_max),
            i128::from(self.compute_us),
        );
        let at = format!(
            "rate {}/{} and block {block}",
            rate.numerator, rate.denominator
        );
        let overflow = || {
            (
                "rate",
                format!("the admission arithmetic overflows at {at}"),
            )
        };
        let product = |factors: &[i128]| {
            factors
                .iter()
                .try_fold(1i128, |p, f| p.checked_mul(*f))
                .ok_or_else(overflow)
        };
        if num <= 0 || den <= 0 {
            return Err(("rate", format!("a rate above zero, at {at}")));
        }
        let tau_ns = product(&[b, 1_000_000_000, den])? / num;
        let w = CONTACT_WINDOW_NS;
        let short = self.discrete && tau_ns < 2 * w;
        // Depth 1 refuses the tick and the donor refuses depth 2, so neither
        // reason alone names a way out.
        if self.half_tick && short {
            return Err((
                "depth",
                format!(
                    "lockstep and 2 + W with signal state need a tick of {} ms or more, at {at}: \
                     offer the singleton alone or declare no signal state, at depth 2",
                    2 * w / 1_000_000
                ),
            ));
        }
        if self.half_tick && self.depth > 1 {
            return Err((
                "depth",
                "an unbounded component offering lockstep or 2 + W runs at depth 1: its \
                 donor copies once a tick settled and before the next one computes, and \
                 above depth 1 a tick settles at the earliest at the next one's due"
                    .to_owned(),
            ));
        }
        if self.depth == 1 && short {
            return Err((
                "depth",
                format!(
                    "depth 1 holds a grain in place, which needs a tick of {} ms or more, at {at}",
                    2 * w / 1_000_000
                ),
            ));
        }
        let compute_ns = i128::try_from(compute_at(self.compute_us, block, self.block_max))
            .map_err(|_| overflow())?;
        let blocking = self.discrete && self.depth > 1;
        let (bound, latency) = self.latency_bound(tau_ns).ok_or_else(overflow)?;
        if compute_ns
            .checked_add(i128::from(jitter_ns))
            .ok_or_else(overflow)?
            > bound
        {
            return Err((
                "computeUs",
                format!("compute exceeds the latency bound C + J <= {latency} at {at}"),
            ));
        }
        // C(B) + f <= tau and 2 C(B) <= tau, both sides multiplied by n
        // and B_max so that nothing rounds.
        let compute = product(&[c_us, b, 1000, num])?;
        let fence = product(&[if blocking { w } else { 0 }, b_max, num])?;
        let tick = product(&[b, 1_000_000_000, den, b_max])?;
        if compute.checked_add(fence).ok_or_else(overflow)? > tick {
            return Err((
                "computeUs",
                format!("compute exceeds the throughput bound C + f <= tau at {at}"),
            ));
        }
        if self.half_tick
            && !within_half_tick(self.compute_us, self.block_max, rate, block)
                .ok_or_else(overflow)?
        {
            return Err((
                "computeUs",
                format!(
                    "an unbounded component offering lockstep or 2 + W computes within half a \
                     tick, at {at}"
                ),
            ));
        }
        Ok(())
    }

    /// The latency bound b that compute and wake jitter keep within at a
    /// tick of `tau_ns`, and its name; `None` when it overflows.
    fn latency_bound(&self, tau_ns: i128) -> Option<(i128, &'static str)> {
        let w = CONTACT_WINDOW_NS;
        Some(match self.depth {
            1 if self.discrete => (MAX_HOLD_NS.min((tau_ns - w).max(0)), "K + D"),
            1 => (MAX_HOLD_NS, "K + D"),
            _ if self.discrete => (tau_ns - w, "tau - w"),
            k => (
                i128::from(k - 1).checked_mul(tau_ns)? + MAX_HOLD_NS,
                "K + D",
            ),
        })
    }

    /// Checks that a class-3 donor's copy of `bytes` of signal state on its
    /// tick thread, at [`CORE_COPY_BYTES_PER_S`], fits the tick's slack at
    /// `rate` and the configured `block`, so the tick after the copy keeps its
    /// latency bound b of [`Admission::check`]. The donor runs at depth 1,
    /// which [`Admission::check`] holds it to. It copies once tick k0 has
    /// settled, committed or withheld, and before tick k0 + 1 computes,
    /// which then computes from the end of the copy:
    ///
    /// - video and data, `s = tau - C - w`: tick k0 + 1 waits for k0 to
    ///   settle, at the latest at k0's withhold instant, w after its bound,
    ///   so the copy and k0 + 1's compute end by k0 + 1's bound;
    /// - audio, `s = min(tau, max(b, tau - w)) - C`: tick k0 + 1 computes
    ///   at its due whether k0 settled or not, so the copy runs only after
    ///   k0 settled by that due, or by its withhold instant, `b + w` after
    ///   its due, where that comes first. From the later of the two,
    ///   `max(b - C, tau - C - w)` keeps k0 + 1 within b, and tau - C has it
    ///   done by the due of k0 + 2: tau - C up to a tick of b, b - C up to
    ///   b + w, tau - C - w above it.
    ///
    /// The catch-up term `(1 + budget) tau - C` never binds: it exceeds
    /// tau - C, which bounds both. J is taken as zero, as [`Admission::check`] takes it. Between
    /// the smallest and the largest block, the audio slack is least where
    /// the tick is b + w long ([`Admission::copy_blocks`]). A refusal says
    /// why.
    ///
    /// ```
    /// use mfdk_describe::declare::Rational;
    /// use mfdk_describe::descriptor::Admission;
    ///
    /// // 48 kHz audio in 1 ms blocks at half a tick of compute: the slack
    /// // is 1 ms - 0.5 ms, which a copy of 1 MB fills.
    /// let audio = Admission {
    ///     compute_us: 500,
    ///     block_max: 48,
    ///     depth: 1,
    ///     discrete: false,
    ///     half_tick: true,
    /// };
    /// let rate = Rational::new(48_000, 1);
    /// assert!(audio.check_copy(rate, 48, 1_000_000).is_ok());
    /// assert!(audio.check_copy(rate, 48, 1_000_001).is_err());
    /// // 50/1 video at half a tick: 20 ms - 10 ms - 6 ms, 8 MB.
    /// let video = Admission {
    ///     compute_us: 10_000,
    ///     block_max: 1,
    ///     discrete: true,
    ///     ..audio
    /// };
    /// let rate = Rational::new(50, 1);
    /// assert!(video.check_copy(rate, 1, 8_000_000).is_ok());
    /// assert!(video.check_copy(rate, 1, 8_000_001).is_err());
    /// ```
    pub fn check_copy(&self, rate: Rational, block: u64, bytes: u64) -> Result<(), String> {
        let at = format!(
            "rate {}/{} and block {block}",
            rate.numerator, rate.denominator
        );
        let (num, den) = (i128::from(rate.numerator), i128::from(rate.denominator));
        if num <= 0 || den <= 0 {
            return Err(format!("a rate above zero, at {at}"));
        }
        let overflow = || format!("the admission arithmetic overflows at {at}");
        let tau_ns = i128::from(block)
            .checked_mul(1_000_000_000 * den)
            .ok_or_else(overflow)?
            / num;
        let compute_ns = i128::try_from(compute_at(self.compute_us, block, self.block_max))
            .map_err(|_| overflow())?;
        let w = CONTACT_WINDOW_NS;
        let slack = if self.discrete {
            tau_ns - compute_ns - w
        } else {
            let (bound, _) = self.latency_bound(tau_ns).ok_or_else(overflow)?;
            tau_ns.min(bound.max(tau_ns - w)) - compute_ns
        };
        let rate_copy = i128::from(CORE_COPY_BYTES_PER_S);
        let copy_ns = (i128::from(bytes) * 1_000_000_000 + rate_copy - 1) / rate_copy;
        if copy_ns > slack {
            return Err(format!(
                "a copy of {bytes} bytes of signal state at 2 GB/s takes {copy_ns} ns, more \
                 than the tick's slack of {slack} ns at {at}"
            ));
        }
        Ok(())
    }

    /// The blocks of `blocks` at which the slack of
    /// [`Admission::check_copy`] at `rate` is least: the smallest and the
    /// largest, and on an audio domain at depth 1 the last block whose tick
    /// is at most b + w long and the one after it, where the slack stops
    /// falling.
    ///
    /// ```
    /// use mfdk_describe::declare::Rational;
    /// use mfdk_describe::descriptor::Admission;
    ///
    /// // 16 ms at 48 kHz is 768 samples.
    /// let audio = Admission {
    ///     compute_us: 9_000,
    ///     block_max: 1024,
    ///     depth: 1,
    ///     discrete: false,
    ///     half_tick: true,
    /// };
    /// let rate = Rational::new(48_000, 1);
    /// assert_eq!(audio.copy_blocks(rate, &(512..=1024)), [512, 1024, 768, 769]);
    /// assert_eq!(audio.copy_blocks(rate, &(48..=480)), [48, 480]);
    /// ```
    pub fn copy_blocks(&self, rate: Rational, blocks: &RangeInclusive<u64>) -> Vec<u64> {
        let mut at = vec![*blocks.start(), *blocks.end()];
        let (num, den) = (i128::from(rate.numerator), i128::from(rate.denominator));
        if !self.discrete && self.depth == 1 && num > 0 && den > 0 {
            let edge = (MAX_HOLD_NS + CONTACT_WINDOW_NS) * num / (1_000_000_000 * den);
            at.extend(
                [edge, edge + 1]
                    .into_iter()
                    .filter_map(|b| u64::try_from(b).ok())
                    .filter(|b| blocks.contains(b)),
            );
        }
        at
    }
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

/// Whether C(B) <= tau / 2 at `rate` n/d and the configured `block` B, for a
/// domain declaring `compute_us` at its largest block `block_max`, both
/// sides multiplied by n and `block_max` so that nothing rounds:
/// `2 x compute_us x B x 1000 x n <= B x 10^9 x d x block_max`. `mfdk
/// check` and the runtime's start-time check both call it, so a refusal
/// at start cannot follow a green check. `None` when a product overflows
/// 128 bits or the rate is not above zero.
///
/// ```
/// use mfdk_describe::declare::Rational;
/// use mfdk_describe::descriptor::within_half_tick;
///
/// // 48 kHz in blocks of up to 48: at a configured block of 16, C(B) is
/// // 166 666.7 ns and the tick 333 333.3 ns, exactly twice it.
/// let rate = Rational::new(48_000, 1);
/// assert_eq!(within_half_tick(500, 48, rate, 16), Some(true));
/// assert_eq!(within_half_tick(501, 48, rate, 16), Some(false));
/// ```
pub fn within_half_tick(
    compute_us: u32,
    block_max: u64,
    rate: Rational,
    block: u64,
) -> Option<bool> {
    let (num, den) = (i128::from(rate.numerator), i128::from(rate.denominator));
    if num <= 0 || den <= 0 {
        return None;
    }
    let product = |factors: &[i128]| factors.iter().try_fold(1i128, |p, f| p.checked_mul(*f));
    let (b, b_max) = (i128::from(block), i128::from(block_max));
    let compute = product(&[2, i128::from(compute_us), b, 1000, num])?;
    Some(compute <= product(&[b, 1_000_000_000, den, b_max])?)
}

/// Why a component in lockstep or 2 + W is refused at depth 1, where a tick
/// computes within its hold: at `rate` and the configured `block` the
/// compute leaves less than [`mfdk_time::MIN_HOLD_NS`] of the hold the set
/// starts with, so its ticks are withheld as late, every one where it
/// leaves nothing. No raise helps: a longer window leaves no more hold. The
/// refusal names the largest `computeUs` that fits. `continuous` is an
/// audio domain. `None` where the compute fits, and above depth 1, where a
/// tick has K to compute in. `mfdk check` and the runtime's start-time check
/// both call it, on a domain [`Admission::check`] admits.
///
/// ```
/// use mfdk_describe::declare::Rational;
/// use mfdk_describe::descriptor::hold_refusal;
/// let video = |compute_us| hold_refusal(compute_us, 1, 1, false, Rational::new(50, 1), 1);
/// assert_eq!(video(7_750), None);
/// assert!(video(7_751).unwrap().ends_with("computeUs is at most 7750 there"));
/// ```
pub fn hold_refusal(
    compute_us: u32,
    block_max: u64,
    depth: u8,
    continuous: bool,
    rate: Rational,
    block: u64,
) -> Option<String> {
    if depth > 1 {
        return None;
    }
    let period = |n: i64| u128::from(n.unsigned_abs().max(1));
    let tau = (u128::from(block) * 1_000_000_000).saturating_mul(period(rate.denominator))
        / period(rate.numerator);
    let tau = u64::try_from(tau).unwrap_or(u64::MAX);
    let hold = mfdk_time::hold(tau, mfdk_time::starting_window(tau, continuous), continuous);
    let most = u128::from(hold.saturating_sub(mfdk_time::MIN_HOLD_NS));
    if compute_at(compute_us, block, block_max) <= most {
        return None;
    }
    let most_us = most * u128::from(block_max) / (1000 * u128::from(block.max(1)));
    Some(format!(
        "compute_exceeds_hold: {compute_us} us at block {block_max} leaves less than {} us of \
         the {} us hold at block {block} and rate {}/{} to decide a tick in; computeUs is at \
         most {most_us} there",
        mfdk_time::MIN_HOLD_NS / 1000,
        hold / 1000,
        rate.numerator,
        rate.denominator,
    ))
}

/// C(B): the compute per tick at block `block`, in nanoseconds rounded up,
/// of a domain declaring `compute_us` at its largest block `block_max`.
///
/// ```
/// use mfdk_describe::descriptor::compute_at;
/// assert_eq!(compute_at(10_000, 1024, 1024), 10_000_000);
/// assert_eq!(compute_at(10_000, 48, 1024), 468_750);
/// assert_eq!(compute_at(10_000, 100, 1024), 976_563);
/// ```
pub fn compute_at(compute_us: u32, block: u64, block_max: u64) -> u128 {
    (u128::from(compute_us) * 1000 * u128::from(block)).div_ceil(u128::from(block_max))
}

/// How the merged output of the declared output `out` chooses among its
/// members: the first complete copy where they are identical, else in
/// order. Audio pages are never merged by arrival.
pub fn preference(out: &Value) -> &'static str {
    match out["identity"] == "L3" && out["kind"] != "audio" {
        true => "FirstArrival",
        false => "Ordered",
    }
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

/// The JSON pointers of every entry of `descriptor` marked provisional: a
/// profile, a geometry or a parameter default a template or a tool chose
/// and nobody has decided yet. Only those entries carry the mark, so a
/// `provisional` member of a default value is none.
///
/// ```
/// use mfdk_describe::descriptor::provisional;
/// use serde_json::json;
///
/// let descriptor = json!({
///     "parameters": {
///         "channels": {"u16": {}, "default": 2, "change": "breaking", "provisional": true},
///     },
///     "components": [{"profile": {"default": "singleton"}, "outputs": []}],
/// });
/// assert_eq!(provisional(&descriptor), ["/parameters/channels"]);
/// ```
pub fn provisional(descriptor: &Value) -> Vec<String> {
    let marked = |entry: &Value| entry.get("provisional") == Some(&Value::Bool(true));
    let mut out = Vec::new();
    for (name, parameter) in descriptor["parameters"].as_object().into_iter().flatten() {
        if marked(parameter) {
            out.push(format!("/parameters/{}", escape_pointer(name)));
        }
    }
    let components = descriptor["components"].as_array().into_iter().flatten();
    for (c, component) in components.enumerate() {
        if marked(&component["profile"]) {
            out.push(format!("/components/{c}/profile"));
        }
        let outputs = component["outputs"].as_array().into_iter().flatten();
        for (o, output) in outputs.enumerate() {
            if marked(&output["geometry"]) {
                out.push(format!("/components/{c}/outputs/{o}/geometry"));
            }
        }
    }
    out
}

/// The lock of the descriptor whose bytes are `descriptor`: their digest,
/// each command's digest, the key components the descriptor fixes and,
/// when there are any, the extension `pins`. Bytes that are no JSON have
/// no lock.
pub fn lock(
    descriptor: &[u8],
    pins: &BTreeMap<String, ExtensionPin>,
) -> Result<Value, serde_json::Error> {
    let parsed: Value = serde_json::from_slice(descriptor)?;
    let mut lock = json!({
        "format": LOCK_FORMAT,
        "descriptor": sha256(descriptor),
        "commands": command_digests(&parsed),
        "key": key::key_components(&parsed),
    });
    if !pins.is_empty() {
        let pins: Map<String, Value> = pins
            .iter()
            .map(|(name, p)| {
                let pin = json!({"version": p.version, "digest": p.digest});
                (name.clone(), pin)
            })
            .collect();
        lock["extensions"] = pins.into();
    }
    Ok(lock)
}

/// Each command's digest by name, the `commands` of a descriptor's lock.
pub fn command_digests(descriptor: &Value) -> Value {
    let commands = descriptor["components"][0]["commands"].as_object();
    let digests: Map<String, Value> = commands
        .into_iter()
        .flatten()
        .map(|(name, entry)| (name.clone(), entry["digest"].clone()))
        .collect();
    Value::Object(digests)
}

/// The step of a function's commands from one release to the next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandStep {
    /// Each command of the earlier release that the later one changed or
    /// dropped, one line each. A new command is none.
    pub changes: Vec<String>,
    /// Whether the later version is a major version over the earlier: a
    /// higher major version, or below 1.0.0 a higher minor version.
    pub major: bool,
}

impl CommandStep {
    /// A command changed or dropped without a major version.
    pub fn refused(&self) -> bool {
        !self.changes.is_empty() && !self.major
    }
}

/// The step from the command digests `old`, by name as
/// [`command_digests`] gives them, at `old_version` to `new` at
/// `new_version`. `None` when a version is no `MAJOR.MINOR.PATCH`, with
/// an optional pre-release or build suffix.
///
/// ```
/// use mfdk_describe::descriptor::command_step;
/// use serde_json::json;
///
/// let old = json!({"hold": "sha256:1", "reset": "sha256:2"});
/// let new = json!({"hold": "sha256:9", "start": "sha256:3"});
/// let step = command_step(&old, "1.2.0", &new, "1.3.0").unwrap();
/// assert_eq!(step.changes, ["the command hold changed", "the command reset was removed"]);
/// assert!(step.refused());
/// assert!(!command_step(&old, "1.2.0", &new, "2.0.0").unwrap().refused());
/// // Below 1.0.0 a minor version is a major one, and a new command needs none.
/// assert!(!command_step(&old, "0.2.1", &new, "0.3.0-rc.1").unwrap().refused());
/// assert!(command_step(&old, "0.2.1", &new, "0.2.2").unwrap().refused());
/// let added = json!({"hold": "sha256:1", "reset": "sha256:2", "start": "sha256:3"});
/// assert!(!command_step(&old, "1.2.0", &added, "1.2.1").unwrap().refused());
/// assert_eq!(command_step(&old, "1.2", &new, "2.0.0"), None);
/// ```
pub fn command_step(
    old: &Value,
    old_version: &str,
    new: &Value,
    new_version: &str,
) -> Option<CommandStep> {
    let version = |v: &str| -> Option<(u64, u64)> {
        let core = v.split(['-', '+']).next()?;
        let parts: Vec<u64> = core
            .split('.')
            .map(|p| p.parse().ok())
            .collect::<Option<_>>()?;
        match parts[..] {
            [major, minor, _] => Some((major, minor)),
            _ => None,
        }
    };
    let (o, n) = (version(old_version)?, version(new_version)?);
    let mut changes = Vec::new();
    for (name, digest) in old.as_object().into_iter().flatten() {
        match new.get(name) {
            Some(d) if d == digest => {}
            Some(_) => changes.push(format!("the command {name} changed")),
            None => changes.push(format!("the command {name} was removed")),
        }
    }
    let major = n.0 > o.0 || (o.0 == 0 && n.0 == 0 && n.1 > o.1);
    Some(CommandStep { changes, major })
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

/// Compares a lock's bytes with the lock of the descriptor's bytes and the
/// extension pins the lock holds, and returns those pins.
pub fn check_lock(
    lock_bytes: &[u8],
    descriptor: &[u8],
) -> Result<BTreeMap<String, ExtensionPin>, LockMismatch> {
    let shipped: Value = serde_json::from_slice(lock_bytes).map_err(|_| LockMismatch)?;
    let mut pins = BTreeMap::new();
    for (name, pin) in shipped["extensions"].as_object().into_iter().flatten() {
        let version = pin["version"].as_str().filter(|v| !v.is_empty());
        let version = version.ok_or(LockMismatch)?;
        let digest = pin["digest"].as_str().map(str::to_owned);
        let pin = ExtensionPin {
            version: version.to_owned(),
            digest,
        };
        pins.insert(name.clone(), pin);
    }
    let lock = lock(descriptor, &pins).map_err(|_| LockMismatch)?;
    let expected = jcs::to_vec(&lock).expect("a lock holds no number");
    if lock_bytes == expected {
        Ok(pins)
    } else {
        Err(LockMismatch)
    }
}

/// The pin of each extension of `extensions` that declares a version: the
/// version and, for a Cargo package, the digest the `Cargo.lock` in `dir`
/// or the nearest directory above it records.
pub fn pins(
    extensions: &[Extension],
    dir: &Path,
) -> Result<BTreeMap<String, ExtensionPin>, String> {
    let mut pins = BTreeMap::new();
    let mut cargo_lock = None;
    for e in extensions {
        let Some(version) = e.version_of() else {
            continue;
        };
        let digest = match e.package_of() {
            None => None,
            Some(package) => {
                if cargo_lock.is_none() {
                    let path = dir
                        .ancestors()
                        .map(|d| d.join("Cargo.lock"))
                        .find(|p| p.is_file())
                        .ok_or_else(|| format!("no Cargo.lock in or above {}", dir.display()))?;
                    let text = std::fs::read_to_string(&path)
                        .map_err(|e| format!("{}: {e}", path.display()))?;
                    cargo_lock = Some(text);
                }
                let text = cargo_lock.as_deref().unwrap_or_default();
                locked_digest(text, package, version)
                    .ok_or_else(|| format!("Cargo.lock has no package {package} {version}"))?
            }
        };
        let pin = ExtensionPin {
            version: version.to_owned(),
            digest,
        };
        pins.insert(e.name().to_owned(), pin);
    }
    Ok(pins)
}

/// The digest `Cargo.lock`'s text records for `package` at `version`: the
/// checksum of a registry package, `sha256:<hex>`, the commit of a git
/// package, `git:<commit>`, `None` for a path package, and no answer when
/// the package is not in it.
fn locked_digest(cargo_lock: &str, package: &str, version: &str) -> Option<Option<String>> {
    cargo_lock.split("[[package]]").skip(1).find_map(|entry| {
        let field = |key: &str| {
            entry.lines().find_map(|l| {
                let value = l.strip_prefix(key)?.trim().strip_prefix("= \"")?;
                value.strip_suffix('"')
            })
        };
        (field("name ") == Some(package) && field("version ") == Some(version)).then(|| {
            let commit = field("source ")
                .and_then(|s| s.strip_prefix("git+")?.rsplit_once('#'))
                .map(|(_, commit)| format!("git:{commit}"));
            field("checksum ").map(|c| format!("sha256:{c}")).or(commit)
        })
    })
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
    let mut d = Describe::default();
    F::describe(&mut d);
    let pins = pins(d.extensions(), dir)?;
    let lock = lock(&bytes, &pins).expect("the descriptor's own bytes");
    let lock = jcs::to_vec(&lock).expect("a lock holds no number");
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
/// blessing when `MFDK_BLESS` is `1`. It prints [`press_to_commit`], a
/// finding that fails nothing.
pub fn assert_current<F: Component>(dir: &str) {
    let bless = std::env::var_os("MFDK_BLESS").is_some_and(|v| v == "1");
    if let Err(e) = check::<F>(Path::new(dir), bless) {
        panic!("{e}");
    }
    for line in press_to_commit::<F>().expect("a checked descriptor") {
        println!("{line}");
    }
}

/// The derived press-to-commit of `F`'s domain, if it has an output, at
/// every rate and at the smallest and the largest block an instance can
/// choose, a line each ([`timing::Latency`]).
pub fn press_to_commit<F: Component>() -> Result<Vec<String>, DescribeError> {
    let descriptor = descriptor::<F>()?;
    let mut d = Describe::default();
    F::describe(&mut d);
    let params = F::Config::ty();
    let mut lines = Vec::new();
    for domain in &d.domains {
        let mut outputs = (d.outputs.iter())
            .filter(|o| o.domain == Some(domain.name()))
            .peekable();
        if outputs.peek().is_none() {
            continue;
        }
        let discrete = outputs.any(|o| o.kind != describe::Audio::NAME);
        let at = domain.at();
        let (_, rates) = rates_of(domain.rate.as_ref(), &params, &at)?;
        let (_, blocks) = domain.block.bounds(&params, &format!("{at}/block"))?;
        let compute_us = domain.compute_us.expect("a rendered domain");
        let (least, largest) = blocks.into_inner();
        let mut ends = vec![least, largest];
        ends.dedup();
        let points = rates.iter().flat_map(|rate| {
            ends.iter().map(move |&block| {
                // At most the declared compute, which fits.
                (*rate, block, compute_at(compute_us, block, largest) as u64)
            })
        });
        lines.extend(timing::press_to_commit(
            &descriptor,
            domain.name(),
            discrete,
            points,
        ));
    }
    Ok(lines)
}

fn state_schema<F: Component>(d: &Describe, types: &mut Refs) -> Result<Value, DescribeError> {
    let state_fields = "/components/0/state/type/struct";
    let state = F::State::ty();
    state.validate_state().map_err(vocab(state_fields))?;
    let state_struct = match &state {
        Type::Named { ty, .. } => ty,
        other => other,
    };
    let mut state_entry = d.state_entry()?;
    if d.state_class == StateClass::Unbounded && !F::mfdk_snapshot() {
        return Err(DescribeError::new(
            "/components/0/state/class",
            "an unbounded component's type derives mfdk::Snapshot: a donor copies its \
             signal state to a joiner by it",
        ));
    }
    state_entry["type"] = state_struct
        .vocabulary_refs(Docs::Include, types)
        .map_err(vocab(state_fields))?;
    let Some(version) = <F::State as State>::mfdk_version() else {
        return Err(DescribeError::new(
            "/components/0/state",
            "the state type needs #[mfdk(version = N)]",
        ));
    };
    state_entry["version"] = version.into();
    default_state_decodes::<F::State>()?;

    Ok(state_entry)
}
fn command_schema<F: Component>() -> Result<Map<String, Value>, DescribeError> {
    let mut commands = Map::new();
    for command in F::Command::commands() {
        let at = format!("/components/0/commands/{}", escape_pointer(&command.name));
        let refuse =
            |part: &str, reason: &str| Err(DescribeError::new(format!("{at}{part}"), reason));
        if !declare::command_name(&command.name) {
            return refuse(
                "",
                "a command name is lower-case letters, digits and underscores, starting \
                 with a letter",
            );
        }
        if commands.contains_key(&command.name) {
            return refuse("", "the command is declared twice");
        }
        if command.keys.is_empty() {
            return refuse("/keys", "a command names at least one key it writes");
        }
        if let Some(i) = command
            .keys
            .iter()
            .position(|k| !declare::literal_pointer(k))
        {
            return refuse(
                &format!("/keys/{i}"),
                "a key is a literal JSON Pointer (RFC 6901) into the state, without \
                 placeholders",
            );
        }
        if command.timing.modes.is_empty() {
            return refuse("/timing/modes", "a command applies in at least one mode");
        }
        if !(1..=declare::MAX_AHEAD_MS).contains(&command.timing.max_ahead_ms) {
            return refuse(
                "/timing/maxAheadMs",
                "a command's bound ahead is at least 1 ms and at most 24 h, 86400000 ms",
            );
        }
        let mut entry = command
            .entry(Docs::Include)
            .map_err(vocab(&format!("{at}/args")))?;
        entry["digest"] = key::command_digest(&command)
            .map_err(vocab(&format!("{at}/args")))?
            .into();
        commands.insert(command.name, entry);
    }

    Ok(commands)
}

/// Why IS-12 workers of `roles` cannot be declared under `nmos`: each
/// role once, lower case letters, digits and `-`, and neither block's.
fn check_workers(nmos: crate::describe::Nmos, roles: &[String]) -> Result<(), &'static str> {
    let mut seen = std::collections::BTreeSet::new();
    for role in roles {
        if !nmos.is04 || !nmos.is12 {
            return Err("a worker is declared while IS-04 or IS-12 is off");
        }
        if !seen.insert(role.as_str()) {
            return Err("a worker's role is declared twice");
        }
        let lower = |c: char| c.is_ascii_lowercase();
        if ["receiver-monitors", "sender-monitors"].contains(&role.as_str())
            || !role.starts_with(lower)
            || !role
                .chars()
                .all(|c| lower(c) || c.is_ascii_digit() || c == '-')
        {
            return Err("a worker's role is lower case letters, digits and '-', and no block's");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin(version: &str, digest: Option<&str>) -> ExtensionPin {
        ExtensionPin {
            version: version.into(),
            digest: digest.map(str::to_owned),
        }
    }

    // A worker needs IS-12, and its role names one object of the root
    // block.
    #[test]
    fn a_worker_role_is_unique_and_needs_is12() {
        use crate::describe::Nmos;
        let roles = |r: &[&str]| r.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            check_workers(Nmos::on(), &roles(&["keyer", "fader-2"])),
            Ok(())
        );
        let off = Nmos {
            is12: false,
            ..Nmos::on()
        };
        assert!(
            check_workers(off, &roles(&["keyer"]))
                .unwrap_err()
                .contains("is off")
        );
        assert_eq!(check_workers(off, &[]), Ok(()));
        for bad in [
            &["keyer", "keyer"][..],
            &["sender-monitors"],
            &["Keyer"],
            &["2nd"],
            &[""],
        ] {
            assert!(check_workers(Nmos::on(), &roles(bad)).is_err(), "{bad:?}");
        }
    }

    // The lock carries the pins, and the check hands back exactly the
    // pins of a lock whose other members match the descriptor; a lock
    // without pins has no extensions member, as before.
    #[test]
    fn a_lock_round_trips_its_extension_pins() {
        let bytes = br#"{"function":{"computeVersion":1},"extensions":[{"name":"dsp"}]}"#;
        let pins = BTreeMap::from([
            ("dsp".to_owned(), pin("1.2.0", Some("sha256:ab"))),
            ("probe".to_owned(), pin("3", None)),
        ]);
        let locked = jcs::to_vec(&lock(bytes, &pins).unwrap()).unwrap();
        assert_eq!(check_lock(&locked, bytes), Ok(pins));
        let bare = lock(bytes, &BTreeMap::new()).unwrap();
        assert!(bare.get("extensions").is_none());
        let bare = jcs::to_vec(&bare).unwrap();
        assert_eq!(check_lock(&bare, bytes), Ok(BTreeMap::new()));
        let other = br#"{"function":{"computeVersion":2},"extensions":[{"name":"dsp"}]}"#;
        assert_eq!(check_lock(&locked, other), Err(LockMismatch));
        let empty = BTreeMap::from([("dsp".to_owned(), pin("", None))]);
        let empty = jcs::to_vec(&lock(bytes, &empty).unwrap()).unwrap();
        assert_eq!(check_lock(&empty, bytes), Err(LockMismatch));
    }

    // A pin takes the declared version and, for a Cargo package, the
    // digest Cargo.lock records: a registry package's checksum, a git
    // package's commit, so two commits at one version pin apart, and for a
    // path package none. An extension without a version has no pin, and a
    // package Cargo.lock does not hold is an error.
    #[test]
    fn pins_come_from_the_declaration_and_cargo_lock() {
        let dir = std::env::temp_dir().join(format!("mfdk-pins-{}", std::process::id()));
        let crate_dir = dir.join("function");
        std::fs::create_dir_all(&crate_dir).unwrap();
        let cargo_lock = "version = 4\n\n\
            [[package]]\nname = \"dsp\"\nversion = \"1.2.0\"\n\
            source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
            checksum = \"ab12\"\n\n\
            [[package]]\nname = \"probe\"\nversion = \"0.1.0\"\n\n\
            [[package]]\nname = \"tap\"\nversion = \"0.2.0\"\n\
            source = \"git+https://example.com/tap?rev=c0ffee#c0ffee11\"\n";
        std::fs::write(dir.join("Cargo.lock"), cargo_lock).unwrap();
        let extensions = [
            Extension::new("dsp").package("dsp", "1.2.0"),
            Extension::new("probe").package("probe", "0.1.0"),
            Extension::new("tap").package("tap", "0.2.0"),
            Extension::new("c").version("3"),
            Extension::new("bare"),
        ];
        let want = BTreeMap::from([
            ("dsp".to_owned(), pin("1.2.0", Some("sha256:ab12"))),
            ("probe".to_owned(), pin("0.1.0", None)),
            ("tap".to_owned(), pin("0.2.0", Some("git:c0ffee11"))),
            ("c".to_owned(), pin("3", None)),
        ]);
        assert_eq!(pins(&extensions, &crate_dir), Ok(want));
        let moved = cargo_lock.replace("#c0ffee11", "#c0ffee22");
        std::fs::write(dir.join("Cargo.lock"), moved).unwrap();
        let tap = pins(&extensions[2..3], &crate_dir).unwrap();
        assert_eq!(tap["tap"], pin("0.2.0", Some("git:c0ffee22")));
        let missing = [Extension::new("dsp").package("dsp", "2.0.0")];
        assert_eq!(
            pins(&missing, &crate_dir),
            Err("Cargo.lock has no package dsp 2.0.0".into())
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn admission_holds_each_bound_at_its_edge() {
        let r = |n, d| Rational {
            numerator: n,
            denominator: d,
        };
        let a = |compute_us, depth, discrete, half_tick| Admission {
            compute_us,
            block_max: 1,
            depth,
            discrete,
            half_tick,
        };
        // 48 kHz audio at a literal block of 48 samples, a 1 ms tick.
        let block_48 = |compute_us| Admission {
            block_max: 48,
            ..a(compute_us, 1, false, false)
        };
        // 48 kHz audio in blocks of 256 samples, a 5.33 ms tick.
        let block_256 = |compute_us, depth| Admission {
            block_max: 256,
            ..a(compute_us, depth, false, false)
        };
        // A blocking commit leaves a discrete domain tau - w above depth 1:
        // 40 ms - 6 ms at 25/1 and 20 ms - 6 ms at 50/1, at depth 2. A
        // discrete hold is 10 ms at 60000/1001 and 12.5 ms - 6 ms = 6.5 ms
        // at 80/1. Audio holds 10 ms. A tick of 2w is 250/3. Half a tick
        // at 100/1 is 5 ms, below the 10 ms audio holds. An unbounded
        // component offering lockstep or 2 + W runs at depth 1 only.
        // Audio at depth 2 and block 256 allows 5.33 ms + 10 ms of
        // latency, but its tick bounds the compute at 5.33 ms.
        let (latency, blocked, throughput, half, held, deep, short) = (
            Err(("computeUs", "latency bound C + J <= K + D")),
            Err(("computeUs", "latency bound C + J <= tau - w")),
            Err(("computeUs", "throughput")),
            Err(("computeUs", "half a tick")),
            Err(("depth", "holds a grain")),
            Err(("depth", "runs at depth 1")),
            Err(("depth", "or declare no signal state, at depth 2")),
        );
        for (admission, rate, expected) in [
            (a(34_000, 2, true, false), r(25, 1), Ok(())),
            (a(34_001, 2, true, false), r(25, 1), blocked),
            (a(10_000, 1, true, false), r(60000, 1001), Ok(())),
            (a(10_001, 1, true, false), r(60000, 1001), latency),
            (a(6_500, 1, true, false), r(80, 1), Ok(())),
            (a(6_501, 1, true, false), r(80, 1), latency),
            (a(10_000, 1, false, false), r(50, 1), Ok(())),
            (a(10_001, 1, false, false), r(50, 1), latency),
            (a(1, 1, true, false), r(250, 3), Ok(())),
            (a(1, 1, true, false), r(84, 1), held),
            (a(1, 1, false, false), r(84, 1), Ok(())),
            (a(1, 2, true, false), r(84, 1), Ok(())),
            (a(5_000, 1, false, true), r(100, 1), Ok(())),
            (a(5_001, 1, false, true), r(100, 1), half),
            (a(1, 2, false, true), r(50, 1), deep),
            (a(1, 2, true, true), r(50, 1), deep),
            (a(1, 1, true, true), r(250, 3), Ok(())),
            (a(1, 1, true, true), r(84, 1), short),
            (a(1, 2, true, true), r(84, 1), short),
            (a(20_000, 2, false, false), r(50, 1), Ok(())),
            (a(20_001, 2, false, false), r(50, 1), throughput),
            (block_48(1_000), r(48_000, 1), Ok(())),
            (block_48(1_001), r(48_000, 1), throughput),
            (a(14_000, 2, true, false), r(50, 1), Ok(())),
            (a(14_001, 2, true, false), r(50, 1), blocked),
            (block_256(5_333, 2), r(48_000, 1), Ok(())),
            (block_256(5_334, 2), r(48_000, 1), throughput),
            (block_256(15_333, 2), r(48_000, 1), throughput),
            (block_256(15_334, 2), r(48_000, 1), latency),
        ] {
            let got = admission.check(rate, admission.block_max);
            match (&got, expected) {
                (Ok(()), Ok(())) => {}
                (Err((at, reason)), Err((key, word))) if *at == key && reason.contains(word) => {}
                _ => panic!("{admission:?} at {rate:?}: {got:?}, expected {expected:?}"),
            }
        }
    }

    // The compute may leave 2.25 ms of the hold a set starts with, and no
    // less: 10 ms at 25, 50 and 59.94 ticks a second, 6.5 ms at 80. Audio
    // holds 10 ms at any block, and takes the compute scaled to it. Above
    // depth 1 a tick has more than its hold to compute in.
    #[test]
    fn a_redundant_compute_leaves_the_least_hold() {
        let refused = |us, max, depth, audio, rate: (i64, i64), block| {
            hold_refusal(us, max, depth, audio, Rational::new(rate.0, rate.1), block)
        };
        let khz48 = (48_000, 1);
        for (audio, rate, max, block, most) in [
            (false, (25, 1), 1, 1, 7_750),
            (false, (50, 1), 1, 1, 7_750),
            (false, (60_000, 1_001), 1, 1, 7_750),
            (false, (80, 1), 1, 1, 4_250),
            (true, khz48, 48, 48, 7_750),
            (true, khz48, 960, 960, 7_750),
            (true, khz48, 960, 480, 15_500),
        ] {
            assert_eq!(refused(most, max, 1, audio, rate, block), None);
            let why = refused(most + 1, max, 1, audio, rate, block).unwrap();
            assert!(why.starts_with("compute_exceeds_hold: "), "{why}");
            assert!(why.ends_with(&format!("at most {most} there")), "{why}");
            assert_eq!(refused(most + 1, max, 2, audio, rate, block), None);
        }
    }

    // The measured wake jitter takes its share of the latency bound: 10 ms
    // of audio hold, 9.8 ms of compute, 0.2 ms of jitter fit; 0.2 ms
    // more does not.
    #[test]
    fn a_measured_wake_jitter_counts_against_the_latency_bound() {
        let rate = Rational {
            numerator: 50,
            denominator: 1,
        };
        let audio = Admission {
            compute_us: 9_800,
            block_max: 1,
            depth: 1,
            discrete: false,
            half_tick: false,
        };
        assert!(audio.check(rate, 1).is_ok());
        assert!(audio.check_jitter(rate, 1, 200_000).is_ok());
        let err = audio.check_jitter(rate, 1, 200_001).unwrap_err();
        assert_eq!(err.0, "computeUs");
        assert!(err.1.contains("C + J <= K + D"), "{}", err.1);
    }

    #[test]
    fn admission_refuses_a_product_beyond_128_bits() {
        let large = (1 << 53) - 1;
        let admission = Admission {
            compute_us: 1,
            block_max: large as u64,
            depth: 2,
            discrete: false,
            half_tick: false,
        };
        let (at, reason) = admission
            .check(Rational::new(1, large), large as u64)
            .unwrap_err();
        assert_eq!(at, "rate");
        assert!(reason.contains("overflows"), "{reason}");
    }

    // The slack of each kind of tick, at its edge in bytes copied at
    // 2 GB/s, one byte per half ns, on domains `check` admits. Video and
    // data: the next tick's bound past the withhold instant of the tick
    // copied after, tau - C - w. Audio: tau - C up to a tick of b, b - C
    // up to b + w, and tau - C - w above it.
    #[test]
    fn the_donors_copy_fits_the_ticks_slack_at_its_edge() {
        let a = |compute_us, block_max, discrete| Admission {
            compute_us,
            block_max,
            depth: 1,
            discrete,
            half_tick: true,
        };
        let audio = Rational::new(48_000, 1);
        // 1 ms blocks at half a tick: 1 ms - 0.5 ms.
        // 512-sample blocks at 5 ms: 10 ms - 5 ms, not 10.67 ms - 5 ms.
        // 1024-sample blocks at 5 ms: 21.33 ms - 5 ms - 6 ms, not 10 ms - 5 ms.
        // 50/1 at half a tick: 20 ms - 10 ms - 6 ms.
        // 25/1 at 1 ms of compute: 40 ms - 1 ms - 6 ms.
        // 60000/1001 at half a tick: 16_683_333 - 8_341_000 - 6_000_000 ns.
        for (admission, rate, block, edge) in [
            (a(500, 48, false), audio, 48, 1_000_000),
            (a(5_000, 512, false), audio, 512, 10_000_000),
            (a(5_000, 1024, false), audio, 1024, 20_666_666),
            (a(10_000, 1, true), Rational::new(50, 1), 1, 8_000_000),
            (a(1_000, 1, true), Rational::new(25, 1), 1, 66_000_000),
            (a(8_341, 1, true), Rational::new(60_000, 1001), 1, 4_684_666),
        ] {
            assert_eq!(admission.check(rate, block), Ok(()), "{admission:?}");
            assert!(admission.check_copy(rate, block, edge).is_ok(), "{edge}");
            let over = admission.check_copy(rate, block, edge + 1).unwrap_err();
            assert!(over.contains("more than the tick's slack"), "{over}");
        }
        let zero = a(500, 48, false).check_copy(Rational::new(0, 1), 48, 1);
        assert!(zero.unwrap_err().contains("above zero"));
    }

    // Audio in blocks of 512 to 1024 samples, 9 ms of compute at 1024: the
    // copy's slack falls to 3_250_000 ns at 768 samples, a 16 ms tick,
    // below its 5.5 ms at 512 and its 6.33 ms at 1024, so the two extremes
    // alone admit a copy that makes the tick after it late at 768.
    #[test]
    fn the_audio_copy_is_checked_where_its_slack_is_least() {
        let audio = Admission {
            compute_us: 9_000,
            block_max: 1024,
            depth: 1,
            discrete: false,
            half_tick: true,
        };
        let rate = Rational::new(48_000, 1);
        let blocks = audio.copy_blocks(rate, &(512..=1024));
        assert_eq!(blocks, [512, 1024, 768, 769]);
        for block in blocks {
            assert_eq!(audio.check(rate, block), Ok(()), "{block}");
        }
        for block in [512, 769, 1024] {
            assert!(audio.check_copy(rate, block, 6_500_001).is_ok(), "{block}");
        }
        assert!(audio.check_copy(rate, 768, 6_500_000).is_ok());
        assert!(audio.check_copy(rate, 768, 6_500_001).is_err());
        let video = Admission {
            discrete: true,
            ..audio
        };
        assert_eq!(video.copy_blocks(rate, &(512..=1024)), [512, 1024]);
    }
}
