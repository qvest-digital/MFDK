#[derive(mfdk::Commands)]
pub enum Cmd {
    #[mfdk(role = engineer)]
    SetGain { db: i32 },
}

fn main() {}
