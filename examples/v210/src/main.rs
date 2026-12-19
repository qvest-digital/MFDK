//! The pass-through's binary: the hard-rt host.

fn main() -> std::process::ExitCode {
    mfdk::run::<mfdk_example_v210::Pass>()
}
