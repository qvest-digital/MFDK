//! The command API outlives a failed accept, and logs it and a full
//! connection limit. A binary of its own, since it lowers the process's
//! file descriptor limit and redirects its stdout.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;
use std::time::Duration;

use mfdk_api::{Admission, Api, Backend, CONNECTIONS, Cursor, Delta, Off, Problem, Record, serve};
use mfdk_replica::entry::{CommandId, Principal, Request};
use serde_json::{Value, json};
use tokio::sync::watch;

const DESCRIPTOR: &str = include_str!("../../../examples/timecode/mfdk.descriptor.json");

/// A backend that answers the time alone.
struct Clock;

impl Backend for Clock {
    async fn submit(&self, _: Request, _: bool) -> Result<Record, Problem> {
        unreachable!()
    }
    async fn observed(&self, _: Record) -> (Record, bool) {
        unreachable!()
    }
    async fn cancel(
        &self,
        _: CommandId,
        _: Principal,
        _: Option<String>,
    ) -> Result<Record, Problem> {
        unreachable!()
    }
    fn record(&self, _: CommandId) -> Option<Record> {
        unreachable!()
    }
    fn records(&self, _: Option<&str>, _: Option<&str>) -> Vec<Record> {
        unreachable!()
    }
    async fn state(&self, _: Option<Cursor>) -> Result<Value, Problem> {
        unreachable!()
    }
    fn since(&self, _: &Cursor) -> Option<Vec<Delta>> {
        unreachable!()
    }
    fn steps(&self) -> watch::Receiver<u64> {
        unreachable!()
    }
    fn welcome(&self) -> Value {
        unreachable!()
    }
    fn admission(&self, _: bool) -> Admission {
        unreachable!()
    }
    fn admitted(&self) -> watch::Receiver<u64> {
        unreachable!()
    }
    fn status(&self) -> Value {
        unreachable!()
    }
    fn time(&self) -> Value {
        json!({"tai": "1:0"})
    }
    fn replicas(&self) -> Value {
        unreachable!()
    }
}

/// Until dropped, stdout goes elsewhere; this is where it went before.
struct Redirected(OwnedFd);

impl Redirected {
    fn to(file: impl AsRawFd) -> Redirected {
        // SAFETY: dup returns a descriptor of its own, or -1, which the
        // assert refuses before it is owned.
        let before = unsafe {
            let fd = libc::dup(1);
            assert!(fd >= 0);
            OwnedFd::from_raw_fd(fd)
        };
        // SAFETY: both descriptors are open.
        assert_eq!(unsafe { libc::dup2(file.as_raw_fd(), 1) }, 1);
        Redirected(before)
    }
}

impl Drop for Redirected {
    fn drop(&mut self) {
        // SAFETY: both descriptors are open.
        unsafe { libc::dup2(self.0.as_raw_fd(), 1) };
    }
}

// With no descriptor left, the listener's accept fails at once, which it
// logs. Once descriptors are free again, it answers the next request.
// Connections past the limit are logged once, however many there are.
#[test]
fn the_api_keeps_accepting_after_a_failed_accept() {
    let descriptor: Value = serde_json::from_str(DESCRIPTOR).unwrap();
    let api = Api::new(&descriptor, "tcgen", "sha256:00", Arc::new(Off)).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let (mut log, writer) = std::io::pipe().unwrap();
    // SAFETY: rlimit is plain integers, for which zero is valid.
    let mut limit = unsafe { std::mem::zeroed::<libc::rlimit>() };
    // SAFETY: getrlimit writes the limit into `limit`, a valid rlimit.
    let got = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
    assert_eq!(got, 0);
    let low = libc::rlimit {
        rlim_cur: 256.min(limit.rlim_max),
        rlim_max: limit.rlim_max,
    };
    // SAFETY: setrlimit reads `low`, a valid rlimit.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &low) }, 0);
    // Accept fails only with a client waiting, which takes a descriptor
    // of its own first.
    let waiting = TcpStream::connect(addr).unwrap();
    let fill = std::fs::File::open("/dev/null").unwrap();
    let mut held: Vec<OwnedFd> = Vec::new();
    while let Ok(fd) = fill.try_clone() {
        held.push(fd.into());
    }
    held.pop();
    let redirected = Redirected::to(writer);
    // The descriptor the writer leaves is taken again.
    held.extend(fill.try_clone().map(OwnedFd::from));
    let server = runtime.spawn(serve(listener, Arc::new(api), Arc::new(Clock)));
    std::thread::sleep(3 * mfdk_obs::ops::BACKOFF);
    assert!(!server.is_finished(), "the API stopped");
    drop((held, waiting));
    // SAFETY: setrlimit reads `limit`, the limit read above.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);

    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(b"GET /api/v1/time HTTP/1.1\r\nhost: a\r\nconnection: close\r\n\r\n")
        .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    assert!(out.starts_with("HTTP/1.1 200 OK\r\n"), "{out}");

    let full: Vec<TcpStream> = (0..CONNECTIONS + 3)
        .map(|_| TcpStream::connect(addr).unwrap())
        .collect();
    let mut last = full.last().unwrap();
    last.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    assert_eq!(last.read(&mut [0]).unwrap(), 0, "past the limit");
    drop(redirected);
    let mut lines = String::new();
    log.read_to_string(&mut lines).unwrap();
    let logged = |event: &str| lines.matches(&format!(r#""event":"{event}""#)).count();
    assert!(logged("command_api.accept_failed") > 0, "{lines}");
    assert_eq!(logged("command_api.full"), 1, "{lines}");
}
