#[derive(mfdk::State)]
pub enum Mode {
    Free { at: u64 },
    Locked,
}

fn main() {}
