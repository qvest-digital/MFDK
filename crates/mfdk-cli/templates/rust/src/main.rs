//! {{name}}'s binary: the hard-rt host.

fn main() -> std::process::ExitCode {
    mfdk::run::<{{crate}}::Counter>()
}
