#[derive(mfdk::Commands)]
pub enum Cmd {
    #[mfdk(effect = ramp)]
    SetGain { db: i32 },
}

fn main() {}
