//! The engine binary of the pass-through in [`slow`]. With `--lock
//! <path>` it writes its lock there and prints its descriptor digest, for
//! the test that spawns it: built into a test, `slow` would also bring the
//! check of the crate's committed descriptor, which is not its own.

#[path = "slow.rs"]
mod slow;

use mfdk::__private::mfdk_describe::{descriptor, jcs};

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if let [_, flag, path] = &args[..]
        && flag == "--lock"
    {
        let bytes = jcs::to_vec(&descriptor::descriptor::<slow::Slow>().unwrap()).unwrap();
        let lock = descriptor::lock(&bytes, &Default::default()).unwrap();
        std::fs::write(path, jcs::to_vec(&lock).unwrap()).unwrap();
        println!("{}", descriptor::sha256(&bytes));
        return std::process::ExitCode::SUCCESS;
    }
    mfdk::run::<slow::Slow>()
}
