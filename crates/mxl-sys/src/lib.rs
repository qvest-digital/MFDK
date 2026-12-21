//! Bindings to libmxl, loaded at run time.
//!
//! The bindings cover every public header of the libmxl revision that
//! `bom/bom.yaml` pins, named by [`LIBMXL_TAG`] and [`LIBMXL_COMMIT`].
//! Nothing here builds or links libmxl, so the crate builds and tests on a
//! host without it. [`Libmxl::new`] opens a libmxl shared library, such as
//! the domain runtime's, and fails unless it exports every function the
//! headers declare. `domain-runtime/bindings.sh` generates `bindings.rs`.
//! [`monitoring`] binds libmxl-monitoring the same way.
//!
//! ```no_run
//! use mxl_sys::{Libmxl, MXL_STATUS_OK, mxlVersionType};
//!
//! // SAFETY: the path names libmxl, whose initialisers need nothing from
//! // the caller.
//! let libmxl = unsafe { Libmxl::new("/opt/mxl/lib/libmxl.so.1") }?;
//! let mut version = mxlVersionType::default();
//! // SAFETY: `version` is a valid, writable mxlVersionType.
//! assert_eq!(unsafe { libmxl.mxlGetVersion(&mut version) }, MXL_STATUS_OK);
//! # Ok::<(), libloading::Error>(())
//! ```

#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals)]
#![allow(unsafe_op_in_unsafe_fn)]
#![allow(clippy::missing_safety_doc)]
// The header comments mark parameters as [in] and [out].
#![allow(rustdoc::broken_intra_doc_links)]

include!("bindings.rs");

pub mod monitoring;

/// Where a function's image holds the domain runtime's libmxl, the path
/// a function's binary loads it from.
pub const LIBMXL_PATH: &str = "/opt/mxl/lib/libmxl.so.1";

#[cfg(test)]
mod tests {
    use super::Libmxl;

    #[test]
    fn a_library_without_the_libmxl_functions_is_refused() {
        // SAFETY: libc is loaded into every process here already, so opening
        // it again runs no initialiser.
        let Err(error) = (unsafe { Libmxl::new("libc.so.6") }) else {
            panic!("libc loaded as libmxl");
        };
        assert!(error.to_string().contains("mxl"), "{error}");
    }
}
