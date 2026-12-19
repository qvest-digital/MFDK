//! The counter's computation: the count a tick writes and its bytes.

// Transcendentals come from the pinned software libm, never from std.
use libm as _;

/// The count written after `ticks` ticks with `offset` added.
pub fn count(ticks: u64, offset: u32) -> u64 {
    ticks + u64::from(offset)
}

/// Writes `count` little-endian into the first 8 bytes of a grain.
pub fn write(grain: &mut [u8], count: u64) {
    grain[..8].copy_from_slice(&count.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_offset_adds_to_the_ticks() {
        assert_eq!(count(5, 0), 5);
        assert_eq!(count(5, 7), 12);
    }

    #[test]
    fn a_grain_starts_with_the_count_little_endian() {
        let mut grain = [0xff; 10];
        write(&mut grain, 0x0102);
        assert_eq!(grain, [2, 1, 0, 0, 0, 0, 0, 0, 0xff, 0xff]);
    }
}
