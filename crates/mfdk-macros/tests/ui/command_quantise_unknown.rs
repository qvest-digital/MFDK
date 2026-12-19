#[derive(mfdk::Commands)]
pub enum Cmd {
    #[mfdk(quantise = exact)]
    SetGain { db: i32 },
}

fn main() {}
