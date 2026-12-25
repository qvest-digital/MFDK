//! MFDK-RED-002: a whole 2 + W set rolls on its compatibility key, its
//! engines roll to another key, and an upgrade the roll gate refuses
//! changes no pod.
use std::collections::{BTreeMap, BTreeSet};

use super::*;

/// The startup budget the first upgrade sets, and the one the refused
/// upgrade sets: a value of the engines' and the witness's pod templates
/// and of neither digest.
pub const ROLLED_S: u64 = 90;
pub const REFUSED_S: u64 = 91;

/// `values` with the startup budget of every voter set to `seconds`.
pub fn restarting(mut values: Value, seconds: u64) -> Value {
    values["startup"]["maxSeconds"] = json!(seconds);
    values["witness"]["startup"]["maxSeconds"] = json!(seconds);
    values
}

/// MFDK-RED-002: at 2 + W, an upgrade that keeps the compatibility key
/// replaces both engines and the witness, one engine at a time, and while
/// each engine is away the other commits. An upgrade that changes the key
/// then does so for the engines, and the first replacement commits from
/// the very tick on which the other engine first withholds for its key.
/// The engines' ServiceAccount may
/// delete the three voters' pods and no other. With the witness scaled
/// away the next upgrade fails at the roll gate's hook: every engine pod
/// and both revisions stay, and both engines commit.
pub fn red_002(run: &Run) -> Outcome {
    let expected = "at 2w: an upgrade keeping the key replaces every pod, one engine committing while the other is away; one changing the key does so too, and the output passes to the new key at one tick; the engines may delete the voters' pods only; with the witness away the roll gate refuses the next upgrade and no pod changes";
    let mode = Mode::TwoPlusWitness;
    if !Mode::offered(run.descriptor).contains(&mode) {
        return Outcome::fail(RED_002, expected, "the profile offers no 2w");
    }
    installed(run, RED_002, expected, mode, run.chart, |rel| {
        let (cluster, ns) = (run.cluster, &rel.namespace);
        if let Err(why) = ready(run, rel)? {
            return Ok(Err(why));
        }
        let (engines, witnesses) = pods(cluster, rel)?;
        let [witness] = &witnesses[..] else {
            return Ok(Err(format!("{} witness pods, not one", witnesses.len())));
        };
        if let Err(why) = granted(cluster, ns, &engines, witness)? {
            return Ok(Err(why));
        }
        if let Err(why) = settled(cluster, rel, &engines)? {
            return Ok(Err(why));
        }
        let keys = |engines: &[String]| -> Result<Vec<Value>, Infra> {
            let status = statuses(cluster, ns, engines)?;
            Ok(status
                .values()
                .map(|s| s["build"]["compatKey"].clone())
                .collect())
        };
        let key = keys(&engines)?;
        let values = |seconds| {
            let configured = release::values(run.descriptor, mode, ns, run.function);
            restarting(configured, seconds)
        };
        let work = run.out.join("work");
        let mut roll = Roll::new(look(cluster, ns)?, &engines, Some(witness));
        if let Err(why) = rel.upgrade(cluster, run.chart, &values(ROLLED_S), &work)? {
            return Ok(Err(why));
        }
        if let Err(why) = followed(cluster, ns, &mut roll, |_| ())? {
            return Ok(Err(why));
        }
        if let Err(why) = settled(cluster, rel, &engines)? {
            return Ok(Err(format!("after the roll: {why}")));
        }
        if let Err(why) = ready(run, rel)? {
            return Ok(Err(format!("after the roll: {why}")));
        }
        let now = keys(&engines)?;
        if now != key || !key.iter().all(Value::is_string) {
            return Ok(Err(format!(
                "the engines report keys {now:?}, before {key:?}"
            )));
        }

        let Some((param, value)) = key_change(run.descriptor) else {
            return Ok(Err("the function has no integer key parameter".into()));
        };
        let mut keyed = values(ROLLED_S);
        keyed["config"] = json!({ param: value });
        let mut roll = Roll::new(look(cluster, ns)?, &engines, None);
        if let Err(why) = rel.upgrade(cluster, run.chart, &keyed, &work)? {
            return Ok(Err(why));
        }
        // The first replacement stays unreplaced for minReadySeconds after
        // the switch, and with it the other engine's log.
        let mut spliced = None;
        let watched = followed(cluster, ns, &mut roll, |roll| {
            if let (None, [first]) = (&spliced, &roll.replaced()[..]) {
                let other = engines.iter().find(|e| e != first).expect("two engines");
                // A pod the roll deletes, or one not started yet, has no log.
                let logs =
                    |pod: &str| cluster.kubectl(&["logs", "-n", ns, pod, "--all-containers"]);
                if let (Ok(old), Ok(new)) = (logs(other), logs(first)) {
                    spliced = switch(&old, &new);
                }
            }
        })?;
        if let Err(why) = watched {
            return Ok(Err(format!("the roll to another key: {why}")));
        }
        match spliced {
            Some((left, taken)) if left == taken => {}
            Some((left, taken)) => {
                return Ok(Err(format!(
                    "the old key withheld from ticks {left:?} by output, the new one committed from {taken:?}"
                )));
            }
            None => return Ok(Err("no switch of keys while both engines ran".into())),
        }
        if let Err(why) = settled(cluster, rel, &engines)? {
            return Ok(Err(format!("after the roll to another key: {why}")));
        }
        let new = keys(&engines)?;
        if new.len() != 2 || new[0] != new[1] || !new[0].is_string() || new[0] == key[0] {
            return Ok(Err(format!(
                "the engines report keys {new:?} after the roll from {key:?}"
            )));
        }

        let set = witness.trim_end_matches("-0");
        cluster.kubectl(&["scale", "statefulset", set, "-n", ns, "--replicas=0"])?;
        let scaled = Instant::now();
        while look(cluster, ns)?.contains_key(witness) {
            if scaled.elapsed() >= READY_WITHIN {
                return Ok(Err(format!("{witness} still runs after its scale to 0")));
            }
            thread::sleep(Duration::from_secs(2));
        }
        let before = (uids(cluster, ns)?, revisions(cluster, rel)?);
        let refused = restarting(keyed, REFUSED_S);
        let refusal = match rel.upgrade(cluster, run.chart, &refused, &work) {
            Ok(Ok(())) => return Ok(Err("the upgrade passed with the witness away".into())),
            Ok(Err(why)) => return Ok(Err(why)),
            Err(e) => e,
        };
        let gate = format!("mfdk.qvest-digital.com/gate={}", rel.name);
        let jobs = cluster.get(&["get", "pods", "-n", ns, "-l", &gate])?;
        if !refused_by_gate(&jobs) {
            return Err(Infra(format!("no refusal of the roll gate: {refusal}")));
        }
        let after = (uids(cluster, ns)?, revisions(cluster, rel)?);
        if after != before {
            return Ok(Err(format!(
                "the refused upgrade changed {before:?} to {after:?}"
            )));
        }
        Ok(advancing(cluster, ns, &engines)?
            .map_err(|why| format!("after the refused upgrade: {why}")))
    })
}

/// Looks at `roll` each second until it is done, calling `seen_at` after
/// each look.
fn followed(
    cluster: &Cluster,
    ns: &str,
    roll: &mut Roll,
    mut seen_at: impl FnMut(&Roll),
) -> Result<Result<(), String>, Infra> {
    let mut moved_at = Instant::now();
    while !roll.done() {
        thread::sleep(Duration::from_secs(1));
        // The pods first: an engine away at the look was away when the
        // statuses were read.
        let seen = look(cluster, ns)?;
        let rolled = roll.rolled.len();
        // One that leaves is not asked: its address answers nothing, and
        // the wait for it would hide what the pods do meanwhile.
        let mut asked = roll.engines.clone();
        asked.retain(|e| seen.get(e).is_some_and(|(_, up)| *up));
        if let Err(why) = roll.look(&seen, statuses(cluster, ns, &asked)?) {
            return Ok(Err(why));
        }
        if roll.rolled.len() > rolled {
            moved_at = Instant::now();
        }
        seen_at(roll);
        if moved_at.elapsed() >= READY_WITHIN {
            return Ok(Err(format!(
                "the roll replaced only {:?} by Ready pods, none more within {} s",
                roll.rolled,
                READY_WITHIN.as_secs()
            )));
        }
    }
    Ok(Ok(()))
}

/// The first integer `key` parameter and the value one above its default.
pub fn key_change(descriptor: &Value) -> Option<(String, Value)> {
    (descriptor["parameters"].as_object()?.iter()).find_map(|(name, p)| {
        let default = p["default"].as_i64()?;
        (p["change"] == "key" && p.get("i32").is_some()).then(|| (name.clone(), json!(default + 1)))
    })
}

/// By output, the tick from which the engine of log `old` withheld for its
/// key, and the first tick the engine of log `new` committed; `None` until
/// both show one for the same outputs.
#[allow(clippy::type_complexity)]
fn switch(old: &str, new: &str) -> Option<(BTreeMap<u64, u64>, BTreeMap<u64, u64>)> {
    let first = |log: &str, branches: &[&str]| {
        let mut ticks = BTreeMap::new();
        for r in log
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        {
            let decided = r["event"] == "replica.withhold_branch"
                && branches.iter().any(|b| r["branch"] == *b);
            if let (true, Some(o), Some(t)) = (decided, r["output"].as_u64(), r["tick"].as_u64()) {
                ticks.entry(o).or_insert(t);
            }
        }
        ticks
    };
    let (left, taken) = (
        first(old, &["mismatch"]),
        first(new, &["committed", "through"]),
    );
    (!left.is_empty() && left.keys().eq(taken.keys())).then_some((left, taken))
}

/// The voters' pods at one look: uid, and whether it runs Ready and is not
/// being deleted, by name.
type Look = BTreeMap<String, (String, bool)>;

fn look(cluster: &Cluster, ns: &str) -> Result<Look, Infra> {
    let voters = "mfdk.qvest-digital.com/voter=true";
    Ok(in_place(
        &cluster.get(&["get", "pods", "-n", ns, "-l", voters])?,
    ))
}

fn uids(cluster: &Cluster, ns: &str) -> Result<Vec<(String, String)>, Infra> {
    let pods = look(cluster, ns)?.into_iter();
    Ok(pods.map(|(v, (uid, _))| (v, uid)).collect())
}

fn in_place(pods: &Value) -> Look {
    let pods = pods["items"].as_array().into_iter().flatten();
    pods.map(|p| {
        let meta = &p["metadata"];
        let up = condition(p, "Ready") && meta["deletionTimestamp"].is_null();
        let uid = meta["uid"].as_str().unwrap_or_default();
        (name(p), (uid.to_owned(), up))
    })
    .collect()
}

/// The `/status` of each engine that answers.
fn statuses(
    cluster: &Cluster,
    ns: &str,
    engines: &[String],
) -> Result<BTreeMap<String, Value>, Infra> {
    let mut out = BTreeMap::new();
    for pod in engines {
        match page(cluster, ns, pod, "status") {
            Ok(Ok(status)) => {
                out.insert(pod.clone(), status);
            }
            Ok(Err(_)) => {}
            // Between its deletion and its replacement.
            Err(e) if e.0.contains("NotFound") => {}
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

/// A roll as the looks at it show it.
struct Roll {
    /// Each voter's pod before the roll.
    old: Look,
    /// How many voters the roll replaces.
    voters: usize,
    engines: Vec<String>,
    /// The voters replaced by a pod that turned Ready.
    rolled: BTreeSet<String>,
    /// The statuses last read with no engine away.
    whole: BTreeMap<String, Value>,
    /// The engine away, the statuses first read since it left, and whether
    /// the other engine committed past them.
    away: Option<(String, BTreeMap<String, Value>, bool)>,
}

impl Roll {
    /// A roll of `engines`, and of `witness` where it rolls too.
    fn new(old: Look, engines: &[String], witness: Option<&str>) -> Roll {
        let voters = |v: &String| witness == Some(v) || engines.contains(v);
        Roll {
            old: old.into_iter().filter(|(v, _)| voters(v)).collect(),
            voters: engines.len() + usize::from(witness.is_some()),
            engines: engines.to_vec(),
            rolled: BTreeSet::new(),
            whole: BTreeMap::new(),
            away: None,
        }
    }

    fn done(&self) -> bool {
        self.old.len() == self.voters && self.rolled.len() == self.old.len()
    }

    /// The engines replaced by a pod that turned Ready.
    fn replaced(&self) -> Vec<&String> {
        self.engines
            .iter()
            .filter(|e| self.rolled.contains(*e))
            .collect()
    }

    /// Takes one look, `status` read just after it. Err when both engines
    /// are away at once, or one came back without the other committing.
    fn look(&mut self, pods: &Look, status: BTreeMap<String, Value>) -> Result<(), String> {
        let new = |v: &str| {
            let (uid, up) = pods.get(v)?;
            (*up && self.old.get(v).is_some_and(|(old, _)| old != uid)).then(|| v.to_owned())
        };
        let left = |v: &&String| {
            !self.rolled.contains(*v)
                && !pods
                    .get(*v)
                    .is_some_and(|(uid, _)| self.old.get(*v).is_some_and(|(old, _)| old == uid))
        };
        let gone: Vec<String> = self.engines.iter().filter(left).cloned().collect();
        let back: Vec<String> = self.old.keys().filter_map(|v| new(v)).collect();
        if gone.len() > 1 {
            return Err(format!("the roll replaced {gone:?} at once"));
        }
        if let Some(pod) = gone.first() {
            let away = self.away.get_or_insert_with(|| {
                // A look can miss an engine's whole absence, or its peer's
                // answer: what the look before read counts then.
                let mut before = self.whole.clone();
                if !back.contains(pod) {
                    before.extend(status.clone());
                }
                (pod.clone(), before, false)
            });
            let others = self.engines.iter().filter(|e| *e != pod);
            let committed = |e: &String| {
                (away.1.get(e).zip(status.get(e)))
                    .is_some_and(|(before, now)| idle(before, now).is_none())
            };
            away.2 |= others.clone().count() > 0 && others.clone().all(committed);
            if back.contains(pod) {
                if !away.2 {
                    return Err(format!("no other engine committed while {pod} was away"));
                }
                self.away = None;
            }
        } else {
            self.whole = status;
        }
        self.rolled.extend(back);
        Ok(())
    }
}

/// The current and the update revision of each StatefulSet, by name.
fn revisions(cluster: &Cluster, rel: &Release) -> Result<Vec<[Value; 3]>, Infra> {
    let sets = rel.sets(cluster)?;
    let of = |s: &Value| {
        let status = &s["status"];
        [
            s["metadata"]["name"].clone(),
            status["currentRevision"].clone(),
            status["updateRevision"].clone(),
        ]
    };
    Ok(sets.iter().map(of).collect())
}

/// Whether a pod of the gate's Job exited 1 with the gate's own message.
fn refused_by_gate(pods: &Value) -> bool {
    let pods = pods["items"].as_array().into_iter().flatten();
    pods.flat_map(|p| p["status"]["containerStatuses"].as_array())
        .flatten()
        .map(|c| &c["state"]["terminated"])
        .any(|t| {
            let message = t["message"].as_str().unwrap_or_default();
            t["exitCode"] == 1 && message.starts_with("roll gate: ")
        })
}

/// Whether the engines' ServiceAccount may delete the pods of the three
/// voters, and neither a pod of another name nor pods at large.
fn granted(
    cluster: &Cluster,
    ns: &str,
    engines: &[String],
    witness: &str,
) -> Result<Result<(), String>, Infra> {
    let pod = cluster.get(&["get", "pod", &engines[0], "-n", ns])?;
    let account = pod["spec"]["serviceAccountName"]
        .as_str()
        .unwrap_or_default();
    let user = format!("--as=system:serviceaccount:{ns}:{account}");
    let voters = engines.iter().map(String::as_str).chain([witness]);
    let voters = voters.map(|v| (format!("pods/{v}"), true));
    let others = [("pods/another".to_owned(), false), ("pods".into(), false)];
    for (what, want) in voters.chain(others) {
        let asked = cluster.kubectl(&["auth", "can-i", "delete", &what, "-n", ns, &user]);
        if allowed(asked)? != want {
            let may = if want { "may not" } else { "may" };
            return Ok(Err(format!("{account} {may} delete {what}")));
        }
    }
    Ok(Ok(()))
}

/// The answer of `kubectl auth can-i`, which exits 1 with nothing on its
/// stderr for no.
fn allowed(asked: Result<String, Infra>) -> Result<bool, Infra> {
    match asked {
        Ok(_) => Ok(true),
        Err(e) if e.0.ends_with(": exit status: 1: ") => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pods(of: &[(&str, &str, bool)]) -> Look {
        let up = |&(v, uid, up): &(&str, &str, bool)| (v.into(), (uid.into(), up));
        of.iter().map(up).collect()
    }

    fn ticks(of: &[(&str, u64)]) -> BTreeMap<String, Value> {
        let status =
            |t: u64| json!({"outputs": [{"name": "o", "ticks": t, "member": "committing"}]});
        of.iter().map(|&(v, t)| (v.into(), status(t))).collect()
    }

    fn roll() -> Roll {
        let old = [("e-0", "a", true), ("e-1", "b", true), ("w-0", "c", true)];
        let mut roll = Roll::new(pods(&old), &["e-0".into(), "e-1".into()], Some("w-0"));
        let seen = roll.look(&pods(&old), ticks(&[("e-0", 5), ("e-1", 5)]));
        assert_eq!(seen, Ok(()));
        roll
    }

    // A roll is done once every voter, the witness too, is another pod
    // that turned Ready, the other engine committing while each was away.
    #[test]
    fn a_roll_is_done_once_every_voter_is_another_ready_pod() {
        let mut r = roll();
        let looks = [
            (pods(&[("e-0", "a", true), ("w-0", "c", true)]), [6, 0]),
            (
                pods(&[
                    ("e-0", "a", true),
                    ("e-1", "b2", false),
                    ("w-0", "c2", true),
                ]),
                [7, 0],
            ),
            (
                pods(&[("e-0", "a", true), ("e-1", "b2", true), ("w-0", "c2", true)]),
                [8, 1],
            ),
            (pods(&[("e-1", "b2", true), ("w-0", "c2", true)]), [0, 2]),
            (
                pods(&[
                    ("e-0", "a2", true),
                    ("e-1", "b2", true),
                    ("w-0", "c2", true),
                ]),
                [1, 3],
            ),
        ];
        for (seen, [e0, e1]) in looks {
            assert!(!r.done());
            assert_eq!(r.look(&seen, ticks(&[("e-0", e0), ("e-1", e1)])), Ok(()));
        }
        assert!(r.done());
    }

    #[test]
    fn a_roll_fails_on_both_engines_away_or_the_other_not_committing() {
        let mut both = roll();
        let seen = pods(&[("w-0", "c", true)]);
        assert!(both.look(&seen, ticks(&[])).is_err());

        let mut stalled = roll();
        let still = || ticks(&[("e-0", 5)]);
        let away = pods(&[("e-0", "a", true), ("w-0", "c", true)]);
        assert_eq!(stalled.look(&away, still()), Ok(()));
        let back = pods(&[("e-0", "a", true), ("e-1", "b2", true), ("w-0", "c", true)]);
        assert!(stalled.look(&back, still()).is_err());
    }

    // An engine replaced between two looks is judged by the statuses read
    // before it left.
    #[test]
    fn an_absence_no_look_saw_is_judged_by_the_look_before() {
        let back = pods(&[("e-0", "a", true), ("e-1", "b2", true), ("w-0", "c", true)]);
        assert_eq!(roll().look(&back, ticks(&[("e-0", 6)])), Ok(()));
        assert!(roll().look(&back, ticks(&[("e-0", 5)])).is_err());

        let mut unheard = roll();
        let away = pods(&[("e-0", "a", true), ("w-0", "c", true)]);
        assert_eq!(unheard.look(&away, ticks(&[])), Ok(()));
        assert_eq!(unheard.look(&back, ticks(&[("e-0", 6)])), Ok(()));
    }

    // At another key the replacement takes the output over soon after it is
    // Ready: the other engine committed while it was away and no longer does.
    #[test]
    fn an_engine_that_handed_over_committed_before() {
        let mut r = roll();
        let away = pods(&[("e-0", "a", true), ("w-0", "c", true)]);
        assert_eq!(r.look(&away, ticks(&[("e-0", 6)])), Ok(()));
        let back = pods(&[("e-0", "a", true), ("e-1", "b2", true), ("w-0", "c", true)]);
        let mut status = ticks(&[("e-0", 7)]);
        status.get_mut("e-0").unwrap()["outputs"][0]["member"] = json!("fenced");
        assert_eq!(r.look(&back, status), Ok(()));
    }

    // The output passes at one tick if the first one the old key withholds
    // is the first one the new key commits; what either decides later
    // counts for nothing.
    #[test]
    fn a_switch_is_read_from_both_logs() {
        let line = |output: u64, branch: &str, tick: u64| {
            json!({"event": "replica.withhold_branch", "output": output, "branch": branch, "tick": tick})
                .to_string()
        };
        let old = [
            line(0, "committed", 3),
            "text".into(),
            line(0, "mismatch", 90),
        ]
        .join("\n");
        let new = [
            line(0, "shadow", 40),
            line(0, "committed", 90),
            line(0, "late", 95),
        ]
        .join("\n");
        let at = |t| BTreeMap::from([(0, t)]);
        assert_eq!(switch(&old, &new), Some((at(90), at(90))));
        assert_eq!(switch(&old, &line(0, "shadow", 40)), None);
        assert_eq!(switch(&line(0, "committed", 3), &new), None);
        let gap = switch(&old, &line(0, "through", 93));
        assert_eq!(gap, Some((at(90), at(93))));
    }

    #[test]
    fn a_key_change_takes_the_next_integer() {
        let d = json!({"parameters": {
            "a": {"change": "breaking", "i32": {}, "default": 1},
            "b": {"change": "key", "bool": {}, "default": false},
            "c": {"change": "key", "i32": {}, "default": 37},
        }});
        assert_eq!(key_change(&d), Some(("c".into(), json!(38))));
        assert_eq!(key_change(&json!({"parameters": {}})), None);
    }

    // A pod being deleted is not in place, though it is still Ready.
    #[test]
    fn a_pod_being_deleted_is_not_up() {
        let ready = json!([{"type": "Ready", "status": "True"}]);
        let list = json!({"items": [
            {"metadata": {"name": "e-0", "uid": "a"}, "status": {"conditions": ready}},
            {"metadata": {"name": "e-1", "uid": "b", "deletionTimestamp": "2026-01-01T00:00:00Z"},
             "status": {"conditions": ready}},
        ]});
        let want = pods(&[("e-0", "a", true), ("e-1", "b", false)]);
        assert_eq!(in_place(&list), want);
    }

    // Only the gate's own refusal counts: not a Job that passed, one that
    // could not read its arguments, or one that never ran.
    #[test]
    fn a_refusal_is_the_gates_exit_1_with_its_message() {
        let job = |code: i64, message: &str| json!({"items": [{"status": {"containerStatuses": [{"state": {"terminated": {"exitCode": code, "message": message}}}]}}]});
        assert!(refused_by_gate(&job(1, "roll gate: no majority")));
        assert!(!refused_by_gate(&job(1, "")));
        assert!(!refused_by_gate(&job(0, "")));
        assert!(!refused_by_gate(&job(78, "roll gate: --voters=x")));
        assert!(!refused_by_gate(&json!({"items": []})));
    }

    // `no` exits 1 with an empty stderr; a kubectl that failed says why.
    #[test]
    fn a_no_is_told_from_a_kubectl_that_failed() {
        let sh = |script: &str| allowed(cluster::run("sh", &["-c", script]));
        assert_eq!(sh("echo yes"), Ok(true));
        assert_eq!(sh("echo no; exit 1"), Ok(false));
        assert!(sh("echo refused >&2; exit 1").is_err());
    }
}
