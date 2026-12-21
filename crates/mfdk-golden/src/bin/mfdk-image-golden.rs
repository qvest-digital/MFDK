//! Check a native image's one-row result against the scenario's history.
use mfdk_golden::{Platform, Table};
use std::{env, fs, process::ExitCode};

fn compare(scenario: &str, result: &Table, history: &Table) -> Result<(), String> {
    let mut rows = result.rows();
    let row = rows.next().ok_or("no image row")?;
    let triple = Platform::host().triple;
    if rows.next().is_some()
        || row.emulated
        || row.key.scenario != scenario
        || row.key.triple != triple
    {
        return Err(format!(
            "expected one native row for {scenario} on {triple}"
        ));
    }
    let expected = history
        .get(&row.key)
        .ok_or_else(|| format!("no committed row for {}", row.key))?;
    let digest = expected
        .source
        .as_deref()
        .and_then(|s| s.strip_prefix("sha256:"));
    if expected.emulated
        || !digest.is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(format!(
            "{} needs a native row with a source digest",
            row.key
        ));
    }
    if !expected.same_hashes(row) {
        return Err(format!("{}: image output or state differs", row.key));
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args().skip(1).collect();
    let [scenario, result, history] = args.as_slice() else {
        eprintln!("usage: mfdk-image-golden SCENARIO RESULT HISTORY");
        return ExitCode::from(2);
    };
    let read = |path: &str| {
        let bytes = fs::read(path).map_err(|e| format!("{path}: {e}"))?;
        Table::parse(&bytes).map_err(|e| format!("{path}: {e}"))
    };
    match read(result).and_then(|r| compare(scenario, &r, &read(history)?)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{scenario}: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mfdk_golden::{Key, Row};

    fn table(row: Row) -> Table {
        let mut table = Table::default();
        table.insert(row);
        table
    }

    #[test]
    fn only_a_native_result_matching_its_sourced_row_passes() {
        let row = Row::new(
            Key::new("count", Platform::host().triple, [1; 3]),
            [("out", "a")],
            "b",
        );
        let result = table(row.clone());
        let mut expected = row.clone();
        assert!(compare("count", &result, &Table::default()).is_err());
        assert!(compare("count", &result, &table(expected.clone())).is_err());
        expected.source = Some("sha256:invalid".into());
        assert!(compare("count", &result, &table(expected.clone())).is_err());
        expected.source = Some(format!("sha256:{}", "a".repeat(64)));
        let history = table(expected.clone());
        assert_eq!(compare("count", &result, &history), Ok(()));
        assert!(compare("other", &result, &history).is_err());
        assert!(compare("count", &Table::default(), &history).is_err());
        let mut next = row.clone();
        next.key.compute_version += 1;
        assert!(compare("count", &table(next.clone()), &history).is_err());
        let mut extra = result.clone();
        extra.insert(next);
        assert!(compare("count", &extra, &history).is_err());
        let mut emulated = row.clone();
        emulated.emulated = true;
        assert!(compare("count", &table(emulated), &history).is_err());
        expected.emulated = true;
        assert!(compare("count", &result, &table(expected.clone())).is_err());
        expected.emulated = false;
        expected.key.triple = "other".into();
        assert!(compare("count", &table(expected.clone()), &table(expected)).is_err());
        let mut changed = row.clone();
        changed.outputs.clear();
        assert!(compare("count", &table(changed), &history).is_err());
        let mut changed = row;
        changed.state.clear();
        assert!(compare("count", &table(changed), &history).is_err());
    }
}
