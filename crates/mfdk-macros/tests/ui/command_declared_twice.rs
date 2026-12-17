#[derive(mfdk::Commands)]
pub enum Cmd {
    SetGain { db: i32 },
    #[mfdk(name = "set_gain")]
    Gain { db: i32 },
}

fn main() {}
