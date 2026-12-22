//! The data plane's scheduler and hosts.
//!
//! - [`schedule`]: when each tick runs, commits and is withheld, and the
//!   write lateness an output publishes.
//! - [`params`]: the params from the reducer to the RT thread.
//! - [`accept`]: what a replica makes of an input's committed flow.
//! - [`token`]: which thread writes an output's grain for a tick.
//! - [`ring`]: the wait-free rings between control and RT threads.
//! - [`latest`]: the ring a tick thread overwrites the oldest record of,
//!   for values of which only the newest counts.
//! - [`host`]: the signal state a step runs on, and the tick threads'
//!   scheduling class.
//! - [`setup`]: the process and thread steps for RT, each degrading
//!   and reporting.
//! - [`fpenv`]: the denormal mode of the threads that compute content.
//! - [`preflight`]: the CPU baseline check before the engine starts.
//! - [`gate`]: the no-allocation gate of RT code.
//! - [`fault`]: the record of a fault in the function's code, written
//!   before the process exits.
//! - [`halt`]: the ticks a replica's processing halts at, as its tick
//!   thread reads them.
//! - [`replay`]: the replay thread of a class-3 join, and [`handoff`],
//!   the slot that hands its signal state to the tick thread.
//! - [`donor`]: a class-3 donor's copy of its signal state on the tick
//!   thread.
//!
//! `docs/concepts/scheduler.md` describes the threads and rings.

#![cfg_attr(mfdk_rtsan, feature(sanitize))]
// Unit tests run off RT; clippy.toml is for the library.
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_macros,
        clippy::disallowed_methods,
        clippy::disallowed_types
    )
)]

pub mod accept;
pub mod clock;
pub mod donor;
pub mod fault;
pub mod fpenv;
pub mod gate;
pub mod halt;
pub mod handoff;
pub mod hard;
pub mod host;
pub mod lane;
pub mod latest;
#[cfg(mfdk_lint_probe)]
pub mod lint_probe;
pub mod opener;
pub mod params;
pub mod preflight;
pub mod pull;
pub mod replay;
pub mod ring;
pub mod schedule;
pub mod setup;
pub mod start;
mod sync;
pub mod token;
