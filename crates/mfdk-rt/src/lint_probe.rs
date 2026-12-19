//! One use of every entry of `clippy.toml`, built only with
//! `--cfg mfdk_lint_probe`. `.github/scripts/lint_probes.py` checks that
//! clippy flags each one here, so an entry whose path stops resolving
//! fails CI instead of passing silently.

pub fn probe() {
    let _ = std::sync::Mutex::<u8>::lock;
    let _ = std::sync::RwLock::<u8>::read;
    let _ = std::sync::RwLock::<u8>::write;
    let _ = std::sync::Condvar::wait::<u8>;
    let _ = std::sync::Condvar::wait_while::<u8, fn(&mut u8) -> bool>;
    let _ = std::sync::Condvar::wait_timeout::<u8>;
    #[expect(
        deprecated,
        reason = "clippy.toml denies deprecated std items too, so the probe names them"
    )]
    let _ = std::sync::Condvar::wait_timeout_ms::<u8>;
    let _ = std::sync::Condvar::wait_timeout_while::<u8, fn(&mut u8) -> bool>;
    let _ = std::sync::Barrier::wait;
    let _ = std::sync::Once::call_once::<fn()>;
    let _ = std::sync::OnceLock::<u8>::get_or_init::<fn() -> u8>;
    let _ = std::sync::OnceLock::<u8>::wait;
    let _ = std::sync::LazyLock::<u8>::force;
    let _ = std::sync::mpsc::Receiver::<u8>::recv;
    let _ = std::sync::mpsc::Receiver::<u8>::recv_timeout;
    let _ = std::thread::sleep;
    let _ = std::thread::park;
    let _ = std::thread::park_timeout;
    let _ = std::thread::yield_now;
    let _ = std::thread::JoinHandle::<u8>::join;
    let _ = libc::sleep;
    let _ = libc::usleep;
    let _ = libc::nanosleep;
    let _ = libc::clock_nanosleep;
    let _ = libc::sched_yield;
    let _ = libc::stat;
    let _ = libc::fstat;
    let _ = libc::futimens;
    let _ = std::fs::metadata::<&str>;
    let _ = mfdk_mxl::domain::Domain::reader;
    let _ = mfdk_mxl::domain::Domain::grain_writer;
    let _ = mfdk_mxl::domain::Domain::sample_writer;
    let _ = mfdk_mxl::domain::Domain::flow_def;
    let _ = mfdk_mxl::domain::Domain::collect_stale;
    let _ = |r: &mfdk_mxl::read::Reader<'_, '_>| r.history(|_| {});
    let _ = <u8 as ToString>::to_string;
    let _ = format!("{}", 1);
    println!();
    eprintln!();
    let _: Option<std::sync::Mutex<u8>> = None;
    let _: Option<std::sync::RwLock<u8>> = None;
    let _: Option<std::sync::Condvar> = None;
    let _: Option<std::sync::Barrier> = None;
}
