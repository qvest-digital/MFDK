type Level = u8;
type Count = u64;

#[derive(mfdk::State)]
pub struct AliasedRange {
    #[mfdk(range = 0..=15)]
    pub level: Level,
}

#[derive(mfdk::State)]
pub struct PathRange {
    #[mfdk(range = 1..=15)]
    pub level: core::primitive::u8,
}

#[derive(mfdk::State)]
pub struct AliasedDefaultBeyondTheVocabulary {
    #[mfdk(default = 9_007_199_254_740_992)]
    pub count: Count,
}

#[derive(mfdk::State)]
pub struct AliasedRangeBeyondTheVocabulary {
    #[mfdk(default = 0, range = 0..=9_007_199_254_740_992)]
    pub count: Count,
}

fn main() {}
