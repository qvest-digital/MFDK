//! The transcendental functions of the `libm` crate, pinned with
//! `force-soft-floats`, under their C names. A C function links this
//! archive ahead of the system libm, so `sin` and the others compute the
//! same bits on every arch, and the same as a Rust function calling
//! `libm::sin`. The exact functions, such as `sqrt` and `floor`, are left
//! to the compiler and the system libm.

/// Defines each function under its C name, calling the `libm` crate's.
macro_rules! export {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
        $(
            #[unsafe(no_mangle)]
            pub extern "C" fn $name($($arg: $ty),*) -> $ret {
                libm::$name($($arg),*)
            }
        )*
        /// The C names this archive defines.
        pub const NAMES: &[&str] = &[$(stringify!($name)),*];
    };
}

export! {
    acos(x: f64) -> f64;
    acosf(x: f32) -> f32;
    asin(x: f64) -> f64;
    asinf(x: f32) -> f32;
    atan(x: f64) -> f64;
    atanf(x: f32) -> f32;
    cbrt(x: f64) -> f64;
    cbrtf(x: f32) -> f32;
    cos(x: f64) -> f64;
    cosf(x: f32) -> f32;
    cosh(x: f64) -> f64;
    coshf(x: f32) -> f32;
    erf(x: f64) -> f64;
    erff(x: f32) -> f32;
    erfc(x: f64) -> f64;
    erfcf(x: f32) -> f32;
    exp(x: f64) -> f64;
    expf(x: f32) -> f32;
    exp10(x: f64) -> f64;
    exp10f(x: f32) -> f32;
    exp2(x: f64) -> f64;
    exp2f(x: f32) -> f32;
    expm1(x: f64) -> f64;
    expm1f(x: f32) -> f32;
    j0(x: f64) -> f64;
    j0f(x: f32) -> f32;
    j1(x: f64) -> f64;
    j1f(x: f32) -> f32;
    log(x: f64) -> f64;
    logf(x: f32) -> f32;
    log10(x: f64) -> f64;
    log10f(x: f32) -> f32;
    log1p(x: f64) -> f64;
    log1pf(x: f32) -> f32;
    log2(x: f64) -> f64;
    log2f(x: f32) -> f32;
    sin(x: f64) -> f64;
    sinf(x: f32) -> f32;
    sinh(x: f64) -> f64;
    sinhf(x: f32) -> f32;
    tan(x: f64) -> f64;
    tanf(x: f32) -> f32;
    tanh(x: f64) -> f64;
    tanhf(x: f32) -> f32;
    tgamma(x: f64) -> f64;
    tgammaf(x: f32) -> f32;
    y0(x: f64) -> f64;
    y0f(x: f32) -> f32;
    y1(x: f64) -> f64;
    y1f(x: f32) -> f32;
    acosh(x: f64) -> f64;
    acoshf(x: f32) -> f32;
    asinh(x: f64) -> f64;
    asinhf(x: f32) -> f32;
    atanh(x: f64) -> f64;
    atanhf(x: f32) -> f32;
    atan2(x: f64, y: f64) -> f64;
    atan2f(x: f32, y: f32) -> f32;
    hypot(x: f64, y: f64) -> f64;
    hypotf(x: f32, y: f32) -> f32;
    pow(x: f64, y: f64) -> f64;
    powf(x: f32, y: f32) -> f32;
    jn(n: i32, x: f64) -> f64;
    jnf(n: i32, x: f32) -> f32;
    yn(n: i32, x: f64) -> f64;
    ynf(n: i32, x: f32) -> f32;
}

/// `sincos(x, &s, &c)`, the GNU extension.
///
/// # Safety
/// `s` and `c` point to writable doubles.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sincos(x: f64, s: *mut f64, c: *mut f64) {
    let (sin, cos) = libm::sincos(x);
    // SAFETY: the caller passes two writable doubles.
    unsafe {
        s.write(sin);
        c.write(cos);
    }
}

/// `sincosf(x, &s, &c)`, the GNU extension.
///
/// # Safety
/// `s` and `c` point to writable floats.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sincosf(x: f32, s: *mut f32, c: *mut f32) {
    let (sin, cos) = libm::sincosf(x);
    // SAFETY: the caller passes two writable floats.
    unsafe {
        s.write(sin);
        c.write(cos);
    }
}

#[cfg(test)]
mod tests {
    /// The bits the C test `libm_test.c` expects of the archive.
    #[test]
    fn the_c_tests_bits_are_the_crates() {
        let x = 2.5f64;
        assert_eq!(libm::sin(x).to_bits(), 0x3fe326af0dcfcab0);
        assert_eq!(libm::cos(x).to_bits(), 0xbfe9a2f7ef858b7d);
        assert_eq!(libm::pow(x, 0.3).to_bits(), 0x3ff50fe6c94a6e58);
        assert_eq!(libm::sincos(x).0.to_bits(), 0x3fe326af0dcfcab0);
    }

    /// `functions.txt`, which the C packaging reads, names what the
    /// archive defines.
    #[test]
    fn functions_txt_lists_the_exports() {
        let mut names: Vec<&str> = super::NAMES.to_vec();
        names.extend(["sincos", "sincosf"]);
        names.sort_unstable();
        let listed: Vec<&str> = include_str!("../functions.txt").lines().collect();
        assert_eq!(names, listed);
    }

    /// The archive's `sin` is the crate's, bit for bit, where the system's
    /// may round differently.
    #[test]
    fn exports_are_the_crates_functions() {
        for x in [0.5f64, 1.0e-3, 3.0, 1.0e6, -2.75] {
            assert_eq!(super::sin(x).to_bits(), libm::sin(x).to_bits());
            assert_eq!(
                super::pow(x.abs(), 0.3).to_bits(),
                libm::pow(x.abs(), 0.3).to_bits()
            );
        }
    }
}
