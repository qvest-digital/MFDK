//! The reducer: how a committed command changes a function's state.
//!
//! A function's [`Component::reduce`] takes one command at its apply
//! point; [`Component::derive`] turns the state into the parameters each
//! tick reads. Both are the function's own. [`apply`] runs `reduce` the
//! same way on every replica, so every replica records the same result.
//!
//! ```text
//! state --clone--> scratch --reduce--> Ok:  scratch == state ? unchanged : applied
//!                                      Err: failed(code), state kept
//! applied, not a value of the state type -> failed(state_invalid), state kept
//! applied, encoded above the bound       -> failed(state_too_large), state kept
//! ```

use mfdk_time::{IndexMath, Rate};

use crate::codec::{Error, ErrorKind};
use crate::declare::Vocabulary;
use crate::describe::{Component, Domain};

/// A command the reducer refuses, with its code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reject {
    code: &'static str,
}

impl Reject {
    pub const fn new(code: &'static str) -> Reject {
        Reject { code }
    }

    pub const fn code(&self) -> &'static str {
        self.code
    }
}

/// What `reduce` gets besides the state and the command: the only source
/// of time it has. It reads no clock.
pub struct ApplyCtx<'a, C> {
    config: &'a C,
    apply_at: u64,
    requested_at: Option<u64>,
    rates: &'a [(Domain, Rate)],
    math: &'a dyn IndexMath,
}

impl<'a, C> ApplyCtx<'a, C> {
    /// The context of a command applying at `apply_at` that asked for
    /// `requested_at`, TAI ns, under `config`, with the rate of each of the
    /// function's domains and the index math to convert with.
    pub fn new(
        config: &'a C,
        apply_at: u64,
        requested_at: Option<u64>,
        rates: &'a [(Domain, Rate)],
        math: &'a dyn IndexMath,
    ) -> Self {
        ApplyCtx {
            config,
            apply_at,
            requested_at,
            rates,
            math,
        }
    }

    /// This replica's configuration.
    pub fn config(&self) -> &C {
        self.config
    }

    /// The instant the command takes effect, TAI ns.
    pub fn apply_at(&self) -> u64 {
        self.apply_at
    }

    /// The instant the command asked for, TAI ns; earlier than
    /// [`ApplyCtx::apply_at`] when it came late, `None` when it asked for
    /// the earliest.
    pub fn requested_at(&self) -> Option<u64> {
        self.requested_at
    }

    fn rate(&self, d: Domain) -> Rate {
        let found = self.rates.iter().find(|(domain, _)| *domain == d);
        found.expect("a domain the function declares").1
    }

    /// The first grain of domain `d` at or after the apply point: the
    /// first the command affects.
    pub fn index(&self, d: Domain) -> u64 {
        self.math.first_index_from(self.rate(d), self.apply_at)
    }

    /// The grains of domain `d` that start in the `ms` milliseconds from
    /// the first one the command affects.
    pub fn samples(&self, d: Domain, ms: u64) -> u64 {
        let end = self.apply_at.saturating_add(ms.saturating_mul(1_000_000));
        self.math.first_index_from(self.rate(d), end) - self.index(d)
    }
}

/// What applying one command did, recorded the same on every replica.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    Applied,
    /// `reduce` succeeded and left the state equal to what it was.
    Unchanged,
    /// `reduce` refused the command, or its result is not a value of the
    /// state type (`state_invalid`: an integer past its range, a string or
    /// list past its `max_len`), or encodes to more than the state's bound
    /// (`state_too_large`). The state is as it was.
    Failed(&'static str),
}

/// Applies `cmd` to `state` with `F::reduce`, on a copy, and keeps the
/// copy only when `reduce` succeeded and the copy encodes, to at most
/// `max_bytes`. The result depends on the state, the command and `ctx`
/// alone. An error is a fault of the build, such as a state type outside
/// the vocabulary's rules.
pub fn apply<F: Component>(
    state: &mut F::State,
    cmd: &F::Command,
    ctx: &ApplyCtx<'_, F::Config>,
    max_bytes: usize,
) -> Result<Effect, Error>
where
    F::State: Clone + PartialEq,
{
    let mut scratch = state.clone();
    if let Err(reject) = F::reduce(&mut scratch, cmd, ctx) {
        return Ok(Effect::Failed(reject.code()));
    }
    if scratch == *state {
        return Ok(Effect::Unchanged);
    }
    let bytes = match scratch.encode() {
        Ok(bytes) => bytes,
        Err(e) if matches!(e.kind, ErrorKind::OutOfRange | ErrorKind::TooLong) => {
            return Ok(Effect::Failed("state_invalid"));
        }
        Err(e) => return Err(e),
    };
    if bytes.len() > max_bytes {
        return Ok(Effect::Failed("state_too_large"));
    }
    *state = scratch;
    Ok(Effect::Applied)
}
