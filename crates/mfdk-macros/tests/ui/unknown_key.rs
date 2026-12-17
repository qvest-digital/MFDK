#[derive(mfdk::State, Default)]
pub struct S {
    #[mfdk(maxlen = 4)]
    pub level: u8,
}

fn main() {}
