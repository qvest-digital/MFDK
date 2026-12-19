//! The steps of `--mfdk-selfcheck` that an engine and the witness share.
//! Each answers the word it is named by, as `/status` and the descriptor
//! use it, and why it failed.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;

use crate::ops::{self, Routes};

/// The flag that runs the self-check in place of the process.
pub const FLAG: &str = "--mfdk-selfcheck";

/// A step that failed: its name and why.
pub type Failed = (&'static str, String);

/// `resolver`: `localhost` and the host name resolve through the C
/// library's resolver. A container's `/etc/hosts` holds both, so they
/// resolve without DNS where the resolver reads that file first.
pub fn resolver() -> Result<(), Failed> {
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map_err(|e| ("resolver", format!("the host name: {e}")))?;
    resolve(&["localhost", host.trim()])
}

fn resolve(names: &[&str]) -> Result<(), Failed> {
    for name in names {
        let found = (*name, 0)
            .to_socket_addrs()
            .map_err(|e| ("resolver", format!("{name}: {e}")))?;
        if found.count() == 0 {
            return Err(("resolver", format!("{name} resolves to no address")));
        }
    }
    Ok(())
}

/// `livez`: serves `routes` on a free loopback port and asks `/livez`
/// once; a 200 passes.
pub fn livez(routes: Arc<Routes>) -> Result<(), Failed> {
    let fail = |why: String| ("livez", why);
    let listener = ops::bind(Some("127.0.0.1:0")).map_err(|e| fail(format!("bind: {e}")))?;
    let addr = ops::serve(listener, routes).map_err(|e| fail(format!("serve: {e}")))?;
    let mut answer = String::new();
    TcpStream::connect_timeout(&addr, ops::TIMEOUT)
        .and_then(|mut s| {
            s.set_read_timeout(Some(ops::TIMEOUT))?;
            s.write_all(b"GET /livez HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
            s.read_to_string(&mut answer)
        })
        .map_err(|e| fail(format!("{addr}: {e}")))?;
    let status = answer.lines().next().unwrap_or_default();
    match status.split_whitespace().nth(1) {
        Some("200") => Ok(()),
        _ => Err(fail(format!("/livez answered {status:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::Health;
    use crate::metrics::Registry;
    use crate::ops::Response;

    // localhost resolves wherever the C library's resolver runs.
    #[test]
    fn the_resolver_step_names_what_does_not_resolve() {
        assert_eq!(resolve(&["localhost"]), Ok(()));
        let (step, why) = resolve(&["localhost", "mfdk-selfcheck.invalid"]).unwrap_err();
        assert_eq!(step, "resolver");
        assert!(why.starts_with("mfdk-selfcheck.invalid"), "{why}");
    }

    // A fresh process's /livez answers 200, and a listener that answers
    // anything else fails the step, naming what it answered.
    #[test]
    fn livez_passes_on_200_only() {
        let routes = Arc::new(Health::default()).routes(Arc::new(Registry::new()));
        assert_eq!(livez(routes), Ok(()));
        let down: Arc<Routes> = Arc::new(|_: &str| Some(Response::text(503, "down")));
        let (step, why) = livez(down).unwrap_err();
        assert_eq!(step, "livez");
        assert!(why.contains("503"), "{why}");
    }
}
