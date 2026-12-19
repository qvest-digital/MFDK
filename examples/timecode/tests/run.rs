//! The generator's binary as a pod runs it: the start checks refuse a
//! booking with exit 78 before any libmxl call, and with a domain runtime
//! the process writes its flow until a SIGTERM, then removes it and exits
//! 0, or exits 75 on a domain it cannot open.

mod process;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::{fs, ptr, thread};

use mfdk_mxl::domain::Domain;
use mfdk_mxl::flow::Format;
use mfdk_mxl::member_flow_id;
use mfdk_replica::store::{Store, store_bound};
use mfdk_time::{IndexMath, Mxl, Rate};
use mxl_sys::{LIBMXL_PATH, Libmxl, MXL_STATUS_OK, mxlFlowConfigInfo, mxlGrainInfo};

/// The generator's binary: this example's, or another build of the same
/// function, such as the C one, named by `MFDK_TIMECODE_BIN`.
fn bin() -> String {
    std::env::var("MFDK_TIMECODE_BIN")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_mfdk-example-timecode").to_owned())
}
const DIR: &str = env!("CARGO_MANIFEST_DIR");
const FLOW: &str = "3f2d1c6a-5b4e-4d7f-8a9b-0c1d2e3f4a5b";
const PORT: &str = "timecode";
const NAME: &str = "tc";

use process::{Booking, Restarting, Set, lines, ops_code, refused, wait, wait_for};

// `--mfdk-describe` prints the descriptor the binary links, the committed
// one, with no environment at all.
#[test]
fn describe_prints_the_descriptor_without_an_environment() {
    let out = Command::new(bin())
        .env_clear()
        .arg("--mfdk-describe")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let committed = fs::read(Path::new(DIR).join("mfdk.descriptor.json")).unwrap();
    assert_eq!(out.stdout, committed);
}

// The roll gate runs from the function's own binary, before any start
// check; a token that is not --name=value is refused with 78.
#[test]
fn the_function_binary_runs_the_roll_gate() {
    let out = Command::new(bin())
        .env_clear()
        .args(["--mfdk-gate", "engines"])
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(78), "{log}");
    assert!(log.contains("replica.roll_refused"), "{log}");
}

// An image whose binary is not the one the chart was rendered for, or a
// chart for another MFDK, never starts.
#[test]
fn another_descriptor_or_chart_contract_is_refused() {
    let mut b = Booking::new("digest");
    b.set("MFDK_DESCRIPTOR_DIGEST", "sha256:00");
    refused(&b.run(), "MFDK_DESCRIPTOR_DIGEST sha256:00");
    let mut b = Booking::new("contract");
    b.set("MFDK_CHART_CONTRACT", "0.0.0-other");
    refused(&b.run(), "MFDK_CHART_CONTRACT 0.0.0-other");
    let mut b = Booking::new("unset");
    b.env.retain(|(n, _)| *n != "MFDK_CHART_CONTRACT");
    refused(&b.run(), "MFDK_CHART_CONTRACT is not set");
}

// A lock that is not the lock of the linked descriptor is refused.
#[test]
fn another_lock_is_refused() {
    let mut b = Booking::new("lock");
    let lock = b.dir.join("lock.json");
    fs::write(&lock, b"{}").unwrap();
    b.set("MFDK_LOCK", &lock.display().to_string());
    refused(&b.run(), "is not the lock of this binary's descriptor");
}

// A mode this runtime does not run, a config that does not decode, and an
// io.json that books an output twice or a port the function does not
// declare are refused before anything is opened.
#[test]
fn a_booking_it_cannot_run_is_refused() {
    let mut b = Booking::new("mode");
    b.set("MFDK_MODE", "n");
    refused(&b.run(), "MFDK_MODE n: parameters.json selects singleton");
    let mut b = Booking::new("config");
    b.write(
        "parameters.json",
        r#"{"grain_rate":{"numerator":"fast","denominator":1}}"#,
    );
    refused(&b.run(), "parameters.json");
    let mut b = Booking::new("twice");
    let entry =
        format!(r#"{{"direction":"Output","port":"timecode","type":"MxlFlow","id":"{FLOW}"}}"#);
    b.write("io.json", &format!("[{entry},{entry}]"));
    refused(&b.run(), "books output timecode 2 times");
    let mut b = Booking::new("unknown");
    b.write(
        "io.json",
        r#"[{"direction":"Output","port":"other","type":"MxlFlow","id":"x"}]"#,
    );
    refused(&b.run(), "io.json");
    let mut b = Booking::new("memory-fs");
    b.set("MFDK_MEMORY_FS", "0x1");
    refused(
        &b.run(),
        "MFDK_MEMORY_FS 0x1: not a list of file system types",
    );
}

fn flow_dir(b: &Booking, id: &str) -> PathBuf {
    b.dir.join("mxl").join(format!("{id}.mxl-flow"))
}

// The process writes its flow and turns ready; a SIGTERM turns it unready,
// /readyz while it still answers, removes the flow and ends it with exit
// 0, well within T_drain.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_sigterm_removes_the_flow_and_exits_clean() {
    let b = Booking::new("term");
    let mut child = b.command().stdout(Stdio::piped()).spawn().unwrap();
    let lines = lines(&mut child);
    let said = wait_for(&lines, "mfdk: ready");
    assert!(flow_dir(&b, FLOW).is_dir());
    let ops = said
        .lines()
        .find_map(|l| l.strip_prefix("mfdk: ops listener on "))
        .unwrap()
        .to_owned();
    // /readyz answers as the last readiness line says. A host that holds
    // the tick thread past a tick's last instant turns it not ready, which
    // the process says next.
    while ops_code(&ops, "/readyz") != Some(200) {
        wait_for(&lines, "mfdk: not ready");
        wait_for(&lines, "mfdk: ready");
    }
    // /readyz, read without pause until nothing answers there.
    let probe = thread::spawn(move || {
        let mut codes = Vec::new();
        while let Some(code) = ops_code(&ops, "/readyz") {
            if codes.last() != Some(&code) {
                codes.push(code);
            }
        }
        codes
    });
    // SAFETY: kill reads its two integer arguments.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    wait_for(&lines, "mfdk: not ready");
    assert_eq!(wait(&mut child, Duration::from_secs(5)), Some(0));
    assert!(!flow_dir(&b, FLOW).exists());
    // Unready from the signal on, while it still answers.
    let codes = probe.join().unwrap();
    assert_eq!(codes.last(), Some(&503), "{codes:?}");
}

// An MXL domain the process cannot open at start is a dependency it cannot
// reach: exit 75, not a configuration refused.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_domain_it_cannot_open_ends_the_process_with_75() {
    let mut b = Booking::new("unreachable");
    let missing = b.dir.join("missing");
    b.set("MFDK_MXL_DOMAIN", &missing.display().to_string());
    let mut child = b.command().stdout(Stdio::piped()).spawn().unwrap();
    let code = wait(&mut child, Duration::from_secs(5));
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    assert_eq!(code, Some(75), "{stdout}");
    assert!(stdout.contains("MXL domain"), "{stdout}");
}

// Another producer committing to the flow is a foreign writer: the process
// ends with exit 73, since nothing in it can stop the other one.
// A producing singleton answers its probes on the ops listener it logged,
// and serves its metrics: the series the schema gives a singleton and no
// others, its ticks counted and its build named down to the libmxl hash
// and the domain runtime key; its /status follows its published schema.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_producing_singleton_serves_its_metrics() {
    use std::io::Write;
    use std::net::TcpStream;

    let b = Booking::new("metrics");
    let mut child = b.command().stdout(Stdio::piped()).spawn().unwrap();
    let lines = lines(&mut child);
    let said = wait_for(&lines, "mfdk: ready");
    let addr = said
        .lines()
        .find_map(|l| l.strip_prefix("mfdk: ops listener on "))
        .unwrap_or_else(|| panic!("no ops listener in:\n{said}"));
    let get = |path: &str| {
        let mut s = TcpStream::connect(addr).unwrap();
        s.write_all(format!("GET {path} HTTP/1.1\r\n\r\n").as_bytes())
            .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        let (head, body) = out.split_once("\r\n\r\n").unwrap();
        (head[9..12].parse::<u16>().unwrap(), body.to_owned())
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    let text = loop {
        let (code, text) = get("/metrics");
        assert_eq!(code, 200, "{text}");
        let producing = text.contains("mfdk_lifecycle_state{state=\"producing\"} 1\n");
        if producing || Instant::now() > deadline {
            break text;
        }
        thread::sleep(Duration::from_millis(50));
    };
    // Producing, so started, alive and ready.
    for path in ["/startupz", "/livez", "/healthz", "/readyz"] {
        assert_eq!(get(path).0, 200, "{path}");
    }
    let schema = mfdk_obs::metrics::schema();
    let exported: BTreeSet<&str> = text
        .lines()
        .filter_map(|l| l.strip_prefix("# TYPE ")?.split(' ').next())
        .collect();
    let given = |all: bool| -> BTreeSet<&str> {
        schema
            .series
            .iter()
            .filter(|s| s.profiles.iter().any(|p| p == "singleton"))
            // The function reads no input, so it has no input's series.
            .filter(|s| all || !s.labels.contains_key("input"))
            .map(|s| s.name.as_str())
            .collect()
    };
    assert!(given(false).is_subset(&exported), "{text}");
    assert!(exported.is_subset(&given(true)), "{text}");
    assert!(
        text.contains("mfdk_lifecycle_state{state=\"producing\"} 1\n"),
        "{text}"
    );
    let ticks: f64 = text
        .lines()
        .find_map(|l| l.strip_prefix("mfdk_tick_total{output=\"timecode\"} "))
        .unwrap()
        .parse()
        .unwrap();
    assert!(ticks > 0.0, "{text}");
    let info = text
        .lines()
        .find(|l| l.starts_with("mfdk_build_info{"))
        .unwrap();
    // The scrape target's label carries the function.
    assert!(!info.contains("function="), "{info}");
    let sha = info
        .split("libmxl_sha256=\"")
        .nth(1)
        .and_then(|v| v.split('"').next())
        .unwrap();
    assert!(
        sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()),
        "{info}"
    );
    let key = fs::read_to_string("/opt/mxl/share/mfdk/domain-runtime-key").unwrap();
    let key = format!("domain_runtime=\"{}\"", key.trim());
    assert!(info.contains(&key), "{info}");
    let path = Path::new(DIR).join("../../schemas/mfdk-status-v1.schema.json");
    let schema: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let schema = jsonschema::draft202012::new(&schema).unwrap();
    // Published every 100 ms, so it may still name the state before.
    let status = loop {
        let (code, body) = get("/status");
        assert_eq!(code, 200, "{body}");
        let status: serde_json::Value = serde_json::from_str(&body).unwrap();
        if status["lifecycle"] == "producing" || Instant::now() > deadline {
            break status;
        }
        thread::sleep(Duration::from_millis(50));
    };
    let errors: Vec<String> = schema.iter_errors(&status).map(|e| e.to_string()).collect();
    assert!(errors.is_empty(), "{errors:#?}\n{status:#}");
    assert_eq!(status["lifecycle"], "producing", "{status:#}");
    assert_eq!(status["build"]["libmxlSha256"], sha, "{status:#}");
    let (_, delivering) = get("/delivering");
    assert!(delivering.contains(r#""atClock":true"#), "{delivering}");
    // SAFETY: kill reads its two integer arguments.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    assert_eq!(wait(&mut child, Duration::from_secs(5)), Some(0));
}

#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn another_producer_of_the_flow_ends_the_process_with_73() {
    let mut b = Booking::new("foreign");
    b.write(
        "parameters.json",
        r#"{"grain_rate":{"numerator":50,"denominator":1}}"#,
    );
    let mut child = b.command().stdout(Stdio::piped()).spawn().unwrap();
    let lines = lines(&mut child);
    wait_for(&lines, "mfdk: ready");
    // SAFETY: the path holds the domain runtime's libmxl.
    let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let dir = b.dir.join("mxl");
    let def = Domain::open(&libmxl, &dir).unwrap().flow_def(FLOW).unwrap();
    let path = CString::new(dir.to_str().unwrap()).unwrap();
    let json = CString::new(def).unwrap();
    // A second ahead of the process's writes.
    let rate = Rate::new(50, 1).unwrap();
    let mxl = Mxl::new(&libmxl);
    let ahead = mxl.index_at(rate, mxl.now()) + 50;
    let mut writer = ptr::null_mut();
    let mut config = mxlFlowConfigInfo::default();
    let mut created = false;
    let mut info = mxlGrainInfo::default();
    let mut payload = ptr::null_mut();
    // SAFETY: the strings are NUL-terminated and outlive the calls, the
    // out-pointers are valid, and the writer and the instance are released
    // once, after the grain they open is committed.
    unsafe {
        let instance = libmxl.mxlCreateInstance(path.as_ptr(), c"".as_ptr());
        assert!(!instance.is_null());
        let status = libmxl.mxlCreateFlowWriter(
            instance,
            json.as_ptr(),
            ptr::null(),
            &mut writer,
            &mut config,
            &mut created,
        );
        assert_eq!(status, MXL_STATUS_OK);
        let status = libmxl.mxlFlowWriterOpenGrain(writer, ahead, &mut info, &mut payload);
        assert_eq!(status, MXL_STATUS_OK);
        info.validSlices = info.totalSlices;
        assert_eq!(
            libmxl.mxlFlowWriterCommitGrain(writer, &info),
            MXL_STATUS_OK
        );
        let code = wait(&mut child, Duration::from_secs(5));
        libmxl.mxlReleaseFlowWriter(instance, writer);
        libmxl.mxlDestroyInstance(instance);
        assert_eq!(code, Some(73));
    }
}

// Three lockstep engines form a set: slot 0 initialises it, adds the
// other two and promotes them; each engine commits ticks to the member
// flow of its slot, the same grains as every other engine, and ends clean
// on a SIGTERM.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_lockstep_set_of_three_runs() {
    Set::new("n3", 3, false).run();
}

// Two engines and a witness form a set the same way.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_two_plus_witness_set_runs() {
    let set = Set::new("2w", 2, true);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _witness = set.witness(&runtime);
    set.run();
}

// An engine killed with SIGKILL is started again with its store, as a pod
// restarted in place is, or with its store emptied, as a pod without a
// volume is. It takes the set's state, resumes and turns ready whichever
// slot it holds, and the set commits alike after it. The API holds the
// bootstrap marker, so slot 0 on its emptied store starts no set alone.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_killed_lockstep_engine_rejoins_in_any_slot() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for empty in [false, true] {
        let mut set = Set::new(if empty { "empty" } else { "kill" }, 3, false);
        set.api(&runtime, &format!("{NAME}-1"));
        kill_each(&set, empty);
    }
}

// An engine of two and a witness rejoins the same way.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_killed_engine_of_two_plus_witness_rejoins() {
    for empty in [false, true] {
        let mut set = Set::new(if empty { "empty2w" } else { "kill2w" }, 2, true);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        set.api(&runtime, &format!("{NAME}-1"));
        let _witness = set.witness(&runtime);
        kill_each(&set, empty);
    }
}

/// Kills engine `k` with SIGKILL and starts it again with its store, or
/// with its store removed if `empty`; waits up to 60 s for it to turn
/// ready, then for it to resume if it withdrew, and for the set to commit
/// alike.
/// Kills each engine of `set` in turn with SIGKILL and starts it again,
/// its store emptied if `empty`, while the set's engines run as a
/// StatefulSet runs its pods. A store emptied is a fresh incarnation
/// the set adds anew. Each engine answers /readyz 200, which a rolling
/// update rolls the next pod on, only once it is a voter again, then
/// resumes if it withdrew and leaves restart_wait.
fn kill_each(set: &Set, empty: bool) {
    let mut run = Restarting::new(set);
    run.join_and_commit_alike(&[]);
    for k in 0..set.engines.len() {
        let (child, out) = &mut run.engines.0[k];
        child.kill().unwrap();
        child.wait().unwrap();
        if empty {
            fs::remove_dir_all(set.dir.join(k.to_string())).unwrap();
        }
        let mut again = set.engines[k]
            .command()
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        *out = lines(&mut again);
        *child = again;
        run.said[k].clear();
        let store = if empty { "emptied" } else { "kept" };
        // Ready on /readyz, as Kubernetes reads it, only as a voter.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            run.tend();
            let addr = run.said[k]
                .lines()
                .rev()
                .find_map(|l| l.strip_prefix("mfdk: ops listener on "))
                .map(str::to_owned);
            if addr.and_then(|a| ops_code(&a, "/readyz")) == Some(200) {
                // /replicas is published every 100 ms, so it may lag.
                let at = Instant::now();
                let voter = || {
                    let v = page(&run.said[k], "/replicas").unwrap_or_default()["voters"].clone();
                    v.as_array()
                        .is_some_and(|v| v.iter().any(|v| v["self"] == true))
                };
                while !voter() {
                    assert!(
                        at.elapsed() < Duration::from_secs(1),
                        "engine {k} restarted, its store {store}: ready as no voter"
                    );
                    thread::sleep(Duration::from_millis(10));
                }
                break;
            }
            assert!(
                Instant::now() < deadline,
                "engine {k} restarted, its store {store}, exits {:?}: never ready\n{}{}",
                run.exits,
                run.said.join("\n"),
                statuses(&run.said)
            );
            thread::sleep(Duration::from_millis(20));
        }
        // Then resumed if it withdrew, out of restart_wait, and alike.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            run.tend();
            let said = &run.said[k];
            let withdrawn = said
                .lines()
                .rev()
                .find(|l| *l == "mfdk: withdrawn" || *l == "mfdk: resumed")
                == Some("mfdk: withdrawn");
            let status = page(said, "/status").unwrap_or_default();
            if !withdrawn && status["lifecycle"] != "restart_wait" {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "engine {k} restarted, its store {store}: {status}\n{said}"
            );
            thread::sleep(Duration::from_millis(20));
        }
        run.join_and_commit_alike(&[]);
    }
    run.end();
}

/// The body of a GET of `path` on the ops listener an engine logged last
/// in `said`, as JSON, or `None` while nothing answers there.
fn page(said: &str, path: &str) -> Option<serde_json::Value> {
    let addr = said
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("mfdk: ops listener on "))?;
    let mut stream = std::net::TcpStream::connect(addr).ok()?;
    let get = format!("GET {path} HTTP/1.1\r\n\r\n");
    std::io::Write::write_all(&mut stream, get.as_bytes()).ok()?;
    let mut out = String::new();
    stream.read_to_string(&mut out).ok()?;
    serde_json::from_str(out.split_once("\r\n\r\n")?.1).ok()
}

/// Each engine's /status.
fn statuses(said: &[String]) -> String {
    let each = said.iter().enumerate();
    each.map(|(k, s)| format!("engine {k} /status: {:?}\n", page(s, "/status")))
        .collect()
}

// An engine whose store belongs to a booking of another config hash, the
// booking edited in place, is refused with exit 78 and the store kept.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn an_engine_restarted_under_another_config_is_refused() {
    let set = Set::new("edited", 3, false);
    let open = || Store::open(&set.dir.join("0"), store_bound(1 << 20)).unwrap();
    open().bind_config(&[0; 32]).unwrap();
    refused(&set.engines[0].run(), "another config hash");
    let store = open();
    store
        .bind_config(&[0; 32])
        .expect("the store is still bound");
    store
        .identity(|| unreachable!("the store kept its incarnation"))
        .unwrap();
}

// An engine is a slot of a set the profile allows: a pod name past the
// engine count has no member flows the booking gives, and lockstep runs
// an odd count within the replicas, 2 + W two engines.
#[test]
fn an_engine_outside_the_set_the_profile_allows_is_refused() {
    let mut set = Set::new("slot", 3, false);
    let b = &mut set.engines[0];
    b.set("MFDK_POD_NAME", "tc-3");
    refused(
        &b.run(),
        "MFDK_POD_NAME tc-3: not a slot of the 3 engines of tc",
    );
    b.set("MFDK_POD_NAME", "tc-0");
    b.set("MFDK_ENGINES", "4");
    refused(&b.run(), "lockstep runs an odd count from 3 to 7 engines");
    let mut set = Set::new("size", 2, true);
    let b = &mut set.engines[0];
    b.set("MFDK_ENGINES", "3");
    refused(&b.run(), "MFDK_ENGINES 3: 2 + W runs 2 engines");
}

// The gate Job of a roll of a whole set whose voters all hear each
// other passes at once.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn the_roll_gate_lets_a_whole_set_roll() {
    let set = Set::new("gate", 3, false);
    let (_children, said) = set.start();
    let ops: Vec<&str> = said
        .iter()
        .map(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("mfdk: ops listener on "))
                .unwrap()
        })
        .collect();
    let out = Command::new(bin())
        .arg("--mfdk-gate")
        .arg("--rolling=engines")
        .arg(format!("--engines={}", ops.join(",")))
        .arg("--voters=3")
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{log}");
}

// A replica that loses its majority stays ready through T_unready, so a
// short partition takes no engine out of the Service, and then answers
// unready while it still runs.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_replica_without_its_majority_turns_unready_after_t_unready() {
    let set = Set::new("majority", 3, false);
    let (mut children, said) = set.start();
    let ops = said[2]
        .lines()
        .find_map(|l| l.strip_prefix("mfdk: ops listener on "))
        .unwrap();
    assert_eq!(ops_code(ops, "/readyz"), Some(200));
    for (child, _) in &mut children.0[..2] {
        child.kill().unwrap();
        child.wait().unwrap();
    }
    let lost = Instant::now();
    let unready = loop {
        if ops_code(ops, "/readyz") == Some(503) {
            break lost.elapsed();
        }
        assert!(
            lost.elapsed() < Duration::from_secs(60),
            "engine 2 stayed ready"
        );
        thread::sleep(Duration::from_millis(50));
    };
    let hold = Duration::from_nanos(mfdk_replica::witness::T_UNREADY_NS);
    assert!(
        unready >= hold - Duration::from_secs(1),
        "unready after {unready:?}"
    );
}

// A roll SIGTERMs one engine of three. The API says its pod does not run
// the update revision, so it departs through the gate: it turns unready,
// its Departure commits, it writes until A and leaves with exit 0, its
// member flow removed. If it leads, it hands the leadership over first,
// and its successor may stamp the Departure before it waits. Every grain
// two engines committed is the same, and the other two commit through A
// and on, so the merge reads no splice.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn an_engine_rolled_departs_while_the_set_commits_on() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut set = Set::new("roll", 3, false);
    set.api(&runtime, "tc-2");
    let (mut children, said) = set.start();
    // SAFETY: the path holds the domain runtime's libmxl.
    let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let domain = Domain::open(&libmxl, &set.dir.join("mxl")).unwrap();
    let mxl = Mxl::new(&libmxl);
    let rate = Rate::new(50, 1).unwrap();
    let readers: Vec<_> = (0..3)
        .map(|k| {
            let member = member_flow_id(FLOW, k);
            domain.reader(&member, Format::Data, rate).unwrap()
        })
        .collect();
    // The grains each engine committed, by tick, from the SIGTERM until
    // ten ticks the other two committed after the exit.
    let mut grains: BTreeMap<u64, [Option<Vec<u8>>; 3]> = BTreeMap::new();
    let read = |grains: &mut BTreeMap<u64, [Option<Vec<u8>>; 3]>| {
        for (i, r) in readers.iter().enumerate() {
            let Ok(head) = r.head() else { continue };
            for t in head.saturating_sub(8)..=head {
                if let Ok(g) = r.grain(t) {
                    grains.entry(t).or_default()[i] = Some(g.payload.to_vec());
                }
            }
        }
    };
    let k = 2;
    let (child, lines) = &mut children.0[k];
    let ops = said[k]
        .lines()
        .find_map(|l| l.strip_prefix("mfdk: ops listener on "))
        .unwrap();
    assert_eq!(ops_code(ops, "/readyz"), Some(200));
    // Only a hang reaches it: a departure ends within its grace, 150 s.
    let hang = Duration::from_secs(300);
    let sent = Instant::now();
    // SAFETY: kill reads its two integer arguments.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    // The departing engine answers unready before it stops answering.
    let mut unready = false;
    let status = loop {
        read(&mut grains);
        unready = unready || ops_code(ops, "/readyz") == Some(503);
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(sent.elapsed() < hang, "engine {k} hangs in its departure");
        thread::sleep(Duration::from_millis(10));
    };
    let exited = mxl.index_at(rate, mxl.now());
    // Ten ticks take 200 ms; a thousand reads take 10 s at least.
    for n in 0.. {
        read(&mut grains);
        let both = grains
            .range(exited..)
            .filter(|(_, g)| g[0].is_some() && g[1].is_some())
            .count();
        if both >= 10 {
            break;
        }
        assert!(n < 1000, "the others committed {both} ticks after the exit");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(status.code(), Some(0));
    assert!(unready, "engine {k} never answered /readyz 503");
    let said: Vec<String> = lines.iter().collect();
    let departing = said
        .iter()
        .position(|l| l == "mfdk: departing: roll, gated")
        .unwrap_or_else(|| panic!("{said:#?}"));
    let steps: Vec<(usize, &str)> = said
        .iter()
        .enumerate()
        .skip(departing)
        .filter_map(|(i, l)| Some((i, l.strip_prefix("mfdk: departure: ")?)))
        .map(
            |(i, l)| match l.starts_with("its Departure committed, writing until ") {
                true => (i, "write"),
                false => (i, l),
            },
        )
        .collect();
    let names: Vec<&str> = steps.iter().map(|&(_, l)| l).collect();
    let handed = names.first() == Some(&"handing the leadership over");
    let rest = &names[usize::from(handed)..];
    assert!(
        rest == ["waiting at the gate", "write", "leaving"]
            || (handed && rest == ["write", "leaving"]),
        "{said:#?}"
    );
    // Unready from its first Wait or Write on, and so until it leaves.
    let first = steps[usize::from(handed)].0;
    let next = steps[usize::from(handed) + 1].0;
    let readiness = said[departing..next]
        .iter()
        .rev()
        .find(|l| l.as_str() == "mfdk: ready" || l.as_str() == "mfdk: not ready");
    assert_eq!(
        readiness.map(String::as_str),
        Some("mfdk: not ready"),
        "{said:#?}"
    );
    assert!(
        !said[first..].iter().any(|l| l == "mfdk: ready"),
        "{said:#?}"
    );
    assert!(!said.iter().any(|l| l.contains("unfinished")), "{said:#?}");
    let a: u64 = said
        .iter()
        .find_map(|l| l.strip_prefix("mfdk: departure: its Departure committed, writing until "))
        .unwrap()
        .parse()
        .unwrap();
    let member = member_flow_id(FLOW, k as u32);
    assert!(
        !set.dir
            .join("mxl")
            .join(format!("{member}.mxl-flow"))
            .exists()
    );
    for (t, g) in &grains {
        let committed: Vec<&Vec<u8>> = g.iter().flatten().collect();
        assert!(committed.windows(2).all(|w| w[0] == w[1]), "tick {t}");
        if g[k].is_some() {
            assert!(mxl.time_of(rate, *t) < a, "tick {t} committed from A on");
        }
    }
    let both = |t: &u64| grains[t][0].is_some() && grains[t][1].is_some();
    let starts: Vec<u64> = grains
        .keys()
        .filter(|t| both(t))
        .map(|&t| mxl.time_of(rate, t))
        .collect();
    assert!(starts.iter().any(|&s| s < a), "no tick committed before A");
    assert!(
        starts.iter().any(|&s| s >= a),
        "no tick committed from A on"
    );
}
