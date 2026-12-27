//! MXL I/O by index: the readers and writers of a function's flows, member
//! flow ids, and the event envelope.
//!
//! - [`ask`]: lookups by name of the flows a mount brings only then.
//! - [`domain`]: the libmxl instance on the domain, stale-flow collection,
//!   and creation or take-over of the process's own flows.
//! - [`read`]: readers that poll the head and read by index, and how
//!   each input's read settles for a tick.
//! - [`write`](mod@write): writers of member flows, in place or from
//!   staging, with INVALID grains and zero blocks for ticks the replica
//!   cannot prove.
//! - [`flow`]: flow definitions from a resolved geometry, and the check of
//!   an input flow against its port.
//! - [`member`]: the member flow id of each engine slot.
//! - [`envelope`]: the events of a tick in one data grain, from
//!   `mfdk-describe`, where a tick's event views read and write it.
//!
//! libmxl is loaded at run time through `mxl-sys`; `docs/concepts/mxl-io.md`
//! describes the policy.

pub mod ask;
pub mod domain;
pub mod flow;
pub mod member;
pub mod read;
pub mod write;

pub use mfdk_describe::envelope;

pub use member::{MEMBER_NAMESPACE, MemberError, check_listed, member_flow_id};
