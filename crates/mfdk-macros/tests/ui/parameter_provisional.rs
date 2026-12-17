#[derive(mfdk::Parameters)]
pub struct Config {
    #[mfdk(change = key, default = 0, provisional)]
    pub gain: i32,
}

fn main() {}
