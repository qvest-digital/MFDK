use std::collections::BTreeMap;

#[derive(mfdk::State)]
pub struct MapByInteger {
    pub names: BTreeMap<u8, u8>,
}

#[derive(mfdk::State)]
pub struct BoundedInteger {
    #[mfdk(max_len = 8)]
    pub level: u8,
}

#[derive(mfdk::State)]
pub struct RangedBool {
    #[mfdk(default = false, range = 0..=1)]
    pub on: bool,
}

fn main() {}
