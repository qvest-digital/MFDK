use std::collections::HashMap;

#[derive(mfdk::Snapshot)]
pub enum OnAnEnum {
    A,
}

#[derive(mfdk::Snapshot)]
pub struct Generic<T> {
    pub t: T,
}

#[derive(mfdk::Snapshot)]
#[mfdk(skip)]
pub struct TypeAttribute {
    pub a: u8,
}

#[derive(mfdk::Snapshot)]
pub struct UnknownKey {
    #[mfdk(view = skip)]
    pub a: u8,
}

#[derive(mfdk::Snapshot)]
pub struct SkipWithValue {
    #[mfdk(skip = true)]
    pub a: u8,
}

#[derive(mfdk::Snapshot, Default)]
pub struct NoSnapshotField {
    pub names: HashMap<u8, u8>,
    pub label: (u8, u8),
}

#[derive(mfdk::Snapshot)]
pub struct NoDefault {
    pub a: u8,
}

fn main() {}
