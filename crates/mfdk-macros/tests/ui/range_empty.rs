#[derive(mfdk::State, Default)]
pub struct S {
    #[mfdk(range = 2..=1)]
    pub level: u8,
}

fn main() {}
