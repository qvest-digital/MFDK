use std::collections::HashMap;

#[derive(mfdk::State)]
pub struct S {
    pub levels: HashMap<u8, bool>,
}

fn main() {}
