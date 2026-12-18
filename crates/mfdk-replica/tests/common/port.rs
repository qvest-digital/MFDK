//! Loopback addresses for a test to bind later, which no other socket
//! of the host is given in the meantime.

use std::net::TcpListener;
use std::sync::atomic::{AtomicU32, Ordering};

/// The first port an unprivileged process may bind.
const FIRST: u32 = 1024;

/// The low bound of the range the kernel picks a port from for a bind
/// to port 0 and for the source port of an outgoing connection.
fn ephemeral() -> u32 {
    let range = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range").unwrap();
    range.split_whitespace().next().unwrap().parse().unwrap()
}

/// An address on loopback that nothing listens on. A port the kernel
/// picked and released stays free for it to pick again before the test
/// binds it, for a parallel test's listener or for the source port of an
/// outgoing connection. This one lies below that range, and no two calls
/// of one process return it: each takes the next port from an offset of
/// the process id, and skips one a probe bind finds taken.
pub fn reserve() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let span = ephemeral()
        .checked_sub(FIRST)
        .filter(|&n| n > 0)
        .expect("ports below the ephemeral range");
    // Processes of consecutive ids start far apart.
    let offset = std::process::id().wrapping_mul(7919) % span;
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        assert!(n < span, "every port below the ephemeral range taken");
        let port = u16::try_from(FIRST + (offset + n) % span).unwrap();
        if let Ok(probe) = TcpListener::bind(("127.0.0.1", port)) {
            return probe.local_addr().unwrap().to_string();
        }
    }
}

// Addresses reserved together are distinct and below the ephemeral
// range, so the kernel hands none of them to another socket before its
// test binds it.
#[test]
fn reserved_addresses_are_distinct_and_below_the_ephemeral_range() {
    let ports: Vec<u16> = (0..256)
        .map(|_| reserve().parse::<std::net::SocketAddr>().unwrap().port())
        .collect();
    let low = ephemeral();
    assert!(ports.iter().all(|&p| u32::from(p) < low), "{ports:?}");
    let distinct: std::collections::BTreeSet<u16> = ports.iter().copied().collect();
    assert_eq!(distinct.len(), ports.len(), "{ports:?}");
}
