//! The MFDK's declaration vocabulary and its canonical forms.
//!
//! - [`vocab`]: the closed type vocabulary of commands, state and
//!   parameters, rendered as the descriptor's vocabulary form and as JSON
//!   Schema.
//! - [`codec`]: the one canonical encoding of a value of that vocabulary.
//! - [`jcs`]: canonical JSON as RFC 8785 defines it, which both write.
//!
//! The crate links nothing native, so the declaration and its encodings are
//! produced and checked on any build host.

pub mod codec;
pub mod jcs;
pub mod vocab;
