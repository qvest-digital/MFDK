//! The library's SONAME carries the ABI major, as `mfdk.h` declares it.
//! The C functions the Rust tests run are built into a static library of
//! their own, which only the tests link.

fn main() {
    let header = std::fs::read_to_string("include/mfdk.h").expect("include/mfdk.h");
    let major = header
        .lines()
        .find_map(|l| l.strip_prefix("#define MFDK_ABI_MAJOR "))
        .expect("mfdk.h defines MFDK_ABI_MAJOR")
        .trim();
    println!("cargo::rerun-if-changed=include/mfdk.h");
    println!("cargo::rerun-if-changed=tests/fixture/fixture.c");
    println!("cargo::rustc-cdylib-link-arg=-Wl,-soname,libmfdk.so.{major}");

    // Every function of the bindings, for the signature check in lib.rs.
    let bindings = std::fs::read_to_string("src/bindings.rs").expect("src/bindings.rs");
    let names: Vec<&str> = bindings
        .split("pub fn ")
        .skip(1)
        .filter_map(|rest| rest.split('(').next())
        .filter(|name| name.starts_with("mfdk_"))
        .collect();
    let out = std::env::var("OUT_DIR").expect("OUT_DIR");
    std::fs::write(
        format!("{out}/signatures.rs"),
        format!("same!({})\n", names.join(", ")),
    )
    .expect("signatures.rs");
    println!("cargo::rerun-if-changed=src/bindings.rs");

    let fixtures = ["tests/c/tcgen.c", "tests/fixture/fixture.c"];
    for f in fixtures {
        println!("cargo::rerun-if-changed={f}");
    }
    println!("cargo::rerun-if-changed=tests/c/tcgen.h");
    cc::Build::new()
        .files(fixtures)
        .include("include")
        .flag("-ffp-contract=off")
        .cargo_metadata(false)
        .compile("mfdk_c_fixture");
    println!("cargo::rustc-link-search=native={out}");
}
