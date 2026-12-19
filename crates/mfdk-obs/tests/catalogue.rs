//! The log's events as the catalogue names them, the reference documents
//! them and the runtime writes them.

use std::path::Path;

use mfdk_obs::log::events;

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

// Every event of the catalogue has a row in the reference's table, and
// every row names an event of the catalogue.
#[test]
fn the_reference_documents_each_event() {
    let doc =
        std::fs::read_to_string(Path::new(ROOT).join("docs/reference/observability.md")).unwrap();
    let table = doc.split("| event | level | when |").nth(1).unwrap();
    let documented: Vec<&str> = table
        .lines()
        .skip(2)
        .take_while(|l| l.starts_with('|'))
        .flat_map(|l| l.split('|').nth(1).unwrap().split('`').skip(1).step_by(2))
        .collect();
    let catalogued: Vec<&str> = events::ALL.iter().map(|e| e.id).collect();
    for id in &catalogued {
        assert!(documented.contains(id), "{id} is not documented");
    }
    for id in &documented {
        assert!(catalogued.contains(id), "{id} is not in the catalogue");
    }
}

// The runtime and the replica write their log through the catalogue
// only: a line on stderr would be neither JSON nor rate limited.
#[test]
fn the_runtime_writes_no_line_of_its_own() {
    for dir in ["crates/mfdk-runtime/src", "crates/mfdk-replica/src"] {
        for entry in std::fs::read_dir(Path::new(ROOT).join(dir)).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            for (n, line) in text.lines().enumerate() {
                let code = line.split("//").next().unwrap();
                for banned in ["eprintln!", "eprint!", "println!", "print!"] {
                    assert!(
                        !code.contains(banned),
                        "{}:{}: {banned}",
                        path.display(),
                        n + 1
                    );
                }
            }
        }
    }
}

// describe refuses a function named after a subsystem of the catalogue,
// whose events `<function>.<name>` would share an id with the runtime's.
#[test]
fn describe_reserves_every_subsystem_of_the_catalogue() {
    use mfdk_describe::describe::RESERVED_FUNCTION_NAMES;
    for event in events::ALL {
        let subsystem = event.id.split('.').next().unwrap();
        assert!(RESERVED_FUNCTION_NAMES.contains(&subsystem), "{}", event.id);
    }
}
