//! The gain's binary: the hard-rt host.

fn main() -> std::process::ExitCode {
    mfdk::run::<mfdk_example_gain::Gain>()
}
