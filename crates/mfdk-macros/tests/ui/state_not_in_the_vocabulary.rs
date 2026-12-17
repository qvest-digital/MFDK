use std::collections::BTreeSet;

#[derive(mfdk::State)]
pub struct Usize {
    pub count: usize,
}

#[derive(mfdk::State)]
pub struct SetOfBool {
    pub flags: BTreeSet<bool>,
}

#[derive(mfdk::State)]
pub enum Wipe {
    Cut,
    Mix,
}

#[derive(mfdk::State)]
pub struct WithoutDefault {
    pub wipe: Wipe,
}

fn main() {}
