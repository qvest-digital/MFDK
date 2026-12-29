//! The log's events as `events::ALL` names them, the reference documents
//! them and the runtime writes them.

use std::path::Path;

use mfdk_obs::log::events;

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

// Every event of the list has a row in the reference's table with its
// level, and every row names an event of the list.
#[test]
fn the_reference_documents_each_event() {
    let doc =
        std::fs::read_to_string(Path::new(ROOT).join("docs/reference/observability.md")).unwrap();
    let table = doc.split("| event | level | when |").nth(1).unwrap();
    let mut documented = Vec::new();
    for row in table.lines().skip(2).take_while(|l| l.starts_with('|')) {
        let cells: Vec<&str> = row.split('|').collect();
        let ids = cells[1].split('`').skip(1).step_by(2);
        let levels = cells[2].trim().split(", ").cycle();
        documented.extend(ids.zip(levels));
    }
    let listed: Vec<_> = (events::ALL.iter())
        .map(|e| (e.id, e.level.name()))
        .collect();
    for event in &listed {
        assert!(documented.contains(event), "{event:?} is not documented");
    }
    for event in &documented {
        assert!(listed.contains(event), "{event:?} is not in events::ALL");
    }
}

// The runtime, the replica, the witness and the C ABI write their log
// through the listed events only: a line on stderr would be neither JSON nor
// rate limited.
#[test]
fn the_runtime_writes_no_line_of_its_own() {
    let mut dirs: Vec<_> = [
        "crates/mfdk-runtime/src",
        "crates/mfdk-replica/src",
        "crates/mfdk-witness/src",
        "crates/mfdk-c/src",
    ]
    .map(|dir| Path::new(ROOT).join(dir))
    .into();
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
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

// describe refuses a function named after a subsystem of the list,
// whose events `<function>.<name>` would share an id with the runtime's.
// A function name is a DNS label, so a subsystem with `_` cannot be one.
#[test]
fn describe_reserves_every_subsystem_of_the_events() {
    use mfdk_describe::describe::RESERVED_FUNCTION_NAMES;
    for event in events::ALL {
        let subsystem = event.id.split('.').next().unwrap();
        if subsystem.contains('_') {
            continue;
        }
        assert!(RESERVED_FUNCTION_NAMES.contains(&subsystem), "{}", event.id);
    }
}

// The labels a scrape sets: the target labels of the chart's
// ServiceMonitor, and those Prometheus sets itself.
fn scrape_labels() -> Vec<String> {
    let chart = Path::new(ROOT).join("chart/mfdk-chart/templates/_optional.tpl");
    let chart = std::fs::read_to_string(chart).unwrap();
    let mut labels: Vec<String> = chart
        .match_indices("targetLabel: ")
        .map(|(i, m)| {
            chart[i + m.len()..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect()
        })
        .collect();
    assert!(!labels.is_empty(), "the chart sets no target label");
    let prometheus = [
        "namespace",
        "pod",
        "service",
        "endpoint",
        "container",
        "instance",
        "job",
    ];
    labels.extend(prometheus.map(String::from));
    labels
}

// A series label named as a scrape label is renamed `exported_<label>`
// at the scrape, so a rule or a panel reading it reads the target's.
#[test]
fn no_series_label_is_one_the_scrape_sets() {
    let scrape = scrape_labels();
    for spec in &mfdk_obs::metrics::schema().series {
        for label in spec.labels.keys() {
            assert!(!scrape.contains(label), "{}: {label}", spec.name);
        }
    }
}

fn strings(v: &serde_json::Value, out: &mut String) {
    match v {
        serde_json::Value::String(s) => {
            out.push_str(s);
            out.push('\n');
        }
        serde_json::Value::Array(a) => a.iter().for_each(|v| strings(v, out)),
        serde_json::Value::Object(o) => o.values().for_each(|v| strings(v, out)),
        _ => {}
    }
}

// The shipped alert rules and dashboard name only series of the schema,
// select only labels and values the schema gives those series, and group
// only by labels a series or the scrape carries, so a renamed or removed
// series or value cannot leave a rule that never fires.
#[test]
fn the_rules_and_the_dashboard_name_series_of_the_schema() {
    let schema = mfdk_obs::metrics::schema();
    let scrape = scrape_labels();
    let spec = |name: &str| {
        let base = ["_bucket", "_sum", "_count"]
            .iter()
            .find_map(|s| name.strip_suffix(s))
            .unwrap_or(name);
        schema
            .series
            .iter()
            .find(|s| s.name == name || s.name == base)
    };
    for file in [
        "alerts/mfdk.rules.yaml",
        "alerts/mfdk.rules.test.yaml",
        "dashboards/mfdk-function.json",
    ] {
        let mut text = std::fs::read_to_string(Path::new(ROOT).join(file)).unwrap();
        if file.ends_with(".json") {
            let v: serde_json::Value =
                serde_json::from_str(&text).unwrap_or_else(|e| panic!("{file}: {e}"));
            text.clear();
            strings(&v, &mut text);
        }
        let mut named = 0;
        for (i, _) in text.match_indices("mfdk_") {
            let name: String = text[i..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            let spec = spec(&name).unwrap_or_else(|| panic!("{file}: {name} is not in the schema"));
            named += 1;
            let Some(rest) = text[i + name.len()..].strip_prefix('{') else {
                continue;
            };
            for matcher in rest[..rest.find('}').unwrap()].split(',') {
                let Some((label, value)) = matcher.split_once('=') else {
                    continue;
                };
                let label = label.trim().trim_end_matches('!');
                // `le` is a histogram's bucket bound.
                if label == "le" || scrape.iter().any(|l| l == label) {
                    continue;
                }
                let set = spec.labels.get(label);
                let set = set.unwrap_or_else(|| panic!("{file}: {name} has no label {label}"));
                let value = value.trim().trim_start_matches('~').trim_matches('"');
                if let Some(values) = set.as_array() {
                    for value in value.split('|') {
                        assert!(
                            values.iter().any(|v| v == value),
                            "{file}: {name}: {label} is never {value}"
                        );
                    }
                }
            }
        }
        assert!(named > 0, "{file} names no series");
        for (i, m) in text.match_indices("by (") {
            let rest = &text[i + m.len()..];
            for label in rest[..rest.find(')').unwrap()].split(',') {
                let label = label.trim();
                // A rule can make a label of its own.
                let known = label == "le"
                    || text.contains(&format!(r#""{label}", "$1""#))
                    || scrape.iter().any(|l| l == label)
                    || schema.series.iter().any(|s| s.labels.contains_key(label));
                assert!(known, "{file}: by {label}");
            }
        }
    }
}
