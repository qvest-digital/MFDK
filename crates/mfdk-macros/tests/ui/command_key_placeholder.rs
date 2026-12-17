#[derive(mfdk::Commands)]
pub enum Cmd {
    #[mfdk(keys = ["/gain/{ch}"])]
    SetGain { ch: u16, db: i32 },
}

fn main() {}
