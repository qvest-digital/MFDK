#[derive(mfdk::Parameters)]
pub struct Config {
    #[mfdk(change = breaking, default = false)]
    pub timing: bool,
}

fn main() {}
