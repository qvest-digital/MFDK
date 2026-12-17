#[derive(mfdk::Parameters)]
pub struct Config {
    #[mfdk(change = key)]
    pub gain: i32,
}

fn main() {}
