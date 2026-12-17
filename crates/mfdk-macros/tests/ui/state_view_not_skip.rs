#[derive(mfdk::State, Default)]
pub struct S {
    #[mfdk(view = hide)]
    pub level: u8,
}

fn main() {}
