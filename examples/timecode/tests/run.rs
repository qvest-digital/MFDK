//! The generator's binary as a pod runs it: the start checks refuse a
//! booking with exit 78 before any libmxl call, and with a domain runtime
//! the process writes its flow until a SIGTERM, then removes it and exits
//! 0, or exits 75 on a domain it cannot open.

use std::collections::BTreeSet;
use std::ffi::CString;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};
use std::{fs, process, ptr, thread};

use mfdk_mxl::domain::Domain;
use mfdk_mxl::flow::Format;
use mfdk_mxl::member_flow_id;
use mfdk_replica::contact::Timing;
use mfdk_replica::node_id;
use mfdk_replica::store::{Store, store_bound};
use mfdk_replica::witness::{self, Params, Witness};
use mfdk_time::{IndexMath, Mxl, Rate};
use mxl_sys::{LIBMXL_PATH, Libmxl, MXL_STATUS_OK, mxlFlowConfigInfo, mxlGrainInfo};
use openraft::{EntryPayload, RaftLogReader};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair,
};
use tokio_rustls::rustls::crypto::ring;

const BIN: &str = env!("CARGO_BIN_EXE_mfdk-example-timecode");
const DIR: &str = env!("CARGO_MANIFEST_DIR");
const FLOW: &str = "3f2d1c6a-5b4e-4d7f-8a9b-0c1d2e3f4a5b";

/// A booking as the chart hands it over, in a directory of its own.
struct Booking {
    dir: PathBuf,
    env: Vec<(&'static str, String)>,
}

impl Booking {
    fn new(name: &str) -> Booking {
        let dir = PathBuf::from(format!("/dev/shm/mfdk-tc-{}-{name}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("config")).unwrap();
        fs::create_dir_all(dir.join("mxl")).unwrap();
        let descriptor = fs::read(Path::new(DIR).join("mfdk.descriptor.json")).unwrap();
        let mut booking = Booking {
            env: vec![
                (
                    "MFDK_DESCRIPTOR_DIGEST",
                    mfdk::__private::mfdk_describe::descriptor::sha256(&descriptor),
                ),
                ("MFDK_CHART_CONTRACT", env!("CARGO_PKG_VERSION").into()),
                ("MFDK_MODE", "1".into()),
                ("MFDK_LOCK", format!("{DIR}/mfdk.lock.json")),
                ("MFDK_CONFIG", dir.join("config").display().to_string()),
                ("MFDK_MXL_DOMAIN", dir.join("mxl").display().to_string()),
            ],
            dir,
        };
        booking.write(
            "parameters.json",
            r#"{"redundancy":{"enabled":false,"witness":false}}"#,
        );
        let io = format!(
            r#"[{{"direction":"Output","port":"timecode","type":"MxlFlow","id":"{FLOW}"}}]"#
        );
        booking.write("io.json", &io);
        booking
    }

    fn write(&mut self, name: &str, text: &str) {
        fs::write(self.dir.join("config").join(name), text).unwrap();
    }

    fn set(&mut self, name: &'static str, value: &str) {
        self.env.retain(|(n, _)| *n != name);
        self.env.push((name, value.into()));
    }

    fn command(&self) -> Command {
        let mut c = Command::new(BIN);
        c.env_clear().envs(self.env.iter().map(|(n, v)| (n, v)));
        c
    }

    fn run(&self) -> Output {
        self.command().output().unwrap()
    }
}

impl Drop for Booking {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// The process ended with exit 78 and said why on stderr.
fn refused(out: &Output, why: &str) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(78), "{stderr}");
    assert!(stderr.contains(why), "{stderr}");
}

// `--mfdk-describe` prints the descriptor the binary links, the committed
// one, with no environment at all.
#[test]
fn describe_prints_the_descriptor_without_an_environment() {
    let out = Command::new(BIN)
        .env_clear()
        .arg("--mfdk-describe")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let committed = fs::read(Path::new(DIR).join("mfdk.descriptor.json")).unwrap();
    assert_eq!(out.stdout, committed);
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

/// The lines `child` writes to stderr, read on a thread of their own.
fn lines(child: &mut Child) -> Receiver<String> {
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

/// Waits up to 10 s for `lines` to say `line`, and returns what they said.
fn wait_for(lines: &Receiver<String>, line: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut said = String::new();
    loop {
        match lines.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(l) => {
                said.push_str(&l);
                said.push('\n');
                if l == line {
                    return said;
                }
            }
            Err(e) => panic!("no {line:?}, {e}, in:\n{said}"),
        }
    }
}

fn wait(child: &mut Child, within: Duration) -> Option<i32> {
    let start = Instant::now();
    while start.elapsed() < within {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
    panic!("still running after {within:?}");
}

fn flow_dir(b: &Booking, id: &str) -> PathBuf {
    b.dir.join("mxl").join(format!("{id}.mxl-flow"))
}

// The process writes its flow and turns ready; a SIGTERM turns it unready,
// removes the flow and ends it with exit 0, well within T_drain.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_sigterm_removes_the_flow_and_exits_clean() {
    let b = Booking::new("term");
    let mut child = b.command().stderr(Stdio::piped()).spawn().unwrap();
    let lines = lines(&mut child);
    wait_for(&lines, "mfdk: ready");
    assert!(flow_dir(&b, FLOW).is_dir());
    // SAFETY: kill reads its two integer arguments.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    wait_for(&lines, "mfdk: not ready");
    assert_eq!(wait(&mut child, Duration::from_secs(5)), Some(0));
    assert!(!flow_dir(&b, FLOW).exists());
}

// An MXL domain the process cannot open at start is a dependency it cannot
// reach: exit 75, not a configuration refused.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_domain_it_cannot_open_ends_the_process_with_75() {
    let mut b = Booking::new("unreachable");
    let missing = b.dir.join("missing");
    b.set("MFDK_MXL_DOMAIN", &missing.display().to_string());
    let mut child = b.command().stderr(Stdio::piped()).spawn().unwrap();
    let code = wait(&mut child, Duration::from_secs(5));
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(code, Some(75), "{stderr}");
    assert!(stderr.contains("MXL domain"), "{stderr}");
}

// Another producer committing to the flow is a foreign writer: the process
// ends with exit 73, since nothing in it can stop the other one.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn another_producer_of_the_flow_ends_the_process_with_73() {
    let mut b = Booking::new("foreign");
    b.write(
        "parameters.json",
        r#"{"grain_rate":{"numerator":50,"denominator":1}}"#,
    );
    let mut child = b.command().stderr(Stdio::piped()).spawn().unwrap();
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

/// A set of the function on one host: every engine a process of the
/// binary, each a booking of its own in one MXL domain, and the witness
/// in the test, over loopback TLS.
struct Set {
    dir: PathBuf,
    engines: Vec<Booking>,
    /// Each voter's node id, log address and contact address; the
    /// witness last.
    voters: Vec<(u64, String, String)>,
}

impl Set {
    fn new(name: &str, engines: u32, witness: bool) -> Set {
        let dir = PathBuf::from(format!("/dev/shm/mfdk-tc-{}-{name}-set", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("mxl")).unwrap();
        pki(&dir);
        let free = || {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().to_string()
        };
        let slots = (0..engines).map(|k| k.to_string());
        let slots: Vec<String> = slots.chain(witness.then(|| witness::SLOT.into())).collect();
        let voters: Vec<(u64, String, String)> = slots
            .iter()
            .zip(1..)
            .map(|(slot, incarnation)| {
                let store = Store::open(&dir.join(slot), store_bound(1 << 20)).unwrap();
                let incarnation = store.incarnation(|| incarnation).unwrap();
                (node_id(CLUSTER, slot, incarnation), free(), free())
            })
            .collect();
        let peers = |k: usize| {
            let others = voters.iter().enumerate().filter(|(i, _)| *i != k);
            let list: Vec<String> = others
                .map(|(_, (id, log, contact))| format!("{id}={log}/{contact}"))
                .collect();
            list.join(",")
        };
        let file = |n: &str| dir.join(n).display().to_string();
        let engines = (0..engines as usize)
            .map(|k| {
                let mut b = Booking::new(&format!("{name}-{k}"));
                let (_, log, contact) = &voters[k];
                let redundancy =
                    format!(r#"{{"redundancy":{{"enabled":true,"witness":{witness}}}}}"#);
                b.write("parameters.json", &redundancy);
                b.set("MFDK_MODE", if witness { "2w" } else { "n" });
                b.set("MFDK_ENGINES", &engines.to_string());
                b.set("MFDK_STATEFULSET", "tc");
                b.set("MFDK_POD_NAME", &format!("tc-{k}"));
                b.set("MFDK_MXL_DOMAIN", &file("mxl"));
                b.set("MFDK_CLUSTER_ID", CLUSTER);
                b.set("MFDK_STORE", &file(&k.to_string()));
                b.set("MFDK_PEER_LISTEN", log);
                b.set("MFDK_CONTACT_LISTEN", contact);
                b.set("MFDK_PEERS", &peers(k));
                b.set("MFDK_TLS_CERT", &file("cert.pem"));
                b.set("MFDK_TLS_KEY", &file("key.pem"));
                b.set("MFDK_TLS_CA", &file("ca.pem"));
                b
            })
            .collect();
        Set {
            dir,
            engines,
            voters,
        }
    }

    /// Starts the witness on `runtime`.
    fn witness(&self, runtime: &tokio::runtime::Runtime) -> Witness {
        let (_, log, contact) = self.voters.last().unwrap();
        #[allow(deprecated)]
        let provider = std::sync::Arc::new(ring::default_provider());
        let file = |n: &str| self.dir.join(n).display().to_string();
        let (acceptor, connector) = mfdk_replica::net::tls(
            provider,
            &file("cert.pem"),
            &file("key.pem"),
            &file("ca.pem"),
        )
        .unwrap();
        let peers = self.voters[..self.engines.len()]
            .iter()
            .map(|(id, _, contact)| witness::Peer {
                id: *id,
                contact: contact.clone(),
            })
            .collect();
        let params = Params {
            cluster: CLUSTER.into(),
            store: self.dir.join(witness::SLOT),
            peers,
            listener: std::net::TcpListener::bind(log).unwrap(),
            contact: std::net::TcpListener::bind(contact).unwrap(),
            acceptor,
            connector,
            timing: WITNESS_START,
            draw: || unreachable!("the store records its incarnation"),
        };
        runtime.block_on(Witness::start(params)).unwrap()
    }

    /// Runs every engine until each writes its member flow, the set forms
    /// and every engine commits ticks alike, then ends each with a
    /// SIGTERM, exit 0.
    fn run(&self) {
        let mut children = Engines(
            self.engines
                .iter()
                .map(|b| {
                    let mut child = b.command().stderr(Stdio::piped()).spawn().unwrap();
                    let lines = lines(&mut child);
                    (child, lines)
                })
                .collect(),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        for k in 0..self.engines.len() {
            let member = member_flow_id(FLOW, k as u32);
            let flow = self.dir.join("mxl").join(format!("{member}.mxl-flow"));
            while !flow.is_dir() {
                assert!(Instant::now() < deadline, "engine {k} wrote no member flow");
                thread::sleep(Duration::from_millis(10));
            }
        }
        // Once the set formed, the leader names a baseline, and every
        // engine commits ticks, each the same grains.
        for (_, lines) in &children.0 {
            wait_for(lines, "mfdk: ready");
        }
        self.commit_alike(self.engines.len());
        for (child, _) in &mut children.0 {
            // SAFETY: kill reads its two integer arguments.
            assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
        }
        for (child, _) in &mut children.0 {
            assert_eq!(wait(child, Duration::from_secs(25)), Some(0));
        }
        // Each engine's store holds the log the leader replicated to it,
        // whose last configuration names every engine. An engine turns
        // ready on a committed tick, so once the leader added it, while
        // its promotion may still be in flight at the SIGTERM.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        for k in 0..self.engines.len() {
            let mut store =
                Store::open(&self.dir.join(k.to_string()), store_bound(1 << 20)).unwrap();
            assert!(!store.is_empty(), "engine {k} holds no log");
            let log = runtime.block_on(store.try_get_log_entries(0..)).unwrap();
            let named = log.iter().rev().find_map(|e| match &e.payload {
                EntryPayload::Membership(m) => Some(m.nodes().map(|(id, _)| *id).collect()),
                _ => None,
            });
            let engines = self.voters[..self.engines.len()].iter().map(|v| v.0);
            let engines: BTreeSet<u64> = engines.collect();
            assert!(
                named.is_some_and(|n: BTreeSet<u64>| n.is_superset(&engines)),
                "engine {k}"
            );
        }
    }

    /// Waits up to 10 s for ten ticks each of the first `committing`
    /// engines committed to its member flow, and checks that a tick two
    /// engines committed is the same grain on both. A withheld tick is an
    /// INVALID grain, which reads as none.
    fn commit_alike(&self, committing: usize) {
        // SAFETY: the path holds the domain runtime's libmxl.
        let libmxl = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
        let domain = Domain::open(&libmxl, &self.dir.join("mxl")).unwrap();
        let rate = Rate::new(50, 1).unwrap();
        let readers: Vec<_> = (0..self.engines.len() as u32)
            .map(|k| {
                let member = member_flow_id(FLOW, k);
                domain.reader(&member, Format::Data, rate).unwrap()
            })
            .collect();
        let mut alike = BTreeSet::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while alike.len() < 10 {
            assert!(
                Instant::now() < deadline,
                "ticks slots 0 to {} committed: {alike:?}",
                committing - 1
            );
            let head = readers.iter().map(|r| r.head().unwrap()).min().unwrap();
            for k in head.saturating_sub(16)..=head {
                let grains: Vec<Option<Vec<u8>>> = readers
                    .iter()
                    .map(|r| r.grain(k).ok().map(|g| g.payload.to_vec()))
                    .collect();
                let committed: Vec<&Vec<u8>> = grains.iter().flatten().collect();
                assert!(committed.windows(2).all(|w| w[0] == w[1]), "tick {k}");
                if grains[..committing].iter().all(Option::is_some) {
                    alike.insert(k);
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// A set's engine processes, killed if a test ends before they do.
struct Engines(Vec<(Child, Receiver<String>)>);

impl Drop for Engines {
    fn drop(&mut self) {
        for (child, _) in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Set {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

const CLUSTER: &str = "tc";

/// The witness binary's start timing: w 20 ms, g 10 ms, D 10 ms, cap 50 ms.
const WITNESS_START: Timing = Timing {
    w: 20_000_000,
    g: 10_000_000,
    d: 10_000_000,
    m: 0,
    cap: 50_000_000,
};

/// An instance CA and one leaf for every voter, as PEM files in `dir`.
fn pki(dir: &Path) {
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(ca, KeyPair::generate().unwrap()).unwrap();
    let key = KeyPair::generate().unwrap();
    let mut leaf = CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
    leaf.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];
    let leaf = leaf.signed_by(&key, &ca).unwrap();
    fs::write(dir.join("ca.pem"), ca.pem()).unwrap();
    fs::write(dir.join("cert.pem"), leaf.pem()).unwrap();
    fs::write(dir.join("key.pem"), key.serialize_pem()).unwrap();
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
        .incarnation(|| unreachable!("the store kept its incarnation"))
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
