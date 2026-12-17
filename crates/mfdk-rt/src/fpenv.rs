//! The one denormal mode of every thread that runs `reduce`, `derive` or
//! `process`: subnormal inputs read as zero and subnormal results are
//! flushed to zero.
//!
//! | arch | register | bits |
//! |---|---|---|
//! | x86_64 | MXCSR | FTZ (15) and DAZ (6) |
//! | aarch64 | FPCR | FZ (24) |
//!
//! The same mode on both arches is not the same bits: a result is equal
//! across replicas of one arch only. The mode is a property of the calling
//! thread; nothing here touches another thread.
//!
//! The compiler assumes the default mode, so an expression it folds at
//! compile time can differ from the same expression computed under the
//! mode. Golden mode runs the same compiled code under the same mode, so
//! goldens hold whatever the compiler folded.

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("the MFDK runs on x86_64 and aarch64 only");

/// The control register's width.
#[cfg(target_arch = "x86_64")]
type Reg = u32;
#[cfg(target_arch = "aarch64")]
type Reg = u64;

#[cfg(target_arch = "x86_64")]
const MODE: Reg = 1 << 15 | 1 << 6;
#[cfg(target_arch = "aarch64")]
const MODE: Reg = 1 << 24;

/// Sets the mode on the calling thread and reads it back: true when it
/// reads back set.
pub fn set() -> bool {
    write(read() | MODE);
    is_set()
}

/// Whether the calling thread runs under the mode.
pub fn is_set() -> bool {
    read() & MODE == MODE
}

/// Restores the default mode on the calling thread: subnormals kept, as
/// IEEE 754 has them.
pub fn clear() {
    write(read() & !MODE);
}

#[cfg(target_arch = "x86_64")]
fn read() -> Reg {
    let mut csr: Reg = 0;
    // SAFETY: stmxcsr stores the 4-byte MXCSR to `csr`, a valid u32 the
    // block alone uses, and changes no register or flag.
    unsafe {
        core::arch::asm!(
            "stmxcsr [{}]",
            in(reg) &mut csr,
            options(nostack, preserves_flags)
        );
    }
    csr
}

#[cfg(target_arch = "x86_64")]
fn write(csr: Reg) {
    // SAFETY: ldmxcsr loads MXCSR from `csr`, a valid u32. `csr` came
    // from `read`, so only the FTZ and DAZ control bits differ from the
    // register as it was, and the exception flags are written back as
    // read. Code compiled for the default mode then runs under the mode;
    // the module documentation says what that changes.
    unsafe {
        core::arch::asm!(
            "ldmxcsr [{}]",
            in(reg) &csr,
            options(nostack, readonly, preserves_flags)
        );
    }
}

#[cfg(target_arch = "aarch64")]
fn read() -> Reg {
    let fpcr: Reg;
    // SAFETY: mrs reads FPCR into a general register and changes nothing
    // else.
    unsafe {
        core::arch::asm!("mrs {}, fpcr", out(reg) fpcr, options(nomem, nostack, preserves_flags));
    }
    fpcr
}

#[cfg(target_arch = "aarch64")]
fn write(bits: Reg) {
    // SAFETY: msr writes FPCR. `bits` came from `read`, so only FZ differs
    // from the register as it was; FPCR holds no status flags. Code
    // compiled for the default mode then runs under the mode; the module
    // documentation says what that changes.
    unsafe {
        core::arch::asm!("msr fpcr, {}", in(reg) bits, options(nomem, nostack, preserves_flags));
    }
}

#[cfg(test)]
mod tests {
    use std::hint::black_box;
    use std::thread;

    use super::*;

    /// The smallest normal f32 halved, a subnormal result; and the
    /// smallest subnormal plus the smallest normal, whose result is normal
    /// and drops the subnormal input only when inputs flush.
    fn subnormals() -> (f32, f32) {
        (
            black_box(f32::MIN_POSITIVE) * black_box(0.5),
            black_box(f32::from_bits(1)) + black_box(f32::MIN_POSITIVE),
        )
    }

    /// What [`subnormals`] gives in the default mode.
    const KEPT: (f32, f32) = (
        f32::from_bits(f32::MIN_POSITIVE.to_bits() / 2),
        f32::from_bits(f32::MIN_POSITIVE.to_bits() + 1),
    );

    // The mode reads back set and flushes a subnormal result and a
    // subnormal input to zero; cleared, both are kept again. Each case
    // runs on a thread of its own, since the mode is per thread.
    #[test]
    fn the_mode_flushes_subnormals_and_reads_back() {
        thread::spawn(|| {
            assert!(!is_set(), "a new test thread starts in the default mode");
            assert_eq!(subnormals(), KEPT);
            assert!(set());
            assert!(is_set());
            assert_eq!(subnormals(), (0.0, f32::MIN_POSITIVE));
            clear();
            assert!(!is_set());
            assert_eq!(subnormals(), KEPT);
        })
        .join()
        .unwrap();
    }

    // Setting the mode changes no other bit of the register.
    #[test]
    fn only_the_mode_bits_change() {
        thread::spawn(|| {
            let before = read();
            set();
            assert_eq!(read() ^ before, MODE & !before);
            clear();
            assert_eq!(read(), before & !MODE);
        })
        .join()
        .unwrap();
    }
}
