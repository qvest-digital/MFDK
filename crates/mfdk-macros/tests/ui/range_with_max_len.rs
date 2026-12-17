#[derive(mfdk::State, Default)]
pub struct S {
    #[mfdk(range = 0..=4, max_len = 4)]
    pub level: u8,
}

fn main() {}
