//! The source's computation: the bytes of a grain from its index.

// Transcendentals come from the pinned software libm, never from std.
use libm as _;

/// The length of a grain.
pub const GRAIN_BYTES: usize = 8;

/// Writes `index` little-endian into the grain.
pub fn write(grain: &mut [u8], index: u64) {
    grain[..GRAIN_BYTES].copy_from_slice(&index.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_grain_is_its_index_little_endian() {
        let mut grain = [0xff; GRAIN_BYTES];
        write(&mut grain, 0x0102);
        assert_eq!(grain, [2, 1, 0, 0, 0, 0, 0, 0]);
    }
}
