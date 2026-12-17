//! The Media Function Development Kit.
//!
//! A function declares its parameters, commands and state as Rust types
//! with the derives [`Parameters`], [`Commands`] and [`State`], and names
//! itself with [`function`].

pub use mfdk_describe::declare::{
    AsValue, Commands, FlowId, Function, Idx, OutputName, Param, Parameters, Rational, SourceId,
    State, Vocabulary,
};
pub use mfdk_macros::{Commands, Parameters, State, function};

#[doc(hidden)]
pub mod __private {
    pub use mfdk_describe;
}
