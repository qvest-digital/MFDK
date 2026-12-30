//! What a test logs, read from the standard output of a process of its own.

use std::process::Command;

use serde_json::Value;

/// Records in the order written, each with every field it carries.
pub struct Logged(pub Vec<Value>);

/// Called first in the test `name`, its full path: runs that test alone in
/// a process of its own, an ignored one too, and returns what it logged,
/// once it ran and passed. `None` in that process, where the test goes on.
pub fn logged(name: &str) -> Option<Logged> {
    const CHILD: &str = "MFDK_LOGGED_CHILD";
    if std::env::var_os(CHILD).is_some_and(|of| of == name) {
        return None;
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--include-ignored"])
        .env(CHILD, name)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let errors = String::from_utf8_lossy(&out.stderr);
    // One write of the harness: a record of a thread left behind can split
    // the line before it.
    let passed = text.contains(". 1 passed; 0 failed;");
    assert!(out.status.success() && passed, "{text}{errors}");
    Some(Logged::read(&text))
}

impl Logged {
    /// The records in `stdout`, what a test's process wrote.
    pub fn read(stdout: &str) -> Logged {
        // The harness starts a line of its own that the first record ends.
        let records = stdout
            .lines()
            .filter_map(|l| l.find('{').map(|at| &l[at..]));
        let records = records.filter_map(|l| serde_json::from_str(l).ok());
        Logged(records.collect())
    }

    /// The message and the event's own fields of each record of `event`.
    pub fn of(&self, event: &str) -> Vec<Value> {
        let mut records = self.0.clone();
        records.retain(|r| r["event"] == event);
        for r in records.iter_mut().filter_map(Value::as_object_mut) {
            r.retain(|k, _| !["ts", "level", "event", "kind"].contains(&k.as_str()));
        }
        records
    }
}
