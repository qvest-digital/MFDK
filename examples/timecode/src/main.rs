//! The timecode generator's binary. Until the runtime takes its `main`,
//! it runs golden mode only.

fn main() -> std::process::ExitCode {
    mfdk::golden::main::<mfdk_example_timecode::TcGen>(std::env::args())
}
