#[derive(mfdk::Commands)]
pub enum Cmd {
    #[mfdk(prepare = true)]
    SetGain { db: i32 },
}

fn main() {}
