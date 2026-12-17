#[derive(mfdk::Parameters)]
pub struct Config {
    #[mfdk(change = breaking, default = false)]
    pub redundancy: bool,
}

fn main() {}
