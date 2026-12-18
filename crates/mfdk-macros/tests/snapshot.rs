//! `#[derive(mfdk::Snapshot)]` over every field type it takes, nested,
//! with fields skipped: a state copied and restored over `Default` equals
//! the original but for the skipped fields, which keep their default.

use mfdk::signal::{copy, restore};

#[derive(mfdk::Snapshot, Default, Debug, Clone, PartialEq)]
pub struct Biquad {
    pub z: [f32; 2],
    pub coef: [f64; 5],
}

#[derive(mfdk::Snapshot, Debug, Clone, PartialEq)]
pub struct Every {
    pub u8_: u8,
    pub u16_: u16,
    pub u32_: u32,
    pub u64_: u64,
    pub u128_: u128,
    pub usize_: usize,
    pub i8_: i8,
    pub i16_: i16,
    pub i32_: i32,
    pub i64_: i64,
    pub i128_: i128,
    pub isize_: isize,
    pub f32_: f32,
    pub f64_: f64,
    pub flag: bool,
    pub flags: [bool; 3],
    pub grid: [[i16; 3]; 2],
    pub line: Vec<f32>,
    pub boxed: Box<[u32]>,
    pub filter: Biquad,
    pub bank: Vec<Biquad>,
    pub fixed: Box<[Biquad]>,
    pub pair: [Biquad; 2],
    pub lists: Vec<Vec<u8>>,
    pub blocks: Vec<[f32; 64]>,
    #[mfdk(skip)]
    pub scratch: Vec<f32>,
    #[mfdk(skip)]
    pub name: String,
}

impl Default for Every {
    // What a signal state's Default does: size every list at its maximum.
    fn default() -> Every {
        Every {
            u8_: 0,
            u16_: 0,
            u32_: 0,
            u64_: 0,
            u128_: 0,
            usize_: 0,
            i8_: 0,
            i16_: 0,
            i32_: 0,
            i64_: 0,
            i128_: 0,
            isize_: 0,
            f32_: 0.0,
            f64_: 0.0,
            flag: false,
            flags: [false; 3],
            grid: [[0; 3]; 2],
            line: Vec::with_capacity(8),
            boxed: vec![0; 4].into(),
            filter: Biquad::default(),
            bank: Vec::with_capacity(4),
            fixed: vec![Biquad::default(); 2].into(),
            pair: Default::default(),
            lists: (0..2).map(|_| Vec::with_capacity(4)).collect(),
            blocks: Vec::with_capacity(2),
            scratch: vec![0.0; 16],
            name: "default".into(),
        }
    }
}

fn biquad(x: f32) -> Biquad {
    Biquad {
        z: [x, -x],
        coef: [1.0, f64::from(x), -2.5, 0.125, f64::from(x) * 3.0],
    }
}

fn running() -> Every {
    Every {
        u8_: 0xa5,
        u16_: 0xbeef,
        u32_: 0xdead_beef,
        u64_: u64::MAX - 1,
        u128_: u128::MAX / 3,
        usize_: usize::MAX / 5,
        i8_: -7,
        i16_: -300,
        i32_: i32::MIN,
        i64_: -1 << 40,
        i128_: i128::MIN + 9,
        isize_: -42,
        f32_: -0.0,
        f64_: f64::from_bits(0x7ff8_0000_0000_0001),
        flag: true,
        flags: [true, false, true],
        grid: [[1, -2, 3], [-4, 5, -6]],
        line: vec![0.25, -0.5, 1.0],
        boxed: vec![1, 2, 3, 4].into(),
        filter: biquad(0.5),
        bank: vec![biquad(1.0), biquad(2.0), biquad(3.0)],
        fixed: vec![biquad(4.0), biquad(5.0)].into(),
        pair: [biquad(6.0), biquad(7.0)],
        lists: vec![vec![1], vec![2, 3, 4]],
        blocks: vec![[0.25; 64]],
        scratch: vec![9.0; 16],
        name: "running".into(),
    }
}

/// The fields a core carries, floats by their bits.
fn carried(e: &Every) -> String {
    let mut e = e.clone();
    e.scratch.clear();
    e.name.clear();
    format!("{e:?} {:x} {:x}", e.f32_.to_bits(), e.f64_.to_bits())
}

#[test]
fn every_field_type_round_trips_and_skipped_fields_keep_their_default() {
    let donor = running();
    let mut buf = vec![0; 1 << 12];
    let len = copy(&donor, &mut buf).unwrap();
    let mut joiner = Every::default();
    restore(&mut joiner, &buf[..len]).unwrap();
    assert_eq!(carried(&joiner), carried(&donor));
    assert_eq!(joiner.scratch, vec![0.0; 16]);
    assert_eq!(joiner.name, "default");
    // The scalars, then the arrays, take their sizes; each list its
    // length and capacity first, each boxed slice its length; the skipped
    // fields nothing.
    let scalars = 1 + 2 + 4 + 8 + 16 + 8 + 1 + 2 + 4 + 8 + 16 + 8 + 4 + 8 + 1;
    let biquad = 2 * 4 + 5 * 8;
    let lists = 16 + 3 * 4 + 8 + 4 * 4 + 16 + 3 * biquad + 8 + 2 * biquad;
    let nested = 16 + (16 + 1) + (16 + 3);
    let blocks = 16 + 64 * 4;
    let want = scalars + 3 + 6 * 2 + biquad + lists + 2 * biquad + nested + blocks;
    assert_eq!(len, want);
    let capacities = joiner.lists.iter().map(Vec::capacity).collect::<Vec<_>>();
    assert_eq!(capacities, [1, 3], "the donor's, not Default's 4");
}

/// Two delay lines and two tap sets, which `Default` sizes differently.
#[derive(mfdk::Snapshot, Debug, PartialEq)]
pub struct Routed {
    pub lines: Vec<Vec<f32>>,
    pub taps: [Box<[f32]>; 2],
}

impl Default for Routed {
    fn default() -> Routed {
        Routed {
            lines: vec![Vec::with_capacity(4800), Vec::with_capacity(9600)],
            taps: [vec![0.0; 3].into(), vec![0.0; 5].into()],
        }
    }
}

/// Each line's capacity and each tap set's length.
fn shape(r: &Routed) -> (Vec<usize>, [usize; 2]) {
    let lines = r.lines.iter().map(Vec::capacity).collect();
    (lines, r.taps.each_ref().map(|taps| taps.len()))
}

// A routing change on the donor's tick thread swaps the two lines and the
// two tap sets, which moves their allocations without allocating, and
// fills the first line past the capacity Default gave it. The joiner,
// built with Default, takes the donor's content, each line's capacity and
// each tap set's length.
#[test]
fn a_state_whose_lists_were_swapped_restores_exactly() {
    let mut donor = Routed::default();
    donor.lines.swap(0, 1);
    donor.taps.swap(0, 1);
    donor.lines[0].extend((0..6000u16).map(f32::from));
    donor.lines[1].extend([0.5; 100]);
    donor.taps[0].copy_from_slice(&[1.0, 2.0, 3.0, 4.0, 5.0]);
    let mut buf = vec![0; 1 << 16];
    let len = copy(&donor, &mut buf).unwrap();
    let mut joiner = Routed::default();
    restore(&mut joiner, &buf[..len]).unwrap();
    assert_eq!(joiner, donor);
    assert_eq!(shape(&joiner), shape(&donor));
    assert_eq!(shape(&joiner), (vec![9600, 4800], [5, 3]));
}

// The copy is the fields in declaration order: a copy of the fields one
// by one is the same bytes.
#[test]
fn the_copy_is_the_fields_in_declaration_order() {
    let state = biquad(1.5);
    let mut whole = [0; 48];
    assert_eq!(copy(&state, &mut whole), Ok(48));
    let mut parts = [0; 48];
    copy(&state.z, &mut parts[..8]).unwrap();
    copy(&state.coef, &mut parts[8..]).unwrap();
    assert_eq!(whole, parts);
}

#[derive(mfdk::Snapshot, Default, Debug, PartialEq)]
pub struct Tuple(pub u32, #[mfdk(skip)] pub String, pub [u8; 2]);

#[derive(mfdk::Snapshot, Default)]
pub struct Unit;

#[derive(mfdk::Snapshot, Default)]
pub struct AllSkipped {
    #[mfdk(skip)]
    pub plan: Vec<u8>,
}

#[test]
fn tuple_unit_and_all_skipped_structs_derive() {
    let mut buf = [0; 8];
    assert_eq!(copy(&Tuple(7, "x".into(), [1, 2]), &mut buf), Ok(6));
    let mut back = Tuple::default();
    restore(&mut back, &buf[..6]).unwrap();
    assert_eq!(back, Tuple(7, String::new(), [1, 2]));
    assert_eq!(copy(&Unit, &mut []), Ok(0));
    assert_eq!(copy(&AllSkipped { plan: vec![1] }, &mut []), Ok(0));
    assert!(restore(&mut AllSkipped::default(), &[]).is_ok());
    assert!(restore(&mut Unit, &[0]).is_err(), "a byte too many");
}

// `#[mfdk::function]` reaches a function's state as a `Snapshot` only when
// its type derives one, and reports which: run as a program, since the
// attribute adds a test of committed descriptor files to a test crate.
#[test]
fn the_function_attribute_finds_the_snapshot_a_type_derives() {
    trybuild::TestCases::new().pass("tests/pass/function_snapshot.rs");
}

/// A field that records whether its prefault ran.
#[derive(Default, Clone, Copy, Debug, PartialEq)]
struct Touched(bool);

impl mfdk::signal::Snapshot for Touched {
    fn copy(&self, _: &mut mfdk::signal::Writer<'_>) {}

    fn restore(
        &mut self,
        _: &mut mfdk::signal::Reader<'_>,
    ) -> Result<(), mfdk::signal::Undecodable> {
        Ok(())
    }

    fn blank() -> Touched {
        Touched(false)
    }

    fn prefault(&mut self) {
        self.0 = true;
    }
}

#[derive(mfdk::Snapshot, Default)]
struct Prefaulted {
    one: Touched,
    #[mfdk(skip)]
    skipped: Touched,
    list: Vec<Touched>,
    boxed: Box<[Touched]>,
    array: [Touched; 2],
}

// A derived state's prefault reaches every field it copies, and through a
// list, a boxed slice or an array every item, so the replay thread can
// write a handed-off state's spare capacity wherever it lies. A skipped
// field is no part of the copy and is left alone.
#[test]
fn a_prefault_reaches_every_copied_field_and_item() {
    let mut p = Prefaulted {
        list: vec![Touched(false); 3],
        boxed: vec![Touched(false); 2].into_boxed_slice(),
        ..Prefaulted::default()
    };
    mfdk::signal::Snapshot::prefault(&mut p);
    assert!(p.one.0 && !p.skipped.0);
    assert!(p.list.iter().chain(&*p.boxed).chain(&p.array).all(|t| t.0));
}
