//! The ops listener outlives a failed accept. A binary of its own, since
//! it lowers the process's file descriptor limit.

#[path = "common/logged.rs"]
mod logged;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::time::Duration;

use logged::logged;
use mfdk_obs::ops::{self, Response};

// With no descriptor left, the listener's accept fails at once. Once
// descriptors are free again, it answers the next request.
#[test]
fn the_listener_keeps_accepting_after_a_failed_accept() {
    if let Some(log) = logged("the_listener_keeps_accepting_after_a_failed_accept") {
        let full = std::io::Error::from_raw_os_error(libc::EMFILE);
        let failed = serde_json::json!({"msg": format!("ops listener: accept: {full}")});
        assert_eq!(log.of("ops.accept_failed")[0], failed);
        return;
    }
    let listener = ops::bind(Some("127.0.0.1:0")).unwrap();
    let addr = listener.local_addr().unwrap();
    // SAFETY: getrlimit writes the limit into `limit`, a valid rlimit.
    let mut limit = unsafe { std::mem::zeroed::<libc::rlimit>() };
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
        0
    );
    let low = libc::rlimit {
        rlim_cur: 256.min(limit.rlim_max),
        rlim_max: limit.rlim_max,
    };
    // SAFETY: setrlimit reads `low`, a valid rlimit.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &low) }, 0);
    let fill = std::fs::File::open("/dev/null").unwrap();
    let mut held: Vec<OwnedFd> = Vec::new();
    while let Ok(fd) = fill.try_clone() {
        held.push(fd.into());
    }
    let routes: Arc<ops::Routes> = Arc::new(|path| match path {
        "/x" => Some(Response::text(200, "x\n")),
        _ => None,
    });
    ops::serve(listener, routes).unwrap();
    // The thread's accept fails while every descriptor is held.
    std::thread::sleep(3 * ops::BACKOFF);
    drop(held);
    // SAFETY: setrlimit reads `limit`, the limit read above.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);

    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(b"GET /x HTTP/1.1\r\n\r\n").unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    assert!(out.starts_with("HTTP/1.1 200 OK\r\n"), "{out}");
}
