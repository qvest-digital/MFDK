//! The MFDK's declaration vocabulary and its canonical forms.
//!
//! - [`vocab`]: the closed type vocabulary of commands, state and
//!   parameters, rendered as the descriptor's vocabulary form and as JSON
//!   Schema.
//! - [`codec`]: the one canonical encoding of a value of that vocabulary.
//! - [`jcs`]: canonical JSON as RFC 8785 defines it, which both write.
//! - [`declare`]: the Rust types of the vocabulary and the traits the
//!   declaration derives implement.
//! - [`describe`]: the builder a function's `describe` fills.
//! - [`descriptor`]: the descriptor and the lock, rendered from a
//!   component, and the check of the committed files.
//! - [`envelope`]: the events of a tick in one data grain.
//! - [`family`]: the resolution of an instance's port names into literal
//!   ports and family members.
//! - [`key`]: the command digests, the compatibility key and the config
//!   hash.
//! - [`reduce`]: how a committed command changes a function's state.
//! - [`signal`]: the raw copy of a function's signal state, the core a
//!   class-3 donor hands a joiner.
//! - [`telemetry`]: the topics `process` publishes to the view stream.
//! - [`tick`]: what `process` reads and returns for one tick.
//!
//! The crate links nothing native, so the declaration and its encodings are
//! produced and checked on any build host.

pub mod codec;
pub mod declare;
pub mod describe;
pub mod descriptor;
pub mod envelope;
pub mod ext;
pub mod family;
pub mod jcs;
pub mod key;
pub mod metrics;
pub mod reduce;
pub mod signal;
pub mod telemetry;
pub mod tick;
pub mod timing;
pub mod vocab;
