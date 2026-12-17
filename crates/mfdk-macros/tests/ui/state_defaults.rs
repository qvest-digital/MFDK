use mfdk::{FlowId, Rational};

#[derive(mfdk::State)]
pub struct ZeroOutsideRange {
    #[mfdk(range = 1..=15)]
    pub level: u8,
}

#[derive(mfdk::State)]
pub struct DefaultOutsideRange {
    #[mfdk(default = 100, range = 0..=10)]
    pub level: u8,
}

#[derive(mfdk::State)]
pub struct DefaultBeyondTheVocabulary {
    #[mfdk(default = 9_007_199_254_740_992)]
    pub count: u64,
}

#[derive(mfdk::State)]
pub struct DefaultTooLong {
    #[mfdk(max_len = 2, default = "abc")]
    pub name: String,
}

#[derive(mfdk::State)]
pub struct MalformedRational {
    #[mfdk(default = "fifty")]
    pub rate: Rational,
}

#[derive(mfdk::State)]
pub struct MalformedId {
    #[mfdk(default = "not-an-id")]
    pub flow: FlowId,
}

fn main() {}
