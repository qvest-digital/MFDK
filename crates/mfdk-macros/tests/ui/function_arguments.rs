#[mfdk::function(name = "gain", compute_version = 1, version = 2)]
pub struct UnknownArgument;

#[mfdk::function(name = "gain", name = "other", compute_version = 1)]
pub struct RepeatedArgument;

fn main() {}
