#[derive(mfdk::Parameters)]
pub struct Config {
    #[mfdk(change = live, default = 0)]
    pub gain: i32,
}

fn main() {}
