use std::collections::HashMap;

#[derive(mfdk::State, Default)]
pub struct S {
    pub levels: HashMap<u8, bool>,
}

fn main() {}
