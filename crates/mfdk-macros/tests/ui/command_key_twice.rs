#[derive(mfdk::Commands)]
pub enum Cmd {
    #[mfdk(keys = ["/gain", "/gain"])]
    SetGain { db: i32 },
}

fn main() {}
