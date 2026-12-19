//! The view's history on one replica: each change of the view, as the
//! RFC 6902 operations that turn the view before it into the view after,
//! under the cursor of the view it made.
//!
//! ```text
//! base cursor   step 1            step 2                 head
//!   (e, b0, h0) (e, b1, h1, ops1) (e, b2, h2, ops2) ...  view at the last
//! ```
//!
//! A client at the base or at a step's cursor resumes from the steps after
//! it; any other cursor takes a snapshot. The ring keeps the last
//! [`CHANGES`] steps or [`BYTES`] of operations, and the base follows the
//! oldest step it dropped.

use std::collections::VecDeque;

use mfdk_api::Cursor;
use mfdk_replica::entry::CommandId;
use serde_json::{Map, Value, json};

/// The most view changes a ring keeps.
pub const CHANGES: usize = 4096;

/// The most bytes of operations a ring keeps.
pub const BYTES: usize = 8 << 20;

/// One change of the view.
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    /// The cursor of the view it made.
    pub cursor: Cursor,
    /// The operations on the view before it.
    pub ops: Vec<Value>,
    /// The commands whose apply point it is at.
    pub entries: Vec<CommandId>,
    bytes: usize,
}

/// The view's changes on one replica since its base.
pub struct Ring {
    base: Cursor,
    head: Cursor,
    view: Value,
    steps: VecDeque<Step>,
    bytes: usize,
}

impl Ring {
    /// A ring whose base is `view` at `cursor`.
    pub fn new(cursor: Cursor, view: Value) -> Ring {
        Ring {
            base: cursor,
            head: cursor,
            view,
            steps: VecDeque::new(),
            bytes: 0,
        }
    }

    /// The view at the head and its cursor.
    pub fn head(&self) -> (Cursor, &Value) {
        (self.head, &self.view)
    }

    /// Records `view` at `cursor`, past the head, as a step. A view equal
    /// to the head's is a step without operations, so the ring holds
    /// every cursor the replica names.
    pub fn push(&mut self, cursor: Cursor, view: Value, entries: Vec<CommandId>) {
        let ops = diff(&self.view, &view);
        let bytes = ops.iter().map(|op| op.to_string().len()).sum();
        self.steps.push_back(Step {
            cursor,
            ops,
            entries,
            bytes,
        });
        self.bytes += bytes;
        while self.steps.len() > CHANGES || self.bytes > BYTES {
            let old = self.steps.pop_front().expect("past the bound");
            self.bytes -= old.bytes;
            self.base = old.cursor;
        }
        self.head = cursor;
        self.view = view;
    }

    /// The steps after `cursor`, if the ring holds it: its base or a step
    /// at that boundary with that hash.
    pub fn since(&self, cursor: &Cursor) -> Option<Vec<Step>> {
        if *cursor == self.base {
            return Some(self.steps.iter().cloned().collect());
        }
        let i = self.steps.iter().position(|s| s.cursor == *cursor)?;
        Some(self.steps.iter().skip(i + 1).cloned().collect())
    }
}

/// The operations that turn `from` into `to`: per key of two objects in
/// key order, per index of two arrays of one length, and a `replace` of
/// anything else that differs.
pub fn diff(from: &Value, to: &Value) -> Vec<Value> {
    let mut ops = Vec::new();
    walk(from, to, &mut String::new(), &mut ops);
    ops
}

fn walk(from: &Value, to: &Value, path: &mut String, ops: &mut Vec<Value>) {
    match (from, to) {
        (Value::Object(a), Value::Object(b)) => objects(a, b, path, ops),
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            for (i, (x, y)) in a.iter().zip(b).enumerate() {
                within(path, &i.to_string(), |path| walk(x, y, path, ops));
            }
        }
        _ if from != to => ops.push(json!({"op": "replace", "path": path, "value": to})),
        _ => {}
    }
}

fn objects(
    a: &Map<String, Value>,
    b: &Map<String, Value>,
    path: &mut String,
    ops: &mut Vec<Value>,
) {
    let mut keys: Vec<&String> = a.keys().chain(b.keys()).collect();
    keys.sort();
    keys.dedup();
    for key in keys {
        within(path, key, |path| match (a.get(key), b.get(key)) {
            (Some(x), Some(y)) => walk(x, y, path, ops),
            (Some(_), None) => ops.push(json!({"op": "remove", "path": path})),
            (None, Some(y)) => ops.push(json!({"op": "add", "path": path, "value": y})),
            (None, None) => {}
        });
    }
}

/// Runs `f` on `path` extended by the RFC 6901 reference token `token`.
fn within(path: &mut String, token: &str, f: impl FnOnce(&mut String)) {
    let len = path.len();
    path.push('/');
    path.push_str(&token.replace('~', "~0").replace('/', "~1"));
    f(path);
    path.truncate(len);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Applies the `add`, `remove` and `replace` operations `ops` to `v`.
    fn apply(v: &mut Value, ops: &[Value]) {
        for op in ops {
            let path = op["path"].as_str().unwrap();
            if path.is_empty() {
                *v = op["value"].clone();
                continue;
            }
            let (parent, last) = path.rsplit_once('/').unwrap();
            let last = last.replace("~1", "/").replace("~0", "~");
            let target = v.pointer_mut(parent).unwrap();
            match (op["op"].as_str().unwrap(), target) {
                ("remove", Value::Object(m)) => {
                    m.remove(&last);
                }
                (_, Value::Object(m)) => {
                    m.insert(last, op["value"].clone());
                }
                (_, Value::Array(a)) => a[last.parse::<usize>().unwrap()] = op["value"].clone(),
                (_, other) => panic!("no container at {parent}: {other}"),
            }
        }
    }

    // The operations turn the view before into the view after, whatever
    // changed: a key added, removed or replaced, an escaped key, an array
    // of the same or another length, and the whole view.
    #[test]
    fn the_operations_turn_one_view_into_the_other() {
        let from = json!({"state": {"a": 1, "b/c": [1, 2], "d~": {"x": true}, "gone": 0},
                          "io": {"list": [1, 2]}});
        let to = json!({"state": {"a": 2, "b/c": [1, 3], "d~": {"x": false}, "new": "n"},
                        "io": {"list": [1, 2, 3]}});
        let ops = diff(&from, &to);
        let mut v = from.clone();
        apply(&mut v, &ops);
        assert_eq!(v, to);
        assert!(ops.contains(&json!({"op": "replace", "path": "/state/b~1c/1", "value": 3})));
        assert!(ops.contains(&json!({"op": "replace", "path": "/state/d~0/x", "value": false})));
        assert!(ops.contains(&json!({"op": "remove", "path": "/state/gone"})));
        assert_eq!(diff(&to, &to), Vec::<Value>::new());
        assert_eq!(
            diff(&json!(1), &json!({"a": 1})),
            [json!({"op": "replace", "path": "", "value": {"a": 1}})]
        );
    }

    fn cursor(at: u64, hash: u64) -> Cursor {
        Cursor { epoch: 7, at, hash }
    }

    // A client at the base or at a step resumes with the steps after it,
    // a view equal to the head's included; a hash the ring does not hold
    // at that boundary, a boundary between steps and one before the base
    // take a snapshot.
    #[test]
    fn a_held_cursor_resumes_and_any_other_takes_a_snapshot() {
        let mut ring = Ring::new(cursor(10, 1), json!({"v": 0}));
        ring.push(cursor(20, 2), json!({"v": 1}), Vec::new());
        ring.push(cursor(30, 2), json!({"v": 1}), Vec::new());
        ring.push(cursor(40, 3), json!({"v": 2}), Vec::new());
        let at = |c| {
            ring.since(&c)
                .map(|s| s.iter().map(|s| s.cursor.at).collect::<Vec<_>>())
        };
        assert_eq!(at(cursor(10, 1)), Some(vec![20, 30, 40]));
        assert_eq!(at(cursor(20, 2)), Some(vec![30, 40]));
        assert_eq!(at(cursor(40, 3)), Some(vec![]));
        assert_eq!(
            ring.since(&cursor(20, 2)).unwrap()[0].ops,
            Vec::<Value>::new()
        );
        for other in [cursor(20, 9), cursor(25, 2), cursor(5, 1)] {
            assert_eq!(ring.since(&other), None, "{other:?}");
        }
        assert_eq!(ring.head(), (cursor(40, 3), &json!({"v": 2})));
    }

    // Past its bound the ring drops its oldest step and its base follows,
    // so a cursor before that takes a snapshot.
    #[test]
    fn past_its_bound_the_ring_drops_the_oldest_step() {
        let mut ring = Ring::new(cursor(0, 0), json!(0));
        for i in 1..=CHANGES as u64 + 1 {
            ring.push(cursor(i, i), json!(i), Vec::new());
        }
        assert_eq!(ring.since(&cursor(0, 0)), None);
        assert_eq!(ring.since(&cursor(1, 1)).map(|s| s.len()), Some(CHANGES));
        let mut big = Ring::new(cursor(0, 0), json!(""));
        let text = "x".repeat(BYTES / 2);
        for i in 1..=3 {
            big.push(cursor(i, i), json!(format!("{i}{text}")), Vec::new());
        }
        assert_eq!(big.since(&cursor(1, 1)), None);
        assert_eq!(big.since(&cursor(2, 2)).map(|s| s.len()), Some(1));
    }
}
