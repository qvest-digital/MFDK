//! What a dry run reports and what a bless writes.
//!
//! A dry run compares the rows computed now with the tree's rows and with
//! the rows at the merge base with the default branch, which tells a row
//! of this branch from a merged one. A [`determinism_fault`] takes precedence
//! even for a merged row. The CLI exits 1 and the code needs a fix.
//! Only other differences have a golden class:
//!
//! | class | the row | cleared by |
//! |---|---|---|
//! | missed bless | is missing; is this branch's and differs from a result of its kind; is this branch's at versions the build no longer computes; or is no longer produced | `mfdk bless`; `mfdk bless --prune` |
//! | emulation mismatch | is this branch's, emulated, and differs from the native result | `mfdk bless --from-ci` |
//! | unintended change | is merged and differs from the native result, or was changed in the tree | fixing the code, or a version bump |
//!
//! An emulated result that differs from a merged or a native row is a
//! [`note`](notes), never a finding: emulation decides no row a native
//! run computed. A bless writes rows of this branch only: it refuses a
//! native result that differs from a merged row of the same key. An
//! intentional content change needs a version bump (exit 3).
//!
//! ```
//! use mfdk_golden::check::{self, Class, Matrix};
//! use mfdk_golden::{Key, Row, Table};
//!
//! let key = Key::new("jam", "x86_64-unknown-linux-gnu", [1, 1, 1]);
//! let result = Row::new(key.clone(), [("timecode", "1f")], "2e");
//! let matrix = Matrix::new(["jam"], &["x86_64-unknown-linux-gnu"]);
//! let (mut tree, base) = (Table::default(), Table::default());
//! let found = check::check(&[result.clone()], &[], &tree, &base, &matrix);
//! assert_eq!(found[0].class, Class::MissedBless);
//! let blessed = check::bless(&[result], &mut tree, &base).unwrap();
//! assert_eq!(blessed.written, [key]);
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::{Key, Row, Table};

/// The kind of a difference, as a dry run names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    MissedBless,
    EmulationMismatch,
    UnintendedChange,
}

impl fmt::Display for Class {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Class::MissedBless => "missed bless",
            Class::EmulationMismatch => "emulation mismatch",
            Class::UnintendedChange => "unintended change",
        })
    }
}

/// Why a row has its class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// No row at the key.
    NoRow,
    /// A row of this branch that differs from a result of its kind,
    /// native or emulated.
    Stale,
    /// A row of this branch at versions the build no longer computes.
    OtherVersion,
    /// A row whose scenario or triple the build no longer produces.
    NotProduced,
    /// An emulated row of this branch that differs from the native result.
    Emulated,
    /// A merged row that differs from the result.
    Changed,
    /// A merged row the tree changed or dropped.
    Edited,
}

/// One difference a dry run reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub class: Class,
    pub key: Key,
    pub reason: Reason,
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = match self.reason {
            Reason::NoRow => "no row; run `mfdk bless`",
            Reason::Stale => "the row differs from this build's result; run `mfdk bless`",
            Reason::OtherVersion => {
                "this branch's row, at versions the build no longer computes; run `mfdk bless`"
            }
            Reason::NotProduced => {
                "the build no longer produces this row; run `mfdk bless --prune`"
            }
            Reason::Emulated => {
                "the emulated row differs from the native result; run `mfdk bless --from-ci`"
            }
            Reason::Changed => {
                "a merged row differs from this build's result; fix the code or raise the compute or state version"
            }
            Reason::Edited => "a merged row was changed or removed; restore it",
        };
        write!(f, "{}: {}: {what}", self.class, self.key)
    }
}

/// The scenarios and target triples a build produces rows for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Matrix(BTreeSet<(String, String)>);

impl Matrix {
    /// Every scenario of `scenarios` on every triple of `triples`.
    pub fn new<'a>(scenarios: impl IntoIterator<Item = &'a str>, triples: &[&str]) -> Matrix {
        let mut pairs = BTreeSet::new();
        for scenario in scenarios {
            for triple in triples {
                pairs.insert((scenario.to_owned(), (*triple).to_owned()));
            }
        }
        Matrix(pairs)
    }

    /// Whether the build produces rows of the key's scenario and triple,
    /// at whatever versions.
    pub fn produces(&self, key: &Key) -> bool {
        self.0.contains(&(key.scenario.clone(), key.triple.clone()))
    }
}

/// The differences between the rows computed now, `native` on this host
/// and `emulated` under emulation, and the rows of the tree, `committed`,
/// and of the merge base, `base`. One finding per key, a merged row's
/// first. Check [`determinism_fault`] separately. A conflicting native
/// replay has no golden class and cannot be cleared by blessing.
pub fn check(
    native: &[Row],
    emulated: &[Row],
    committed: &Table,
    base: &Table,
    matrix: &Matrix,
) -> Vec<Finding> {
    let mut found: BTreeMap<Key, Finding> = BTreeMap::new();
    let mut add = |key: &Key, class, reason| {
        found.entry(key.clone()).or_insert(Finding {
            class,
            key: key.clone(),
            reason,
        });
    };
    for merged in base.rows() {
        if matrix.produces(&merged.key) && committed.get(&merged.key) != Some(merged) {
            add(&merged.key, Class::UnintendedChange, Reason::Edited);
        }
    }
    for result in native {
        // The determinism check reports this separately, with no bless remedy.
        if determinism_fault(result, committed, base) {
            continue;
        }
        let (class, reason) = match committed.get(&result.key) {
            None => (Class::MissedBless, Reason::NoRow),
            Some(row) if row.same_hashes(result) => continue,
            Some(_) if base.get(&result.key).is_some() => {
                (Class::UnintendedChange, Reason::Changed)
            }
            Some(row) if row.emulated => (Class::EmulationMismatch, Reason::Emulated),
            Some(_) => (Class::MissedBless, Reason::Stale),
        };
        add(&result.key, class, reason);
    }
    for result in emulated {
        match committed.get(&result.key) {
            None => add(&result.key, Class::MissedBless, Reason::NoRow),
            Some(row) if row.emulated && !row.same_hashes(result) && !merged(base, row) => {
                add(&result.key, Class::MissedBless, Reason::Stale)
            }
            Some(_) => {}
        }
    }
    let computed: BTreeSet<(&str, &str)> = native
        .iter()
        .chain(emulated)
        .map(|r| (r.key.scenario.as_str(), r.key.triple.as_str()))
        .collect();
    for row in committed.rows() {
        if !matrix.produces(&row.key) {
            add(&row.key, Class::MissedBless, Reason::NotProduced);
        } else if other_version(row, native, emulated, base, &computed) {
            add(&row.key, Class::MissedBless, Reason::OtherVersion);
        }
    }
    found.into_values().collect()
}

fn merged(base: &Table, row: &Row) -> bool {
    base.get(&row.key).is_some()
}

/// Whether `row` is this branch's, of a scenario and triple this run
/// computed, at versions no result has.
fn other_version(
    row: &Row,
    native: &[Row],
    emulated: &[Row],
    base: &Table,
    computed: &BTreeSet<(&str, &str)>,
) -> bool {
    !merged(base, row)
        && computed.contains(&(row.key.scenario.as_str(), row.key.triple.as_str()))
        && !native.iter().chain(emulated).any(|r| r.key == row.key)
}

/// The emulated results that differ from a merged or a native row: notes,
/// neither a finding nor written, since emulation decides no row a native
/// run computed.
pub fn notes(emulated: &[Row], committed: &Table, base: &Table) -> Vec<Key> {
    emulated
        .iter()
        .filter(|r| {
            committed
                .get(&r.key)
                .is_some_and(|row| (!row.emulated || merged(base, row)) && !row.same_hashes(r))
        })
        .map(|r| r.key.clone())
        .collect()
}

/// The merged rows the tree pruned: no longer produced and gone. Not a
/// difference, but a change a review reads.
pub fn pruned(committed: &Table, base: &Table, matrix: &Matrix) -> Vec<Key> {
    base.rows()
        .filter(|row| !matrix.produces(&row.key) && committed.get(&row.key).is_none())
        .map(|row| row.key.clone())
        .collect()
}

/// A bless refused: merged rows or native replays conflict at these keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused(pub Vec<Key>);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for key in &self.0 {
            writeln!(
                f,
                "refused: {key}: conflicting hashes, see `mfdk bless --dry-run`"
            )?;
        }
        Ok(())
    }
}

/// What a bless changed: the keys written and the keys removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Blessed {
    pub written: Vec<Key>,
    pub removed: Vec<Key>,
}

/// Writes the results `fresh` into `committed`: a new row, or in place of
/// this branch's row of the key, and removes this branch's rows of the
/// scenarios and triples computed at versions no result has. A merged row
/// is never edited; one the tree lost is put back. An emulated result
/// replaces only an emulated row of this branch. Returns what changed, or
/// every key whose native result conflicts with a merged row or replay, writing
/// nothing.
pub fn bless(fresh: &[Row], committed: &mut Table, base: &Table) -> Result<Blessed, Refused> {
    let refused: Vec<Key> = fresh
        .iter()
        .filter(|r| {
            determinism_fault(r, committed, base)
                || !r.emulated
                    && base
                        .get(&r.key)
                        .is_some_and(|merged| !merged.same_hashes(r))
        })
        .map(|r| r.key.clone())
        .collect();
    if !refused.is_empty() {
        return Err(Refused(refused));
    }
    let (native, emulated): (Vec<Row>, Vec<Row>) = fresh.iter().cloned().partition(|r| !r.emulated);
    let computed: BTreeSet<(&str, &str)> = fresh
        .iter()
        .map(|r| (r.key.scenario.as_str(), r.key.triple.as_str()))
        .collect();
    let removed: Vec<Key> = committed
        .rows()
        .filter(|row| other_version(row, &native, &emulated, base, &computed))
        .map(|row| row.key.clone())
        .collect();
    for key in &removed {
        committed.remove(key);
    }
    let mut written = Vec::new();
    for result in fresh {
        let held = committed.get(&result.key);
        if result.emulated && !merged(base, result) && held.is_some_and(|row| !row.emulated) {
            continue;
        }
        let row = base.get(&result.key).unwrap_or(result);
        let current = committed.get(&row.key);
        let keep = match base.get(&row.key) {
            Some(merged) => current == Some(merged),
            None => current.is_some_and(|c| c.same_hashes(row)),
        };
        if !keep {
            committed.insert(row.clone());
            written.push(row.key.clone());
        }
    }
    Ok(Blessed { written, removed })
}

/// Removes the rows the build no longer produces, merged ones too, and
/// returns their keys.
pub fn prune(committed: &mut Table, matrix: &Matrix) -> Vec<Key> {
    let gone: Vec<Key> = committed
        .rows()
        .filter(|row| !matrix.produces(&row.key))
        .map(|row| row.key.clone())
        .collect();
    for key in &gone {
        committed.remove(key);
    }
    gone
}

/// A native replay of the same inputs must reproduce both sets of hashes.
pub fn determinism_fault(result: &Row, committed: &Table, base: &Table) -> bool {
    !result.emulated
        && result.source.is_some()
        && [committed, base].iter().any(|table| {
            table.get(&result.key).is_some_and(|held| {
                !held.emulated && held.source == result.source && !held.same_hashes(result)
            })
        })
}

/// A rejected CI batch. Only a source mismatch needs local file diagnostics.
#[derive(Debug)]
pub enum ImportError {
    SourceMismatch(Key),
    Invalid(String),
}

/// Writes CI's native rows `ci` of the build's matrix into `committed`
/// for the triples other than `host`'s, which the host can bless only
/// under emulation: each in place of a missing, emulated or stale row of
/// this branch. A merged row and one with equal hashes are left alone, the
/// latter keeping its `emulated` tag. A foreign source or determinism
/// fault rejects the entire batch. Returns the keys written.
pub fn adopt(
    ci: &[Row],
    source: &str,
    host: &str,
    matrix: &Matrix,
    committed: &mut Table,
    base: &Table,
) -> Result<Vec<Key>, ImportError> {
    let mut pending = Table::default();
    let mut written = Vec::new();
    for row in ci {
        if row.emulated {
            return Err(ImportError::Invalid(format!(
                "{}: CI writes native rows only, this one is emulated",
                row.key
            )));
        }
        if !matrix.produces(&row.key) {
            continue;
        }
        let Some(origin) = &row.source else {
            return Err(ImportError::Invalid(format!(
                "{}: missing CI source, regenerate the artifact with a CLI that records source digests",
                row.key
            )));
        };
        if origin != source {
            return Err(ImportError::SourceMismatch(row.key.clone()));
        }
        if determinism_fault(row, committed, base) || determinism_fault(row, &pending, base) {
            return Err(ImportError::Invalid(format!(
                "determinism_fault: {}: native results differ for the same source",
                row.key
            )));
        }
        if pending.get(&row.key).is_some() {
            continue;
        }
        pending.insert(row.clone());
        let equal = committed.get(&row.key).is_some_and(|c| c.same_hashes(row));
        if row.key.triple != host && !merged(base, row) && !equal {
            written.push(row.key.clone());
        }
    }
    for key in &written {
        committed.insert(pending.get(key).unwrap().clone());
    }
    Ok(written)
}

#[cfg(test)]
// Each case lists its rows as literal slices.
#[allow(clippy::cloned_ref_to_slice_refs)]
mod tests {
    use super::*;

    const X86: &str = "x86_64-unknown-linux-gnu";
    const ARM: &str = "aarch64-unknown-linux-gnu";

    fn row(triple: &str, hash: &str) -> Row {
        Row::new(Key::new("s", triple, [1, 1, 1]), [("out", hash)], "0")
    }

    fn emulated(r: Row) -> Row {
        Row {
            emulated: true,
            ..r
        }
    }

    fn table(rows: &[Row]) -> Table {
        let mut t = Table::default();
        for r in rows {
            t.insert(r.clone());
        }
        t
    }

    fn matrix() -> Matrix {
        Matrix::new(["s"], &[X86, ARM])
    }

    fn classes(
        native: &[Row],
        emu: &[Row],
        committed: &[Row],
        base: &[Row],
    ) -> Vec<(Class, Reason)> {
        check(native, emu, &table(committed), &table(base), &matrix())
            .into_iter()
            .map(|f| (f.class, f.reason))
            .collect()
    }

    #[test]
    fn a_result_equal_to_its_row_is_no_finding_whatever_the_tag() {
        let r = row(X86, "a");
        assert_eq!(classes(&[r.clone()], &[], &[r.clone()], &[]), []);
        let e = emulated(row(X86, "a"));
        assert_eq!(classes(&[row(X86, "a")], &[], &[e.clone()], &[e]), []);
    }

    // The three classes, each told apart by the merge base and the tag.
    #[test]
    fn each_difference_has_its_class() {
        let now = row(X86, "new");
        let old = row(X86, "old");
        assert_eq!(
            classes(&[now.clone()], &[], &[], &[]),
            [(Class::MissedBless, Reason::NoRow)]
        );
        assert_eq!(
            classes(&[now.clone()], &[], &[old.clone()], &[]),
            [(Class::MissedBless, Reason::Stale)]
        );
        assert_eq!(
            classes(&[now.clone()], &[], &[emulated(old.clone())], &[]),
            [(Class::EmulationMismatch, Reason::Emulated)]
        );
        assert_eq!(
            classes(&[now.clone()], &[], &[old.clone()], &[old.clone()]),
            [(Class::UnintendedChange, Reason::Changed)]
        );
        // A merged row tagged emulated is merged all the same.
        let merged = emulated(old);
        assert_eq!(
            classes(&[now], &[], &[merged.clone()], &[merged]),
            [(Class::UnintendedChange, Reason::Changed)]
        );
    }

    #[test]
    fn a_merged_row_the_tree_changed_or_dropped_is_an_unintended_change() {
        let merged = row(ARM, "a");
        let expected = [(Class::UnintendedChange, Reason::Edited)];
        assert_eq!(classes(&[], &[], &[], &[merged.clone()]), expected);
        assert_eq!(
            classes(&[], &[], &[row(ARM, "b")], &[merged.clone()]),
            expected
        );
        // So is a merged row's tag changed.
        assert_eq!(
            classes(&[], &[], &[emulated(merged.clone())], &[merged.clone()]),
            expected
        );
        // An older version's merged row is checked too, though no result
        // is computed for it.
        let older = Row::new(Key::new("s", ARM, [1, 0, 1]), [("out", "z")], "0");
        assert_eq!(classes(&[], &[], &[], &[older]), expected);
    }

    // Emulation decides no row a native run computed: a difference from a
    // native or merged row is a note, from this branch's emulated row a
    // missed bless.
    #[test]
    fn an_emulated_result_that_differs_from_a_native_row_is_a_note() {
        let native = row(ARM, "a");
        let other = emulated(row(ARM, "b"));
        assert_eq!(classes(&[], &[other.clone()], &[native.clone()], &[]), []);
        assert_eq!(
            classes(&[], &[other.clone()], &[native.clone()], &[native.clone()]),
            []
        );
        let committed = table(&[native.clone()]);
        assert_eq!(
            notes(&[other.clone()], &committed, &Table::default()),
            [native.key.clone()]
        );
        let own = emulated(row(ARM, "a"));
        assert_eq!(
            classes(&[], &[other.clone()], &[own.clone()], &[]),
            [(Class::MissedBless, Reason::Stale)]
        );
        assert_eq!(
            notes(&[other.clone()], &table(&[own]), &Table::default()),
            []
        );
        assert_eq!(
            classes(&[], &[other], &[], &[]),
            [(Class::MissedBless, Reason::NoRow)]
        );
    }

    // A branch row at compute version 7 while the code computes 1 would
    // otherwise merge unchecked and later block the bump to 7.
    #[test]
    fn a_branch_row_at_versions_the_build_does_not_compute_is_a_missed_bless() {
        let ahead = Row::new(Key::new("s", X86, [1, 7, 1]), [("out", "a")], "0");
        let now = row(X86, "a");
        assert_eq!(
            classes(&[now.clone()], &[], &[now.clone(), ahead.clone()], &[]),
            [(Class::MissedBless, Reason::OtherVersion)]
        );
        // A merged older version stays, and an uncomputed triple is not judged.
        assert_eq!(
            classes(
                &[now.clone()],
                &[],
                &[now.clone(), ahead.clone()],
                &[ahead.clone()]
            ),
            []
        );
        let mut committed = table(&[now.clone(), ahead.clone(), row(ARM, "x")]);
        let blessed = bless(&[now.clone()], &mut committed, &Table::default()).unwrap();
        assert_eq!(blessed.removed, [ahead.key]);
        assert_eq!(committed, table(&[now, row(ARM, "x")]));
    }

    // An emulated result replaces only this branch's emulated row, and is
    // never refused.
    #[test]
    fn a_bless_writes_no_emulated_result_over_a_native_or_merged_row() {
        let native = row(ARM, "ci");
        let mut committed = table(&[native.clone()]);
        let fresh = [emulated(row(ARM, "emu"))];
        assert_eq!(
            bless(&fresh, &mut committed, &Table::default()).unwrap(),
            Blessed::default()
        );
        assert_eq!(committed, table(&[native.clone()]));
        let base = table(&[native.clone()]);
        assert_eq!(
            bless(&fresh, &mut committed, &base).unwrap(),
            Blessed::default()
        );
        // A merged row the tree lost is put back, not the emulated result.
        let mut lost = Table::default();
        let blessed = bless(&fresh, &mut lost, &base).unwrap();
        assert_eq!(blessed.written, [native.key]);
        assert_eq!(lost, base);
    }

    #[test]
    fn a_row_the_build_no_longer_produces_is_a_missed_bless_until_pruned() {
        let gone = Row::new(Key::new("dropped", X86, [1, 1, 1]), [("out", "a")], "0");
        let found = classes(&[], &[], &[gone.clone()], &[gone.clone()]);
        assert_eq!(found, [(Class::MissedBless, Reason::NotProduced)]);
        let mut committed = table(&[gone.clone(), row(X86, "a")]);
        assert_eq!(prune(&mut committed, &matrix()), [gone.key.clone()]);
        assert_eq!(committed, table(&[row(X86, "a")]));
        assert_eq!(classes(&[], &[], &[row(X86, "a")], &[gone.clone()]), []);
        assert_eq!(
            pruned(&committed, &table(&[gone.clone()]), &matrix()),
            [gone.key]
        );
    }

    #[test]
    fn findings_name_the_class_the_key_and_the_remedy() {
        let found = check(
            &[row(X86, "a")],
            &[],
            &Table::default(),
            &Table::default(),
            &matrix(),
        );
        assert_eq!(
            found[0].to_string(),
            "missed bless: s on x86_64-unknown-linux-gnu (content 1, compute 1, state 1): no row; run `mfdk bless`"
        );
    }

    #[test]
    fn a_bless_writes_new_and_own_rows_and_keeps_equal_ones() {
        let mut committed = table(&[emulated(row(ARM, "old")), emulated(row(X86, "a"))]);
        let fresh = [row(X86, "a"), emulated(row(ARM, "new"))];
        let written = bless(&fresh, &mut committed, &Table::default()).unwrap();
        assert_eq!(written.written, [fresh[1].key.clone()]);
        // The confirmed emulated row keeps its tag.
        assert_eq!(
            committed,
            table(&[emulated(row(X86, "a")), emulated(row(ARM, "new"))])
        );
        // A second bless of the same results writes nothing.
        assert_eq!(
            bless(&fresh, &mut committed, &Table::default()).unwrap(),
            Blessed::default()
        );
    }

    // A content change turns green only through a version bump.
    #[test]
    fn a_bless_refuses_a_result_that_differs_from_a_merged_row_and_writes_nothing() {
        let base = table(&[row(X86, "merged")]);
        let mut committed = base.clone();
        let fresh = [row(X86, "changed"), row(ARM, "new")];
        let refused = bless(&fresh, &mut committed, &base).unwrap_err();
        assert_eq!(refused, Refused(vec![fresh[0].key.clone()]));
        assert!(refused.to_string().starts_with("refused: s on x86_64"));
        assert_eq!(committed, base);
        // At a raised compute version the result is a new row.
        let bumped = Row::new(Key::new("s", X86, [1, 2, 1]), [("out", "changed")], "0");
        assert_eq!(
            bless(&[bumped.clone()], &mut committed, &base)
                .unwrap()
                .written,
            [bumped.key]
        );
    }

    #[test]
    fn a_bless_puts_back_a_merged_row_the_tree_lost() {
        let merged = emulated(row(X86, "a"));
        let base = table(&[merged.clone()]);
        let mut committed = Table::default();
        let written = bless(&[row(X86, "a")], &mut committed, &base).unwrap();
        assert_eq!(written.written, [merged.key.clone()]);
        assert_eq!(committed, base);
    }

    fn native(triple: &str, hash: &str) -> Row {
        Row {
            source: Some("current".into()),
            ..row(triple, hash)
        }
    }

    #[test]
    fn only_a_known_same_source_native_replay_can_fault() {
        let ci = native(ARM, "new");
        let empty = Table::default();
        let mut old = native(ARM, "old");
        assert!(determinism_fault(&ci, &table(&[old.clone()]), &empty));
        let mut held = table(&[old.clone()]);
        assert!(bless(&[ci.clone()], &mut held, &empty).is_err());
        assert_eq!(held.get(&old.key), Some(&old));
        old.outputs = ci.outputs.clone();
        old.state = "different".into();
        assert!(determinism_fault(&ci, &empty, &table(&[old.clone()])));
        old.source = Some("previous".into());
        for prior in [old, row(ARM, "old"), emulated(native(ARM, "old"))] {
            let mut rows = table(&[prior]);
            adopt(&[ci.clone()], "current", X86, &matrix(), &mut rows, &empty).unwrap();
            assert_eq!(rows.get(&ci.key), Some(&ci));
        }
        let mut rows = Table::default();
        let error = adopt(
            &[ci, native(ARM, "different")],
            "current",
            X86,
            &matrix(),
            &mut rows,
            &empty,
        )
        .unwrap_err();
        assert!(
            matches!(error, ImportError::Invalid(message) if message.contains("determinism_fault"))
        );
        assert!(rows.is_empty());
    }

    #[test]
    fn adopt_takes_ci_rows_of_the_other_arch_only_where_this_branch_lacks_them() {
        let base = table(&[row(ARM, "merged")]);
        let mut committed = table(&[emulated(row(ARM, "merged"))]);
        let mut other = Row::new(Key::new("t", ARM, [1, 1, 1]), [("out", "ci")], "0");
        let stale = Row::new(Key::new("u", ARM, [1, 1, 1]), [("out", "old")], "0");
        committed.insert(stale.clone());
        let mut ci_u = Row::new(stale.key.clone(), [("out", "ci")], "0");
        other.source = Some("current".into());
        ci_u.source = Some("current".into());
        let ci = [
            native(ARM, "ci"),
            native(X86, "host"),
            other.clone(),
            ci_u.clone(),
        ];
        let matrix = Matrix::new(["s", "t", "u"], &[X86, ARM]);
        let written = adopt(&ci, "current", X86, &matrix, &mut committed, &base).unwrap();
        // The merged row and the host's own are left alone.
        assert_eq!(written, [other.key.clone(), ci_u.key.clone()]);
        assert_eq!(
            committed.get(&row(ARM, "x").key),
            Some(&emulated(row(ARM, "merged")))
        );
        assert_eq!(committed.get(&ci_u.key), Some(&ci_u));
        assert!(committed.get(&row(X86, "x").key).is_none());
    }

    #[test]
    fn adopt_refuses_an_emulated_ci_row() {
        let ci = [emulated(row(ARM, "a"))];
        let err = adopt(
            &ci,
            "current",
            X86,
            &matrix(),
            &mut Table::default(),
            &Table::default(),
        )
        .unwrap_err();
        assert!(matches!(err, ImportError::Invalid(message) if message.contains("emulated")));
    }

    // A matching row keeps its emulated tag as provenance, and a row of a
    // scenario the function does not have is not taken.
    #[test]
    fn adopt_leaves_a_matching_row_and_rows_outside_the_matrix() {
        let confirmed = emulated(row(ARM, "a"));
        let mut committed = table(&[confirmed.clone()]);
        let foreign = Row::new(Key::new("elsewhere", ARM, [1, 1, 1]), [("out", "a")], "0");
        let ci = [native(ARM, "a"), foreign];
        let written = adopt(
            &ci,
            "current",
            X86,
            &matrix(),
            &mut committed,
            &Table::default(),
        )
        .unwrap();
        assert_eq!(written, []);
        assert_eq!(committed, table(&[confirmed]));
    }
}
