#[derive(mfdk::Parameters)]
pub struct Config {
    #[mfdk(change = breaking, default = false)]
    pub metrics: bool,
}

fn main() {}
