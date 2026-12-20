//! The probe's binary: the hard-rt host.

fn main() -> std::process::ExitCode {
    mfdk::run::<mfdk_example_probe::Probe>()
}
