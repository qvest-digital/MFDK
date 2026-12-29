//! The generator's binary as a pod runs it: the start checks refuse an
//! instance with exit 78 before any libmxl call, and with a domain runtime
//! the process writes its flow until a SIGTERM, then removes it and exits
//! 0, or exits 75 on a domain it cannot open.

mod process;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::io::Read;
use std::os::fd::AsRawFd;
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

use process::{
    Booking, Restarting, Set, copied, lines, ops_code, ops_get, ops_read, past_budget, refused,
    wait, wait_for,
};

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
// io.json that configures an output twice or a port the function does not
// declare are refused before anything is opened.
#[test]
fn an_instance_it_cannot_run_is_refused() {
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
    refused(&b.run(), "configures output timecode 2 times");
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
    wait_for(&lines, "mfdk: signal 15, draining");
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

// An MXL domain the process may read but not write takes no output: the
// process ends on the flow it cannot create, and never turned ready.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_domain_it_cannot_write_never_turns_ready() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::process::CommandExt;
    let b = Booking::new("unwritable");
    let mxl = b.dir.join("mxl");
    std::fs::set_permissions(&mxl, std::fs::Permissions::from_mode(0o555)).unwrap();
    let mut command = b.command();
    // Root writes whatever the mode says: its child runs as the library's
    // owner, who can load it, or else as nobody.
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        let owner = std::fs::metadata(LIBMXL_PATH).unwrap().uid();
        let user = if owner == 0 { 65534 } else { owner };
        let mut chown = std::process::Command::new("chown");
        let chown = chown.arg("-R").arg(user.to_string()).arg(&b.dir);
        assert!(chown.status().unwrap().success());
        command.uid(user);
    }
    // Not through `lines`: libmxl prints lines of its own between the log's.
    let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
    let code = wait(&mut child, Duration::from_secs(10));
    let mut said = String::new();
    let mut stdout = child.stdout.take().unwrap();
    stdout.read_to_string(&mut said).unwrap();
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("mxlCreateFlowWriter failed"), "{said}");
    assert!(!said.contains(r#""msg":"ready""#), "{said}");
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
    let mut b = Booking::new("metrics");
    let api = process::free();
    b.set("MFDK_API_LISTEN", &api);
    b.set("MFDK_AUTH_MODE", "token");
    b.set("MFDK_API_TOKEN", "held");
    let mut child = b.command().stdout(Stdio::piped()).spawn().unwrap();
    let lines = lines(&mut child);
    let said = wait_for(&lines, "mfdk: ready");
    let addr = said
        .lines()
        .find_map(|l| l.strip_prefix("mfdk: ops listener on "))
        .unwrap_or_else(|| panic!("no ops listener in:\n{said}"));
    let get = |path: &str| process::ops_response(addr, path).unwrap();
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
    // The command API's sign-in reports to the same page.
    for token in ["held", "other"] {
        use std::io::{Read, Write};
        let mut s = std::net::TcpStream::connect(&api).unwrap();
        let head = format!("Host: {api}\r\nAuthorization: Bearer {token}\r\nConnection: close");
        write!(s, "GET /api/v1/state HTTP/1.1\r\n{head}\r\n\r\n").unwrap();
        s.read_to_string(&mut String::new()).unwrap();
    }
    let checked = get("/metrics").1;
    assert!(
        checked.contains("mfdk_auth_mode{mode=\"token\"} 1\n"),
        "{checked}"
    );
    for outcome in ["ok", "refused"] {
        let labels = format!("{{method=\"token\",outcome=\"{outcome}\"}}");
        let one = format!("mfdk_auth_requests_total{labels} 1\n");
        assert!(checked.contains(&one), "{checked}");
    }
    // So do its view streams.
    let url = format!("ws://{api}/api/v1/ws").parse().unwrap();
    let request =
        tungstenite::ClientRequestBuilder::new(url).with_header("Authorization", "Bearer held");
    let stream = std::net::TcpStream::connect(&api).unwrap();
    let _view = tungstenite::client(request, stream).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !get("/metrics").1.contains("mfdk_ui_connections 1\n") {
        assert!(Instant::now() < deadline, "the view stream is not counted");
        thread::sleep(Duration::from_millis(50));
    }
    process::commands_count(&api, addr);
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
            // The function reads no input and declares no secret, so it has
            // neither's series.
            .filter(|s| all || !(s.labels.contains_key("input") || s.labels.contains_key("secret")))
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

// A singleton in a cluster reads its inputs at its first start, here
// none, so M is 0, and creates the bootstrap marker. A replacement takes
// the marker's values instead: with a marker carrying M 30 ms, its flow
// publishes the earliest commit E = M + K 30 ms later. A reinstall under
// the same name meets the earlier instance's marker, of another UID, and
// starts as a first start does, at M 0.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_replaced_singleton_starts_at_the_markers_margin() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let earliest = |name: &str, bootstrap: Option<String>| {
        let mut b = Booking::new(name);
        b.in_cluster(&runtime, bootstrap);
        let mut child = b.command().stdout(Stdio::piped()).spawn().unwrap();
        let lines = lines(&mut child);
        wait_for(&lines, "mfdk: ready");
        // SAFETY: the path holds the domain runtime's libmxl.
        let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
        let def = Domain::open(&libmxl, &b.dir.join("mxl"))
            .unwrap()
            .flow_def(FLOW)
            .unwrap();
        let def: serde_json::Value = serde_json::from_str(&def).unwrap();
        // SAFETY: kill reads its two integer arguments.
        assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
        assert_eq!(wait(&mut child, Duration::from_secs(5)), Some(0));
        let e = def["tags"]["urn:x-mfdk:earliest-commit-ns"][0].as_str();
        e.unwrap().parse::<i64>().unwrap()
    };
    let first = earliest("marker-first", None);
    let timing = mfdk_replica::contact::Timing {
        w: 8_000_000,
        g: 6_000_000,
        d: 10_000_000,
        m: 30_000_000,
        cap: 100_000_000,
    };
    let replaced = earliest(
        "marker-replaced",
        Some(process::bootstrap(&timing, process::INSTANCE)),
    );
    assert_eq!(replaced - first, 30_000_000);
    let reinstalled = earliest(
        "marker-reinstalled",
        Some(process::bootstrap(&timing, "earlier")),
    );
    assert_eq!(reinstalled, first, "a reinstall took the earlier marker");
}

// A live instance has a worker that must stop before libmxl unloads,
// including when an assertion unwinds the test.
struct HeldWriter<'a> {
    lib: &'a Libmxl,
    instance: mxl_sys::mxlInstance,
    writer: mxl_sys::mxlFlowWriter,
}

impl<'a> HeldWriter<'a> {
    fn open(libmxl: &'a Libmxl, path: &std::ffi::CStr, json: &std::ffi::CStr) -> Self {
        let mut config = mxlFlowConfigInfo::default();
        let mut created = false;
        // SAFETY: both strings outlive the calls, the out-pointers are valid
        // and the guard releases the handles before the library unloads.
        unsafe {
            let instance = libmxl.mxlCreateInstance(path.as_ptr(), c"".as_ptr());
            assert!(!instance.is_null());
            let mut held = HeldWriter {
                lib: libmxl,
                instance,
                writer: ptr::null_mut(),
            };
            let status = libmxl.mxlCreateFlowWriter(
                instance,
                json.as_ptr(),
                ptr::null(),
                &mut held.writer,
                &mut config,
                &mut created,
            );
            assert_eq!((status, created), (MXL_STATUS_OK, false));
            held
        }
    }
}

impl Drop for HeldWriter<'_> {
    fn drop(&mut self) {
        // SAFETY: this guard owns both handles and borrows the loaded library.
        unsafe {
            if !self.writer.is_null() {
                self.lib.mxlReleaseFlowWriter(self.instance, self.writer);
            }
            self.lib.mxlDestroyInstance(self.instance);
        }
    }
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
    let mut info = mxlGrainInfo::default();
    let mut payload = ptr::null_mut();
    // SAFETY: the strings are NUL-terminated and outlive the calls, the
    // out-pointers are valid, and the writer and the instance are released
    // once, after the grain they open is committed.
    unsafe {
        let held = HeldWriter::open(&libmxl, &path, &json);
        let status = libmxl.mxlFlowWriterOpenGrain(held.writer, ahead, &mut info, &mut payload);
        assert_eq!(status, MXL_STATUS_OK);
        info.validSlices = info.totalSlices;
        assert_eq!(
            libmxl.mxlFlowWriterCommitGrain(held.writer, &info),
            MXL_STATUS_OK
        );
        let code = wait(&mut child, Duration::from_secs(5));
        drop(held);
        assert_eq!(code, Some(73));
    }
}

#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_flow_taken_over_from_a_writer_ahead_is_written_past_its_head() {
    for (num, den) in [(25, 1), (50, 1), (60000, 1001)] {
        taken_over_ahead(num, den, None);
    }
}

#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_lockstep_engine_takes_over_its_member_past_the_held_head() {
    taken_over_ahead(50, 1, Some(Set::new("held", 3, false)));
}

fn taken_over_ahead(num: i64, den: i64, set: Option<Set>) {
    let mut b = Booking::new(&format!("ahead-{num}-{}", set.is_some()));
    b.write(
        "parameters.json",
        &format!(r#"{{"grain_rate":{{"numerator":{num},"denominator":{den}}}}}"#),
    );
    let (dir, flow) = if let Some(set) = &set {
        let dir = set.dir.join("mxl");
        let flow = member_flow_id(FLOW, 0);
        b.set("MFDK_MXL_DOMAIN", dir.to_str().unwrap());
        b.write(
            "io.json",
            &format!(
                r#"[{{"direction":"Output","port":"{PORT}","type":"MxlFlow","id":"{flow}"}}]"#
            ),
        );
        (dir, flow)
    } else {
        (b.dir.join("mxl"), FLOW.to_owned())
    };
    let mut old = b.command().stdout(Stdio::piped()).spawn().unwrap();
    wait_for(&lines(&mut old), "mfdk: ready");
    // SAFETY: the path holds the domain runtime's libmxl.
    let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let domain = Domain::open(&libmxl, &dir).unwrap();
    let rate = Rate::new(num, den).unwrap();
    let reader = domain.reader(&flow, Format::Data, rate).unwrap();
    let path = CString::new(dir.to_str().unwrap()).unwrap();
    let json = CString::new(domain.flow_def(&flow).unwrap()).unwrap();
    let mxl = Mxl::new(&libmxl);
    let mut info = mxlGrainInfo::default();
    let mut payload = ptr::null_mut();
    // SAFETY: the strings are NUL-terminated and outlive the calls, the
    // out-pointers are valid, each grain opened is committed before the
    // next opens, and the writer and the instance are released once.
    unsafe {
        let held = HeldWriter::open(&libmxl, &path, &json);
        // The process ends; the flow stays, held by the writer here.
        assert_eq!(libc::kill(old.id() as i32, libc::SIGTERM), 0);
        assert_eq!(wait(&mut old, Duration::from_secs(5)), Some(0));
        // The lane opens the existing definition before it chooses its first
        // tick and reads the head. A write lease blocks that open until the
        // raw writer has committed, so far ahead that no set-up gets past it.
        // Poll the lease without SIGIO.
        let definition = fs::File::options()
            .write(true)
            .open(domain.flow_path(&flow).join("flow_def.json"))
            .unwrap();
        let fd = definition.as_raw_fd();
        assert_eq!(libc::fcntl(fd, libc::F_SETLEASE, libc::F_WRLCK), 0);
        assert_eq!(libc::fcntl(fd, libc::F_SETOWN, 0), 0);
        let spawn = |engine: &Booking| {
            let mut child = engine.command().stdout(Stdio::piped()).spawn().unwrap();
            let said = lines(&mut child);
            (child, said)
        };
        // Slot 0 needs every peer before it can start. Only slot 0
        // opens the held member's definition and breaks the lease.
        let engines = set
            .as_ref()
            .map_or(std::slice::from_ref(&b), |s| &s.engines);
        let mut children = process::Engines(engines.iter().map(spawn).collect());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let lease = libc::fcntl(fd, libc::F_GETLEASE);
            assert!(lease >= 0);
            if lease != libc::F_WRLCK {
                break;
            }
            assert!(Instant::now() < deadline, "no definition read");
            thread::sleep(Duration::from_millis(1));
        }
        let now = mxl.now();
        let ahead = mxl.index_at(rate, now + 2_000_000_000);
        for i in mxl.index_at(rate, now) + 1..=ahead {
            let status = libmxl.mxlFlowWriterOpenGrain(held.writer, i, &mut info, &mut payload);
            assert_eq!(status, MXL_STATUS_OK);
            info.validSlices = info.totalSlices;
            assert_eq!(
                libmxl.mxlFlowWriterCommitGrain(held.writer, &info),
                MXL_STATUS_OK
            );
        }
        assert_eq!(reader.head(), Ok(ahead));
        drop(definition);
        let said = &children.0[0].1;
        let deadline = Instant::now() + Duration::from_secs(10);
        let selected = format!(
            "mfdk: an output's flow holds commits from another writer up to before tick {}: the lane starts there,",
            ahead + 1
        );
        let mut logged = false;
        while !logged && Instant::now() < deadline {
            logged = said
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .is_ok_and(|l| l.starts_with(&selected));
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        let head = loop {
            match reader.head() {
                Ok(h) if h == ahead && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(2))
                }
                h => break h,
            }
        };
        drop(held);
        assert!(logged, "{num}/{den}: missing {selected}");
        let head = head.unwrap();
        assert!(
            head > ahead,
            "{num}/{den}: the head went from {ahead} to {head}, not past it"
        );
        if let Some(set) = &set {
            for (_, said) in &children.0[1..] {
                wait_for(said, "mfdk: ready");
            }
            set.commit_alike_from(3, ahead + 1);
        }
        children.end();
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

/// Has the dynamic linker put the C `source` before libc in `instances`, as
/// a library `name`. Built in cargo's directory, as an instance's can be
/// mounted `noexec`.
fn preload(name: &str, source: &str, instances: &mut [Booking]) {
    let file = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}.c"));
    let library = file.with_extension("so");
    fs::write(&file, source).unwrap();
    let mut cc = Command::new("cc");
    cc.args(["-D_GNU_SOURCE", "-shared", "-fPIC", "-o"]);
    assert!(cc.args([&library, &file]).status().unwrap().success());
    for b in instances {
        b.set("LD_PRELOAD", library.to_str().unwrap());
    }
}

/// Makes `instances` take 500 ms for the memory lock, which runs once the
/// lane is built.
fn lock_slowly(name: &str, instances: &mut [Booking]) {
    let slow = "#include <sys/syscall.h>\n#include <unistd.h>\n\
                int mlockall(int flags) { usleep(500000); return syscall(SYS_mlockall, flags); }\n";
    preload(name, slow, instances);
}

// A set-up that takes many ticks between the lane's build and its loop
// makes an engine start later. It does not end it past its catch-up
// budget: started again, it would only be as slow again.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_set_whose_set_up_takes_many_ticks_runs() {
    let mut set = Set::new("slow-n3", 3, false);
    lock_slowly("slow-n3", &mut set.engines);
    set.run();
}

// A step of the clock an engine reads reaches its series and its log. The
// clock steps back, as a step ahead can end the engine past its catch-up
// budget.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_clock_step_is_counted_and_logged() {
    let mut set = Set::new("clock-step", 3, false);
    let stepped = set.dir.join("stepped");
    let source = format!(
        "#include <errno.h>\n#include <sys/syscall.h>\n#include <time.h>\n#include <unistd.h>\n\
         int clock_gettime(clockid_t id, struct timespec *t) {{\n\
           int r = syscall(SYS_clock_gettime, id, t), e = errno;\n\
           if (r == 0 && id == CLOCK_TAI && access(\"{}\", F_OK) == 0) t->tv_sec -= 1;\n\
           errno = e;\n\
           return r;\n\
         }}\n",
        stepped.display()
    );
    preload("clock-step", &source, &mut set.engines[2..]);
    let (engines, said) = set.start();
    let ops = said[2]
        .lines()
        .find_map(|l| l.strip_prefix("mfdk: ops listener on "))
        .unwrap();
    let steps = || process::series(ops, "mfdk_clock_steps_total");
    assert_eq!(steps(), 0.0);
    fs::write(&stepped, "").unwrap();
    wait_for(&engines.0[2].1, "mfdk: the clock stepped, 1 steps so far");
    let deadline = Instant::now() + Duration::from_secs(10);
    while steps() < 1.0 {
        assert!(Instant::now() < deadline, "the step is not in the series");
        thread::sleep(Duration::from_millis(20));
    }
}

// Nor does a singleton skip the ticks of that time: it starts after them.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_singleton_whose_set_up_takes_many_ticks_starts_after_them() {
    let mut b = Booking::new("slow");
    lock_slowly("slow", std::slice::from_mut(&mut b));
    let mut child = b.command().stdout(Stdio::piped()).spawn().unwrap();
    let said = lines(&mut child);
    let mut all = wait_for(&said, "mfdk: ready");
    // SAFETY: kill reads its two integer arguments.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    assert_eq!(wait(&mut child, Duration::from_secs(10)), Some(0));
    all.extend(said.iter());
    assert!(!all.contains("not computed"), "{all}");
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

// The witness starts without a log. After replication it must report
// the group so the leader can promote it alongside the second engine.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_two_plus_witness_learner_becomes_a_voter() {
    let set = Set::new("promote2w", 2, true);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let witness = set.witness(&runtime);
    let _engines = set.spawn();
    let voters = set.voters.iter().map(|v| v.0);
    let wait = witness.raft.wait(Some(Duration::from_secs(10)));
    runtime
        .block_on(wait.voter_ids(voters, "the witness becomes a voter"))
        .unwrap();
}

// Without reports from the other slots, slot 0 cannot rule out a live set.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn slot_0_alone_stays_unready_and_writes_no_member_flow() {
    for (name, engines, witness) in [("lone-n3", 3, false), ("lone-2w", 2, true)] {
        let set = Set::new(name, engines, witness);
        let mut child = set.engines[0]
            .command()
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let said = lines(&mut child);
        let mut children = process::Engines(vec![(child, said)]);
        let (child, said) = &mut children.0[0];
        let deadline = Instant::now() + Duration::from_secs(10);
        let ops = loop {
            let line = said
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("no ops listener line");
            assert_ne!(line, "mfdk: ready", "{name}");
            if let Some(addr) = line.strip_prefix("mfdk: ops listener on ") {
                break addr.to_owned();
            }
        };
        let member = member_flow_id(FLOW, 0);
        let flow = set.dir.join("mxl").join(format!("{member}.mxl-flow"));
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            assert_eq!(
                process::ops_response(&ops, "/readyz").unwrap().0,
                503,
                "{name}"
            );
            assert!(!flow.try_exists().unwrap(), "{name}: member flow published");
            thread::sleep(Duration::from_millis(20));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!said.iter().any(|line| line == "mfdk: ready"), "{name}");
    }
}

// A replacement with no marker or store learns the epoch from the live
// set. The restart must keep that record so the next start can join.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn slot_0_restarts_to_join_the_group_it_heard() {
    let set = Set::new("rejoin-zero", 3, false);
    let (mut engines, _) = set.start();
    let (child, said) = &mut engines.0[0];
    child.kill().unwrap();
    child.wait().unwrap();
    fs::remove_dir_all(set.dir.join("0")).unwrap();
    let spawn = || {
        set.engines[0]
            .command()
            .stdout(Stdio::piped())
            .spawn()
            .unwrap()
    };
    *child = spawn();
    *said = lines(child);
    assert_eq!(wait(child, Duration::from_secs(10)), Some(75));
    let text = said.iter().collect::<Vec<_>>().join("\n");
    assert!(
        text.contains("mfdk: exit 75: rejoin: slot 0 heard a group epoch"),
        "{text}"
    );
    *child = spawn();
    *said = lines(child);
    wait_for(said, "mfdk: ready");
}

// An engine whose store belongs to an instance of another config hash, the
// instance edited in place, is refused with exit 78 and the store kept.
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
// engine count has no member flows the instance gives, and lockstep runs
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
    process::unstalled(|attempt| {
        let set = Set::new(&format!("gate-{attempt}"), 3, false);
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
        Ok(())
    });
}

// A replica that loses its majority stays ready through T_unready, so a
// short partition takes no engine out of the Service, and then answers
// unready while it still runs. A stall of the host can end engine 2 past
// its catch-up budget once the others are gone, and its listener then
// answers nothing, which proves nothing either way: the test tries again
// on a new set, three attempts at most. Any other exit fails it. Alone, it
// has no majority to verify its clock against, and its series says so.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_replica_without_its_majority_turns_unready_after_t_unready() {
    for attempt in 0..3 {
        let set = Set::new(&format!("majority-{attempt}"), 3, false);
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
            if ops_code(ops, "/readyz") == Some(503)
                && let Ok(page) = ops_read(ops, "/metrics")
            {
                let unverified = page.lines().any(|l| l == "mfdk_clock_verified 0");
                assert!(unverified, "{page}");
                break Some(lost.elapsed());
            }
            let (child, lines) = &mut children.0[2];
            if let Some(status) = child.try_wait().unwrap() {
                // The engine exited, so its stdout ends within the wait.
                let mut said = String::new();
                while let Ok(l) = lines.recv_timeout(Duration::from_secs(5)) {
                    said += &(l + "\n");
                }
                let stalled = past_budget(status.code(), &said, false, false);
                assert!(stalled, "engine 2 exited {status}; it said:\n{said}");
                break None;
            }
            assert!(
                lost.elapsed() < Duration::from_secs(60),
                "engine 2 stayed ready"
            );
            thread::sleep(Duration::from_millis(50));
        };
        let Some(unready) = unready else {
            eprintln!(
                "attempt {attempt} spoiled by a stall: engine 2 ended past its catch-up budget"
            );
            continue;
        };
        let hold = Duration::from_nanos(mfdk_replica::witness::T_UNREADY_NS);
        assert!(
            unready >= hold - Duration::from_secs(1),
            "unready after {unready:?}"
        );
        return;
    }
    panic!("three attempts in a row saw a stall");
}

// A roll SIGTERMs one engine of three. The API says its pod does not run
// the update revision, so it departs through the gate: it turns unready,
// its Departure commits, it writes until A and leaves with exit 0, its
// member flow removed. If it leads, it hands the leadership over first,
// and its successor may stamp the Departure before it waits. Every grain
// two engines committed is the same, and the other two commit through A
// and on, so the merge reads no splice. A stall of the host can end another
// engine past its catch-up budget. While the set starts, that engine is
// started again, as its pod is. During the roll it leaves too few to commit
// on, which proves nothing either way: the test tries again on a new set,
// three attempts at most.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn an_engine_rolled_departs_while_the_set_commits_on() {
    let rolled = (0..3).any(|attempt| {
        let rolled = roll(attempt);
        if !rolled {
            eprintln!("attempt {attempt}: another engine ended past its catch-up budget");
        }
        rolled
    });
    assert!(rolled, "three attempts in a row saw a stall");
}

/// Rolls one engine of a new set. Returns false once a stall ended another
/// engine meanwhile, or any after the set formed and before the roll.
fn roll(attempt: u32) -> bool {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut set = Set::new(&format!("roll-{attempt}"), 3, false);
    set.api(&runtime, "tc-2");
    let mut run = Restarting::from_engines(&set, set.launch());
    run.join_and_commit_alike(&[], 0);
    let exits = run.exits.len();
    let k = 2;
    let started = Instant::now();
    let ops = loop {
        // An engine started again says its new address last.
        let ops = (run.said[k].lines().rev())
            .find_map(|l| l.strip_prefix("mfdk: ops listener on "))
            .unwrap();
        if ops_code(ops, "/readyz") == Some(200) {
            break ops.to_owned();
        }
        run.tend();
        if run.exits.len() > exits {
            return false;
        }
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "{:?}",
            run.said
        );
        thread::sleep(Duration::from_millis(10));
    };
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
                if let Some(g) = copied(r, t) {
                    let of = grains.entry(t).or_default();
                    of[i] = Some(g);
                    let committed: Vec<&Vec<u8>> = of.iter().flatten().collect();
                    assert!(committed.windows(2).all(|w| w[0] == w[1]), "tick {t}");
                }
            }
        }
    };
    // Only a hang reaches it: a departure ends within its grace, 196 s.
    let hang = Duration::from_secs(300);
    let sent = Instant::now();
    let pid = run.engines.0[k].0.id() as i32;
    // SAFETY: kill reads its two integer arguments.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    // The departing engine answers unready before it stops answering.
    let mut unready = false;
    let status = loop {
        read(&mut grains);
        unready = unready || ops_code(&ops, "/readyz") == Some(503);
        run.tend_but(k);
        if run.exits.len() > exits {
            return false;
        }
        if let Some(status) = run.engines.0[k].0.try_wait().unwrap() {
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
        run.tend_but(k);
        if run.exits.len() > exits {
            return false;
        }
        assert!(n < 1000, "the others committed {both} ticks after the exit");
        thread::sleep(Duration::from_millis(10));
    }
    let said: Vec<String> = run.engines.0[k].1.iter().collect();
    assert_eq!(status.code(), Some(0), "{said:#?}");
    assert!(unready, "engine {k} never answered /readyz 503");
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
    true
}

/// The ops listener a process logged, from what it said up to now.
fn ops_addr(said: &str) -> String {
    said.lines()
        .find_map(|l| l.strip_prefix("mfdk: ops listener on "))
        .unwrap_or_else(|| panic!("no ops listener in:\n{said}"))
        .to_owned()
}

// A singleton configured to write ahead by aheadMs publishes a write lateness
// and earliest commit that much lower than one written at the clock,
// exports the write-ahead, and turns ready.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_singleton_written_ahead_publishes_its_timing_that_much_lower() {
    let run = |name: &str, ahead_ms: u32| {
        let mut b = Booking::new(name);
        b.write(
            "parameters.json",
            &format!(
                r#"{{"redundancy":{{"enabled":false,"witness":false}},"timing":{{"aheadMs":{ahead_ms}}}}}"#
            ),
        );
        let mut child = b.command().stdout(Stdio::piped()).spawn().unwrap();
        let lines = lines(&mut child);
        let ops = ops_addr(&wait_for(&lines, "mfdk: ready"));
        let def = fs::read_to_string(flow_dir(&b, FLOW).join("flow_def.json")).unwrap();
        let metrics = ops_get(&ops, "/metrics");
        // SAFETY: kill reads its two integer arguments.
        assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
        assert_eq!(wait(&mut child, Duration::from_secs(5)), Some(0));
        (mfdk_mxl::flow::lateness(&def).unwrap(), metrics)
    };
    let ((w, e), _) = run("at-clock", 0);
    let ((w_ahead, e_ahead), metrics) = run("ahead", 20);
    let x = 20_000_000;
    assert_eq!((w_ahead, e_ahead), (w - x, e - x));
    assert!(
        metrics.contains("mfdk_output_write_ahead_seconds 0.02\n"),
        "{metrics}"
    );
}

// A set writes no earlier than the clock in this version: an engine of
// a lockstep set configured with a write-ahead within the declared
// maximum is refused before it writes.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn an_engine_of_a_set_configured_to_write_ahead_is_refused() {
    let mut set = Set::new("ahead-set", 3, false);
    let b = &mut set.engines[0];
    b.write(
        "parameters.json",
        r#"{"redundancy":{"enabled":true,"witness":false},"timing":{"aheadMs":20}}"#,
    );
    refused(
        &b.run(),
        "a replicated set writes no earlier than the clock in this version",
    );
}

// At 25p libmxl's default 200 ms ring, not the 280 ms the other tests
// take, leaves a reference reader no room ahead of the clock, so a
// configured write-ahead holds the start: the process writes nothing,
// says why, shows the hold and ends clean on SIGTERM. Past the window its
// heartbeat may stand still for, the probes find it started, alive and not
// ready, on a first start and on one that takes its values from the marker.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_ring_too_short_for_the_write_ahead_holds_the_start() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let timing = mfdk_replica::contact::Timing {
        w: 8_000_000,
        g: 6_000_000,
        d: 10_000_000,
        m: 0,
        cap: 100_000_000,
    };
    let marker = process::bootstrap(&timing, process::INSTANCE);
    ring_short_held(&runtime, "ring-short", None);
    ring_short_held(&runtime, "ring-short-marker", Some(marker));
}

fn ring_short_held(runtime: &tokio::runtime::Runtime, name: &str, marker: Option<String>) {
    let mut b = Booking::new(name);
    b.in_cluster(runtime, marker);
    fs::remove_file(b.dir.join("mxl/options.json")).unwrap();
    b.write(
        "parameters.json",
        r#"{"redundancy":{"enabled":false,"witness":false},"grain_rate":{"numerator":25,"denominator":1},"timing":{"aheadMs":40}}"#,
    );
    let mut child = b.command().stdout(Stdio::piped()).spawn().unwrap();
    let lines = lines(&mut child);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut said = String::new();
    let held = loop {
        let line = lines
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|e| panic!("no hold, {e}, in:\n{said}"));
        assert_ne!(line, "mfdk: ready", "{said}");
        said.push_str(&line);
        said.push('\n');
        if line.starts_with("mfdk: output timecode: ring bound ") {
            break line;
        }
    };
    assert!(
        held.ends_with("below the write-ahead 40000 us: not writing until stopped"),
        "{held}"
    );
    let ops = ops_addr(&said);
    let window = Duration::from_nanos(mfdk_obs::health::SUPERVISOR_WINDOW_NS);
    std::thread::sleep(window + Duration::from_secs(1));
    for (path, code) in [("/startupz", 200), ("/livez", 200), ("/readyz", 503)] {
        let (got, body) = process::ops_response(&ops, path).unwrap();
        assert_eq!(got, code, "{name}: {path}: {body}");
    }
    let metrics = ops_get(&ops, "/metrics");
    for series in [
        "mfdk_replica_start_held{reason=\"ring_short\"} 1\n",
        "mfdk_lifecycle_state{state=\"starting\"} 1\n",
    ] {
        assert!(metrics.contains(series), "{series}: {metrics}");
    }
    // SAFETY: kill reads its two integer arguments.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    assert_eq!(wait(&mut child, Duration::from_secs(5)), Some(0));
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
        let mut set = Set::new(if empty { "kill-empty" } else { "kill" }, 3, false);
        set.api(&runtime, &format!("{NAME}-1"));
        process::kill_each(&set, empty, false);
    }
}

// An engine rolled by SIGTERM whose process starts again on its store, as
// a container restarted in place does, finds its own Departure in the log
// and is ready and commits all the same, and the next one then passes the
// gate: in a set of three, and in one of two and a witness.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_departed_engine_starts_again_on_its_store() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for witness in [false, true] {
        let (name, engines) = if witness { ("back2w", 2) } else { ("back", 3) };
        let mut set = Set::new(name, engines, witness);
        set.api(&runtime, "tc-2");
        let _witness = witness.then(|| set.witness(&runtime));
        process::depart_each(&set);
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
        process::kill_each(&set, empty, false);
    }
}
