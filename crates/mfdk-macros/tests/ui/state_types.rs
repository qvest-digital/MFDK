use std::collections::HashSet;

#[derive(mfdk::State)]
pub struct Hashed {
    pub ids: HashSet<u8>,
}

#[derive(mfdk::State)]
pub struct OptionOfOption {
    pub level: Option<Option<u8>>,
}

#[derive(mfdk::State)]
pub struct OptionRangeOutsideTheType {
    #[mfdk(range = 0..=256)]
    pub level: Option<u8>,
}

#[derive(mfdk::State)]
pub struct RangeBeyondTheVocabulary {
    #[mfdk(range = 0..=9_007_199_254_740_992)]
    pub count: u64,
}

#[derive(mfdk::State)]
pub struct ZeroMaxLen {
    #[mfdk(max_len = 0)]
    pub name: String,
}

#[derive(mfdk::State)]
pub struct HalfOpenRange {
    #[mfdk(range = 0..10)]
    pub level: u8,
}

fn main() {}
