//! The target triple the binary is built for, which enters the
//! compatibility key.

fn main() {
    let target = std::env::var("TARGET").expect("cargo sets TARGET for a build script");
    println!("cargo:rustc-env=MFDK_TARGET={target}");
}
