//! The tick counter's binary: the hard-rt host.

fn main() -> std::process::ExitCode {
    mfdk::run::<mfdk_example_count::Count>()
}
