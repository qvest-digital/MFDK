//! The generator's binary as a pod runs it: the start checks refuse a
//! booking with exit 78 before any libmxl call, and with a domain runtime
//! the process writes its flow until a SIGTERM, then removes it and exits
//! 0, or exits 75 on a domain it cannot open.

use std::ffi::CString;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};
use std::{fs, process, ptr, thread};

use mfdk_mxl::domain::Domain;
use mfdk_time::{IndexMath, Mxl, Rate};
use mxl_sys::{LIBMXL_PATH, Libmxl, MXL_STATUS_OK, mxlFlowConfigInfo, mxlGrainInfo};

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
    refused(&b.run(), "mode n");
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
