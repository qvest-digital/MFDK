#[derive(mfdk::Parameters)]
pub struct Config {
    #[mfdk(change = key, default = 0, range = 0..=256)]
    pub level: u8,
}

fn main() {}
