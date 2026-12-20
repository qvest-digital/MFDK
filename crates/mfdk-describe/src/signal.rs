//! Signal state: the `self` of `process`, which a class-3 component
//! carries from tick to tick and a donor hands a joiner as its core.
//!
//! [`Snapshot`], which `#[derive(mfdk::Snapshot)]` implements, copies the
//! state's raw field bytes into a borrowed buffer: every field not
//! skipped, in declaration order, a list's length and capacity first and
//! a boxed slice's length first, each as a `u64`, and one `memcpy` per
//! contiguous run of integers, floats or `bool`s. The copy allocates
//! nothing, so a donor's tick thread runs it. [`restore`] reads a core
//! back over a state built with `Default`, off RT.
//!
//! ```text
//! #[derive(mfdk::Snapshot)]
//! struct Delay { gain: f32, at: u32, line: Vec<f32>, #[mfdk(skip)] scratch: Vec<f32> }
//!
//!   gain      at        line.len()   line.capacity()   line[..]
//!   4 bytes   4 bytes   8 bytes      8 bytes           4 x len bytes, one memcpy
//! ```
//!
//! The tick thread allocates nothing, but it may move an allocation
//! between fields: `mem::swap`, `mem::take` or `Vec::swap` hand one list
//! the capacity `Default` gave another, and one boxed slice another's
//! length. The core carries both, and [`restore`] gives each list the
//! donor's capacity and each boxed slice the donor's length, so the joiner
//! holds the donor's state and the headroom of each of its lists.
//!
//! The bytes are in the CPU's own order and widths. A core moves between
//! replicas of one compatibility key only, and the key names the target
//! triple ([`crate::key::Core`]).
//!
//! ```
//! use mfdk_describe::signal::{TooLarge, copy, restore};
//!
//! let mut line = Vec::with_capacity(4);
//! line.extend([0.5f32, -0.25]);
//! let mut buf = [0; 24];
//! assert_eq!(copy(&line, &mut buf), Ok(24));
//! assert_eq!(copy(&line, &mut buf[..23]), Err(TooLarge { bytes: 24 }));
//!
//! let mut joiner: Vec<f32> = Vec::new();
//! restore(&mut joiner, &buf).unwrap();
//! assert_eq!((joiner.as_slice(), joiner.capacity()), (&line[..], 4));
//! ```

use std::fmt;
use std::mem::MaybeUninit;
use std::slice;

/// The largest core a donor sends, in bytes: 256 MiB, the transport
/// ceiling. A redundant profile declares no larger signal state, and the
/// lists and boxed slices a core names hold no more items in all.
pub const CORE_MAX_BYTES: u64 = 256 << 20;

/// The rate admission takes a donor's copy of its signal state at, in
/// bytes per second: 2 GB/s, a `memcpy`. A list of a type deriving
/// `Snapshot` copies field by field for each item, slower than that, and
/// admission does not see it.
pub const CORE_COPY_BYTES_PER_S: u64 = 2_000_000_000;

/// The raw bytes of a signal state, and their reading back.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a signal state field",
    note = "a signal state field is an integer, a float, a `bool`, an array, a `Vec` or a \
            `Box<[T]>` of one, or a type deriving `Snapshot`; `#[mfdk(skip)]` leaves a field out"
)]
pub trait Snapshot {
    /// Writes the value's raw bytes to `out`. Allocates nothing.
    fn copy(&self, out: &mut Writer<'_>);

    /// Reads the bytes [`Snapshot::copy`] wrote over the value, off RT: a
    /// list takes the core's capacity and a boxed slice the core's length,
    /// allocating where the value's own differ.
    fn restore(&mut self, input: &mut Reader<'_>) -> Result<(), Undecodable>;

    /// A value a list or a boxed slice grows by before
    /// [`Snapshot::restore`] reads over it: zero, `false`, empty, or
    /// `Default` for a type deriving `Snapshot`.
    #[doc(hidden)]
    fn blank() -> Self
    where
        Self: Sized;

    /// Writes once every page of the value's own memory that
    /// [`Snapshot::restore`] leaves unwritten, a list's spare capacity
    /// and that of the values in it, keeping its bytes, so the thread a
    /// value is handed to takes no page fault when it grows into that
    /// capacity. Allocates nothing.
    fn prefault(&mut self) {}

    /// [`Snapshot::copy`] of each item in order: one `memcpy` for a slice
    /// of integers, floats or `bool`s.
    #[doc(hidden)]
    fn copy_all(items: &[Self], out: &mut Writer<'_>)
    where
        Self: Sized,
    {
        items.iter().for_each(|item| item.copy(out));
    }

    /// [`Snapshot::restore`] of each item in order.
    #[doc(hidden)]
    fn restore_all(items: &mut [Self], input: &mut Reader<'_>) -> Result<(), Undecodable>
    where
        Self: Sized,
    {
        items.iter_mut().try_for_each(|item| item.restore(input))
    }
}

/// Where [`Snapshot::copy`] writes: a borrowed buffer, and the bytes the
/// copy needs, counted on past the buffer's end.
pub struct Writer<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl Writer<'_> {
    /// Appends `bytes` while they fit; past the buffer's end only counts
    /// them.
    pub fn put(&mut self, bytes: &[u8]) {
        let end = self.len.saturating_add(bytes.len());
        if let Some(to) = self.buf.get_mut(self.len..end) {
            to.copy_from_slice(bytes);
        }
        self.len = end;
    }
}

/// What [`Snapshot::restore`] reads: the bytes of a core not read yet,
/// and the bytes of the items its lists and boxed slices hold so far.
pub struct Reader<'a> {
    bytes: &'a [u8],
    held: u64,
}

impl<'a> Reader<'a> {
    /// The next `n` bytes.
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], Undecodable> {
        if n > self.bytes.len() {
            return Err(Undecodable);
        }
        let (taken, rest) = self.bytes.split_at(n);
        self.bytes = rest;
        Ok(taken)
    }

    /// Counts `n` items of `T` that a list or boxed slice holds: at most
    /// [`CORE_MAX_BYTES`] in all, a zero-sized item counted as one byte.
    fn hold<T>(&mut self, n: usize) -> Result<(), Undecodable> {
        let bytes = n.checked_mul(size_of::<T>().max(1)).ok_or(Undecodable)?;
        self.held = (bytes as u64)
            .checked_add(self.held)
            .filter(|held| *held <= CORE_MAX_BYTES)
            .ok_or(Undecodable)?;
        Ok(())
    }
}

/// A state whose copy needs `bytes`, more than the buffer holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooLarge {
    pub bytes: u64,
}

/// Bytes that are not a copy of the state: too few or too many, a `bool`
/// other than 0 or 1, a list longer than its capacity, or lists and boxed
/// slices of more than [`CORE_MAX_BYTES`] of items in all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Undecodable;

impl fmt::Display for Undecodable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the core is not a copy of this signal state")
    }
}

impl std::error::Error for Undecodable {}

/// Copies `state` into `buf` and returns the bytes copied; a state that
/// does not fit is [`TooLarge`], `buf` then holding part of it. Allocates
/// nothing.
pub fn copy<S: Snapshot + ?Sized>(state: &S, buf: &mut [u8]) -> Result<usize, TooLarge> {
    let mut out = Writer { buf, len: 0 };
    state.copy(&mut out);
    if out.len <= out.buf.len() {
        Ok(out.len)
    } else {
        Err(TooLarge {
            bytes: out.len as u64,
        })
    }
}

/// Reads `bytes`, a [`copy`] of a state of this type, over `state`, a
/// state built with `Default`, off RT: a field left out of the copy keeps
/// its value, a list takes the core's length and capacity and a boxed
/// slice the core's length. A list whose capacity is its own keeps its
/// allocation; another is allocated anew at the core's capacity. A state
/// a core is refused over is left partly overwritten, no state to run.
pub fn restore<S: Snapshot + ?Sized>(state: &mut S, bytes: &[u8]) -> Result<(), Undecodable> {
    let mut input = Reader { bytes, held: 0 };
    state.restore(&mut input)?;
    if input.bytes.is_empty() {
        Ok(())
    } else {
        Err(Undecodable)
    }
}

/// How `#[mfdk::function]` finds out whether the function's type derives
/// [`Snapshot`]: `(&Probe::<T>::new()).mfdk_probe()` resolves to [`Found`](probe::Found)
/// for a type that does and to [`Missing`](probe::Missing) for one that does not, since
/// the method on `Probe<T>` itself is tried before the one on its
/// reference. The type is concrete where the macro expands.
#[doc(hidden)]
pub mod probe {
    use std::marker::PhantomData;

    use super::Snapshot;

    /// The signal state of a `T` as a [`Snapshot`].
    pub type Get<T> = fn(&mut T) -> &mut dyn Snapshot;

    pub struct Probe<T>(PhantomData<T>);

    impl<T> Probe<T> {
        #[expect(
            clippy::new_without_default,
            reason = "the macro calls the const fn new; nothing would call a Default"
        )]
        pub const fn new() -> Probe<T> {
            Probe(PhantomData)
        }
    }

    pub trait Found<T> {
        fn mfdk_probe(&self) -> Option<Get<T>>;
    }

    impl<T: Snapshot> Found<T> for Probe<T> {
        fn mfdk_probe(&self) -> Option<Get<T>> {
            Some(|t| t)
        }
    }

    pub trait Missing<T> {
        fn mfdk_probe(&self) -> Option<Get<T>>;
    }

    impl<T> Missing<T> for &Probe<T> {
        fn mfdk_probe(&self) -> Option<Get<T>> {
            None
        }
    }
}

macro_rules! raw {
    ($($t:ty),*) => {$(
        impl Snapshot for $t {
            fn copy(&self, out: &mut Writer<'_>) {
                out.put(&self.to_ne_bytes());
            }

            fn restore(&mut self, input: &mut Reader<'_>) -> Result<(), Undecodable> {
                let taken = input.take(size_of::<$t>())?;
                let mut bytes = [0; size_of::<$t>()];
                bytes.copy_from_slice(taken);
                *self = <$t>::from_ne_bytes(bytes);
                Ok(())
            }

            fn blank() -> $t {
                <$t>::default()
            }

            fn copy_all(items: &[$t], out: &mut Writer<'_>) {
                // SAFETY: the bytes of `items`, which an integer or a float
                // fills without padding.
                let bytes =
                    unsafe { slice::from_raw_parts(items.as_ptr().cast::<u8>(), size_of_val(items)) };
                out.put(bytes);
            }

            fn restore_all(items: &mut [$t], input: &mut Reader<'_>) -> Result<(), Undecodable> {
                let bytes = input.take(size_of_val(items))?;
                // SAFETY: the bytes of `items`, borrowed mutably; every bit
                // pattern is a value of an integer or a float type.
                let to = unsafe {
                    slice::from_raw_parts_mut(items.as_mut_ptr().cast::<u8>(), size_of_val(items))
                };
                to.copy_from_slice(bytes);
                Ok(())
            }
        }
    )*};
}

raw!(
    u8, u16, u32, u64, u128, usize, i8, i16, i32, i64, i128, isize, f32, f64
);

impl Snapshot for bool {
    fn copy(&self, out: &mut Writer<'_>) {
        out.put(&[u8::from(*self)]);
    }

    fn restore(&mut self, input: &mut Reader<'_>) -> Result<(), Undecodable> {
        Self::restore_all(slice::from_mut(self), input)
    }

    fn blank() -> bool {
        false
    }

    fn copy_all(items: &[bool], out: &mut Writer<'_>) {
        // SAFETY: the bytes of `items`: a `bool` is one byte, 0 or 1.
        out.put(unsafe { slice::from_raw_parts(items.as_ptr().cast::<u8>(), items.len()) });
    }

    fn restore_all(items: &mut [bool], input: &mut Reader<'_>) -> Result<(), Undecodable> {
        let bytes = input.take(items.len())?;
        if bytes.iter().any(|b| *b > 1) {
            return Err(Undecodable);
        }
        for (item, byte) in items.iter_mut().zip(bytes) {
            *item = *byte == 1;
        }
        Ok(())
    }
}

impl<T: Snapshot, const N: usize> Snapshot for [T; N] {
    fn copy(&self, out: &mut Writer<'_>) {
        T::copy_all(self, out);
    }

    fn restore(&mut self, input: &mut Reader<'_>) -> Result<(), Undecodable> {
        T::restore_all(self, input)
    }

    fn blank() -> [T; N] {
        std::array::from_fn(|_| T::blank())
    }

    fn prefault(&mut self) {
        self.iter_mut().for_each(T::prefault);
    }

    fn copy_all(items: &[[T; N]], out: &mut Writer<'_>) {
        T::copy_all(items.as_flattened(), out);
    }

    fn restore_all(items: &mut [[T; N]], input: &mut Reader<'_>) -> Result<(), Undecodable> {
        T::restore_all(items.as_flattened_mut(), input)
    }
}

fn put_len(len: usize, out: &mut Writer<'_>) {
    out.put(&(len as u64).to_ne_bytes());
}

fn take_len(input: &mut Reader<'_>) -> Result<usize, Undecodable> {
    let mut len = 0u64;
    len.restore(input)?;
    usize::try_from(len).map_err(|_| Undecodable)
}

impl<T: Snapshot> Snapshot for Vec<T> {
    fn copy(&self, out: &mut Writer<'_>) {
        put_len(self.len(), out);
        put_len(self.capacity(), out);
        T::copy_all(self, out);
    }

    fn restore(&mut self, input: &mut Reader<'_>) -> Result<(), Undecodable> {
        let len = take_len(input)?;
        let capacity = take_len(input)?;
        if len > capacity {
            return Err(Undecodable);
        }
        // A list of zero-sized items holds every capacity and no memory.
        input.hold::<T>(if size_of::<T>() == 0 { len } else { capacity })?;
        if self.capacity() != capacity {
            // `with_capacity` asks the allocator for exactly `capacity`.
            *self = Vec::with_capacity(capacity);
        }
        self.resize_with(len, T::blank);
        T::restore_all(self, input)
    }

    fn blank() -> Vec<T> {
        Vec::new()
    }

    fn prefault(&mut self) {
        let spare = self.spare_capacity_mut();
        let len = size_of_val(spare);
        let bytes = spare.as_mut_ptr().cast::<MaybeUninit<u8>>();
        // A byte every 4096, the least page size, and the last byte reach
        // every page the spare capacity spans.
        for i in (0..len).step_by(4096).chain(len.checked_sub(1)) {
            // SAFETY: `i` lies within the spare capacity, valid for reads
            // and writes of bytes in any state; the volatile pair keeps
            // the write in place.
            unsafe { bytes.add(i).write_volatile(bytes.add(i).read_volatile()) };
        }
        self.iter_mut().for_each(T::prefault);
    }
}

impl<T: Snapshot> Snapshot for Box<[T]> {
    fn copy(&self, out: &mut Writer<'_>) {
        put_len(self.len(), out);
        T::copy_all(self, out);
    }

    fn restore(&mut self, input: &mut Reader<'_>) -> Result<(), Undecodable> {
        let len = take_len(input)?;
        input.hold::<T>(len)?;
        if len != self.len() {
            *self = (0..len).map(|_| T::blank()).collect();
        }
        T::restore_all(self, input)
    }

    fn blank() -> Box<[T]> {
        Box::default()
    }

    fn prefault(&mut self) {
        self.iter_mut().for_each(T::prefault);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A type that derives `Snapshot` is found as one, a type that does
    // not is not: what `#[mfdk::function]` reads a function's signal
    // state through.
    #[test]
    // The borrow picks the method, which clippy does not see.
    #[allow(clippy::needless_borrow)]
    fn the_probe_finds_a_snapshot_only_on_a_type_that_has_one() {
        use probe::{Found as _, Missing as _, Probe};
        struct Plain;
        let get = (&Probe::<Vec<f32>>::new())
            .mfdk_probe()
            .expect("a list is one");
        let mut line = vec![0.5f32];
        let mut buf = [0; 20];
        assert_eq!(copy(get(&mut line), &mut buf), Ok(20));
        assert!((&Probe::<Plain>::new()).mfdk_probe().is_none());
    }

    fn copied<S: Snapshot + ?Sized>(state: &S) -> Vec<u8> {
        let mut buf = vec![0; 1 << 10];
        let len = copy(state, &mut buf).unwrap();
        buf.truncate(len);
        buf
    }

    /// A list of `items` with room for `capacity`.
    fn list<T>(capacity: usize, items: impl IntoIterator<Item = T>) -> Vec<T> {
        let mut list = Vec::with_capacity(capacity);
        list.extend(items);
        list
    }

    // Each field's bytes in order, a list's length and capacity first as
    // u64s in the CPU's order: the layout a joiner of the same target
    // reads.
    #[test]
    fn the_copy_is_the_raw_bytes_in_order_with_list_lengths() {
        let mut want = Vec::new();
        want.extend(7u16.to_ne_bytes());
        want.extend(2u64.to_ne_bytes());
        want.extend(3u64.to_ne_bytes());
        want.extend(1.5f32.to_ne_bytes());
        want.extend((-2.0f32).to_ne_bytes());
        want.push(1);
        let mut out = vec![0; want.len()];
        let mut w = Writer {
            buf: &mut out,
            len: 0,
        };
        7u16.copy(&mut w);
        list(3, [1.5f32, -2.0]).copy(&mut w);
        true.copy(&mut w);
        assert_eq!(w.len, want.len());
        assert_eq!(out, want);
    }

    // Arrays of arrays are one run of their items, and a boxed slice
    // carries its length first.
    #[test]
    fn nested_arrays_and_boxed_slices_round_trip() {
        let grid = [[1i32, -2], [3, -4], [5, -6]];
        assert_eq!(copied(&grid), copied(&[1i32, -2, 3, -4, 5, -6]));
        let boxed: Box<[u8]> = vec![9, 8, 7].into();
        assert_eq!(
            copied(&boxed),
            [&3u64.to_ne_bytes()[..], &[9, 8, 7]].concat()
        );
        let mut back = [[0i32; 2]; 3];
        restore(&mut back, &copied(&grid)).unwrap();
        assert_eq!(back, grid);
        let mut back: Box<[u8]> = vec![0; 3].into();
        restore(&mut back, &copied(&boxed)).unwrap();
        assert_eq!(back, boxed);
    }

    // A state that outgrows the buffer is refused with the bytes it needs,
    // counted past the buffer's end.
    #[test]
    fn a_state_larger_than_the_buffer_says_how_large() {
        let state = list(100, 0..100u32);
        assert_eq!(copy(&state, &mut [0; 415]), Err(TooLarge { bytes: 416 }));
        assert_eq!(copy(&state, &mut [0; 416]), Ok(416));
        assert_eq!(copy(&state, &mut []), Err(TooLarge { bytes: 416 }));
    }

    // A list takes the core's length and capacity: it keeps its allocation
    // where the capacity is its own, and takes a new one of the donor's
    // capacity where it is smaller or larger.
    #[test]
    fn a_list_takes_the_cores_length_and_capacity() {
        let core = copied(&list(4, [1u64, 2, 3]));
        let mut joiner = list(4, [9u64]);
        let at = joiner.as_ptr();
        restore(&mut joiner, &core).unwrap();
        assert_eq!((joiner.as_slice(), joiner.as_ptr()), (&[1, 2, 3][..], at));
        for capacity in [0, 2, 8] {
            let mut joiner: Vec<u64> = Vec::with_capacity(capacity);
            restore(&mut joiner, &core).unwrap();
            assert_eq!((joiner.as_slice(), joiner.capacity()), (&[1, 2, 3][..], 4));
        }
        restore(&mut joiner, &copied(&list::<u64>(4, []))).unwrap();
        assert!(joiner.is_empty());
    }

    // A list of arrays too large for `Default` grows by zeroed arrays.
    #[test]
    fn a_list_of_large_arrays_restores() {
        let donor = list(3, [[0.5f32; 64], [-1.0; 64]]);
        let mut joiner: Vec<[f32; 64]> = Vec::new();
        restore(&mut joiner, &copied(&donor)).unwrap();
        assert_eq!((&joiner, joiner.capacity()), (&donor, 3));
    }

    #[test]
    fn a_boxed_slice_takes_the_cores_length() {
        let core = copied(&Box::<[u8]>::from(vec![1, 2]));
        for len in [0, 2, 3] {
            let mut joiner: Box<[u8]> = vec![0; len].into();
            restore(&mut joiner, &core).unwrap();
            assert_eq!(*joiner, [1, 2]);
        }
    }

    // The lists and boxed slices a core names hold at most CORE_MAX_BYTES
    // of items in all, a zero-sized item counted as a byte, so no core
    // makes a joiner allocate past the transport ceiling or grow a list of
    // zero-sized items without end.
    #[test]
    fn a_core_holds_at_most_the_largest_core_of_items() {
        let max = CORE_MAX_BYTES as usize;
        let header = |len: usize, capacity: usize| {
            [(len as u64).to_ne_bytes(), (capacity as u64).to_ne_bytes()].concat()
        };
        assert_eq!(
            restore(&mut Vec::<u8>::new(), &header(0, max + 1)),
            Err(Undecodable)
        );
        let mut two: [Vec<u16>; 2] = Default::default();
        let half = header(0, max / 4);
        restore(&mut two, &[&half[..], &half].concat()).unwrap();
        assert_eq!(two.each_ref().map(Vec::capacity), [max / 4; 2]);
        let over = header(0, max / 4 + 1);
        assert_eq!(
            restore(&mut two, &[&half[..], &over].concat()),
            Err(Undecodable)
        );
        let mut units: Vec<[u8; 0]> = Vec::new();
        assert_eq!(
            restore(&mut units, &header(max + 1, usize::MAX)),
            Err(Undecodable)
        );
        restore(&mut units, &header(3, usize::MAX)).unwrap();
        assert_eq!(units.len(), 3);
        let mut boxed: Box<[u32]> = Box::default();
        let len = (max / 4 + 1) as u64;
        assert_eq!(restore(&mut boxed, &len.to_ne_bytes()), Err(Undecodable));
    }

    #[test]
    fn bytes_that_are_no_copy_are_refused() {
        let mut flag = false;
        assert_eq!(restore(&mut flag, &[2]), Err(Undecodable));
        assert_eq!(restore(&mut [false; 2], &[1, 7]), Err(Undecodable));
        assert_eq!(restore(&mut 0u32, &[0; 3]), Err(Undecodable), "short");
        assert_eq!(restore(&mut 0u32, &[0; 5]), Err(Undecodable), "long");
        let mut list: Vec<u8> = Vec::with_capacity(8);
        let huge = u64::MAX.to_ne_bytes();
        assert_eq!(restore(&mut list, &huge), Err(Undecodable), "no capacity");
        let longer = [3u64.to_ne_bytes(), 2u64.to_ne_bytes()].concat();
        assert_eq!(
            restore(&mut list, &[&longer[..], &[1, 2, 3]].concat()),
            Err(Undecodable)
        );
        restore(&mut flag, &[1]).unwrap();
        assert!(flag);
    }

    // Floats keep their bits, NaN payloads and signed zeros included.
    #[test]
    fn floats_keep_their_bits() {
        let values = [
            f64::from_bits(0x7ff8_0000_dead_beef),
            -0.0,
            f64::MIN_POSITIVE / 2.0,
        ];
        let mut back = [0.0f64; 3];
        restore(&mut back, &copied(&values)).unwrap();
        assert_eq!(back.map(f64::to_bits), values.map(f64::to_bits));
    }
}
