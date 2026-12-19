//! What an MFDK process exports of itself: its metrics in the Prometheus
//! text format, JSON log lines on stdout, and the ops listener that
//! serves them.
//!
//! ```text
//! tick thread ---- atomics ----------> Registry ---\
//!             \--- Record ring --> control thread  +--> ops listener: /metrics
//! control threads ------------------> Logger ---> stdout, one JSON line a record
//! ```
//!
//! `docs/reference/observability.md` lists the series, the log events and
//! the endpoints.

pub mod build_info;
pub mod cgroup;
pub mod gate;
pub mod health;
pub mod log;
pub mod metrics;
pub mod ops;
pub mod selfcheck;

/// The MFDK version a process was built with.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
