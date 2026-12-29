//! The binary as a pod runs it: the stub device extension's hooks run in
//! order around the ticks, and a device absent at start ends the process
//! with exit 75 or 78 before any tick.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const DIR: &str = env!("CARGO_MANIFEST_DIR");
const FLOW: &str = "5b0f9a52-7c1e-4f0a-9d3b-2e6c8a4d1f70";

/// An instance as the chart hands it over, in a directory of its own.
struct Instance(PathBuf);

impl Instance {
    fn new(name: &str) -> Instance {
        let dir = PathBuf::from(format!(
            "/dev/shm/mfdk-stubdev-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("config")).unwrap();
        fs::create_dir_all(dir.join("mxl")).unwrap();
        let config = dir.join("config");
        fs::write(
            config.join("parameters.json"),
            r#"{"redundancy":{"enabled":false,"witness":false}}"#,
        )
        .unwrap();
        let io =
            format!(r#"[{{"direction":"Output","port":"out","type":"MxlFlow","id":"{FLOW}"}}]"#);
        fs::write(config.join("io.json"), io).unwrap();
        Instance(dir)
    }

    fn command(&self, stubdev: &str) -> Command {
        let descriptor = fs::read(format!("{DIR}/mfdk.descriptor.json")).unwrap();
        let mut c = Command::new(env!("CARGO_BIN_EXE_mfdk-example-stubdev"));
        c.env_clear()
            .env(
                "MFDK_DESCRIPTOR_DIGEST",
                mfdk::__private::mfdk_describe::descriptor::sha256(&descriptor),
            )
            .env("MFDK_CHART_CONTRACT", env!("CARGO_PKG_VERSION"))
            .env("MFDK_MODE", "1")
            .env("MFDK_LOCK", format!("{DIR}/mfdk.lock.json"))
            .env("MFDK_CONFIG", self.0.join("config"))
            .env("MFDK_MXL_DOMAIN", self.0.join("mxl"))
            .env("MFDK_STORE", self.0.join("store"))
            // The tests run side by side.
            .env("MFDK_OPS_LISTEN", "127.0.0.1:0")
            .env("STUBDEV", stubdev);
        c
    }

    fn run(&self, stubdev: &str) -> Output {
        self.command(stubdev).output().unwrap()
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// A device that may still appear exits 75 and one the node cannot have
// exits 78, each after configure and provision and before any tick.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn an_absent_device_exits_75_or_78() {
    let b = Instance::new("absent");
    for (stubdev, code, why) in [
        (
            "later",
            75,
            "extension stubdev: provision: the stub device is not up yet",
        ),
        (
            "never",
            78,
            "extension stubdev: provision: no stub device on this node",
        ),
    ] {
        let out = b.run(stubdev);
        let (log, stderr) = (
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert_eq!(out.status.code(), Some(code), "{log}");
        assert!(log.contains(why), "{log}");
        let hooks: Vec<&str> = stderr
            .lines()
            .filter(|l| l.starts_with("stubdev: "))
            .collect();
        assert_eq!(
            hooks,
            ["stubdev: configure", "stubdev: provision"],
            "{stderr}"
        );
    }
}

// The device provisions, then the link it needs is missing: the start
// ends with exit 78 and stops the device, so a restart finds it free.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_missing_link_stops_the_provisioned_device() {
    let b = Instance::new("link");
    let out = b
        .command("present")
        .env("STUBDEV_LINK", "never")
        .output()
        .unwrap();
    let (log, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(out.status.code(), Some(78), "{log}");
    assert!(
        log.contains("extension link: provision: no stub link on this node"),
        "{log}"
    );
    let hooks: Vec<&str> = stderr
        .lines()
        .filter(|l| l.starts_with("stubdev: "))
        .collect();
    assert_eq!(
        hooks,
        ["stubdev: configure", "stubdev: provision", "stubdev: stop"],
        "{stderr}"
    );
}

// While a device takes its time to provision, the process is alive but
// neither started nor ready, and gives no metrics yet: an engine that
// rejoins in its container has no startup probe to wait for it.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn it_is_alive_while_a_device_provisions() {
    let b = Instance::new("slow");
    let mut child = b.command("slow").stdout(Stdio::piped()).spawn().unwrap();
    // Ends with the process, at the hook's deadline, without a listener.
    let addr = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .find_map(|l| {
            let l = l.unwrap();
            let (_, addr) = l.split_once("ops listener on ")?;
            Some(addr.split('"').next().unwrap().to_owned())
        });
    let status = |path: &str| {
        let mut s = TcpStream::connect(addr.as_ref()?).ok()?;
        write!(
            s,
            "GET {path} HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n"
        )
        .ok()?;
        let mut answer = String::new();
        s.read_to_string(&mut answer).ok()?;
        answer.split(' ').nth(1)?.parse::<u16>().ok()
    };
    let got = ["/livez", "/startupz", "/readyz", "/metrics"].map(status);
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(got, [Some(200), Some(503), Some(503), Some(503)]);
}

// With the device present, the hooks run in order around the ticks: the
// staging buffer comes from the extension's hook, one at every depth
// above 1, as a lane computes no tick before the one before it settled,
// and a SIGTERM drains the extension before it stops.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn the_extension_hooks_run_around_the_ticks() {
    let b = Instance::new("present");
    let mut child = b
        .command("present")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut log = BufReader::new(child.stdout.take().unwrap());
    let mut said = Vec::new();
    let begun = Instant::now();
    let ready = |l: &String| l.contains(r#""event":"readiness""#) && l.contains(r#""ready":true"#);
    while !said.iter().any(ready) {
        assert!(begun.elapsed() < Duration::from_secs(30), "{said:#?}");
        let mut line = String::new();
        if log.read_line(&mut line).unwrap() == 0 {
            panic!("{said:#?}");
        }
        said.push(line.trim_end().to_owned());
    }
    // SAFETY: kill reads its two integer arguments.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    for line in log.lines() {
        said.push(line.unwrap());
    }
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(0), "{said:#?}");
    let hooks: Vec<&str> = stderr
        .lines()
        .filter(|l| l.starts_with("stubdev: "))
        .collect();
    // A data output's grain is its maxBytes, 4096 by default.
    assert_eq!(
        hooks,
        [
            "stubdev: configure",
            "stubdev: provision",
            "stubdev: contribute",
            "stubdev: start",
            "stubdev: staging 4096",
            "stubdev: drain signal",
            "stubdev: stop",
        ],
        "{stderr}"
    );
}
