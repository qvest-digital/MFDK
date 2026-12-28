//! Every file beside this one, in one binary: cargo runs test binaries one
//! after the other, and the longest test of each left the other cores idle.

mod class3;
mod clock;
mod decisions;
mod departures;
mod faults;
mod fence;
mod halts;
mod install;
mod last_sound;
mod latency;
mod memory;
mod outage;
mod resize;
mod retries;
mod roads;
mod rolls;
mod starts;
mod state;
mod wrong;

// A file without its line above would never run.
#[test]
fn every_file_is_a_module() {
    for file in std::fs::read_dir("tests").unwrap() {
        let name = file.unwrap().file_name().into_string().unwrap();
        let module = format!("mod {};", name.trim_end_matches(".rs"));
        let listed = include_str!("main.rs").lines().any(|l| l == module);
        assert!(name == "main.rs" || listed, "{name}");
    }
}
