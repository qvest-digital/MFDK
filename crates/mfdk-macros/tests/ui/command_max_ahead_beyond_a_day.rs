#[derive(mfdk::Commands)]
pub enum Cmd {
    #[mfdk(timing(max_ahead_ms = 86_400_001))]
    SetGain { db: i32 },
}

fn main() {}
