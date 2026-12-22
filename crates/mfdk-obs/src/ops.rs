//! The ops listener: plain HTTP/1.1 GET and HEAD, one request a
//! connection, each on a thread of its own up to [`CONNECTIONS`] at once.
//! It serves what [`serve`]'s routes answer, reading atomics and
//! snapshots only, never waiting on a lock a replica holds.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::log::{self, events};

/// The listener's address unless `MFDK_OPS_LISTEN` names one: the chart's
/// `ops` port.
pub const DEFAULT_LISTEN: &str = "0.0.0.0:9090";
/// The connections served at once; another is closed unanswered.
pub const CONNECTIONS: usize = 16;
/// How long a connection may take to send its request or read the answer.
pub const TIMEOUT: Duration = Duration::from_secs(2);
/// The longest request head read.
const HEAD: usize = 8192;
/// How long the listener waits after a failed accept.
pub const BACKOFF: Duration = Duration::from_millis(100);

/// An answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

impl Response {
    pub fn text(status: u16, body: impl Into<String>) -> Response {
        Response {
            status,
            content_type: "text/plain; charset=utf-8",
            body: body.into().into_bytes(),
        }
    }

    pub fn json(status: u16, body: &serde_json::Value) -> Response {
        Response {
            status,
            content_type: "application/json",
            body: body.to_string().into_bytes(),
        }
    }
}

/// The answer to a GET of a path, `None` for a path it does not serve.
pub type Routes = dyn Fn(&str) -> Option<Response> + Send + Sync;

/// Routes that answer every request, by method and path.
pub type AnyRoutes = dyn Fn(&str, &str) -> Response + Send + Sync;

/// What takes over a connection: its request's head is read, and nothing
/// was answered.
pub type Takeover = Box<dyn FnOnce(TcpStream) + Send>;

/// Takes over a connection by its path and request head, such as an
/// upgrade to a WebSocket; `None` leaves it to the routes.
pub type Upgrade = dyn Fn(&str, &[u8]) -> Option<Takeover> + Send + Sync;

type Respond = dyn Fn(&[u8]) -> Response + Send + Sync;

/// What a page of any origin may send, as an NMOS API allows.
const ANY_ORIGIN: &str = "Access-Control-Allow-Origin: *\r\n\
    Access-Control-Allow-Methods: GET, HEAD, PUT, OPTIONS\r\n\
    Access-Control-Allow-Headers: Content-Type, Accept\r\n\
    Access-Control-Max-Age: 3600\r\n";

/// Binds `listen`, or [`DEFAULT_LISTEN`] when it is `None`.
pub fn bind(listen: Option<&str>) -> std::io::Result<TcpListener> {
    TcpListener::bind(listen.unwrap_or(DEFAULT_LISTEN))
}

/// Serves `routes` on `listener` from a thread of its own, named `ops`,
/// until the process ends. A failed accept, such as one out of file
/// descriptors, is logged and retried after [`BACKOFF`].
pub fn serve(listener: TcpListener, routes: Arc<Routes>) -> std::io::Result<SocketAddr> {
    run(
        listener,
        Arc::new(move |head| respond(head, &*routes)),
        "",
        None,
    )
}

/// Serves `routes` as [`serve`] does, but with every method passed to
/// them, and each response allowing a browser page of any origin to send
/// it the methods and headers `ANY_ORIGIN` names (CORS), as the NMOS
/// APIs require. A connection `upgrade` takes over leaves the listener's
/// count of connections at once.
pub fn serve_any_origin(
    listener: TcpListener,
    routes: Arc<AnyRoutes>,
    upgrade: Option<Arc<Upgrade>>,
) -> std::io::Result<SocketAddr> {
    let respond = move |head: &[u8]| {
        let (method, path) = request(head);
        routes(&method, &path)
    };
    run(listener, Arc::new(respond), ANY_ORIGIN, upgrade)
}

fn run(
    listener: TcpListener,
    routes: Arc<Respond>,
    headers: &'static str,
    upgrade: Option<Arc<Upgrade>>,
) -> std::io::Result<SocketAddr> {
    let addr = listener.local_addr()?;
    let open = Arc::new(AtomicUsize::new(0));
    thread::Builder::new().name("ops".into()).spawn(move || {
        for stream in listener.incoming() {
            let stream = match stream {
                Ok(stream) => stream,
                Err(e) => {
                    let msg = format!("ops listener: accept: {e}");
                    log::log(events::OPS_ACCEPT_FAILED, &msg, Value::Null);
                    thread::sleep(BACKOFF);
                    continue;
                }
            };
            if open.fetch_add(1, Ordering::AcqRel) >= CONNECTIONS {
                open.fetch_sub(1, Ordering::AcqRel);
                continue;
            }
            let (held, routes, upgrade) = (open.clone(), routes.clone(), upgrade.clone());
            let spawned = thread::Builder::new()
                .name("ops-conn".into())
                .spawn(move || {
                    let _ = answer(stream, &*routes, headers, upgrade.as_deref());
                    held.fetch_sub(1, Ordering::AcqRel);
                });
            if spawned.is_err() {
                // The closure, and with it the count, did not run.
                open.fetch_sub(1, Ordering::AcqRel);
            }
        }
    })?;
    Ok(addr)
}

fn answer(
    mut stream: TcpStream,
    respond: &Respond,
    headers: &str,
    upgrade: Option<&Upgrade>,
) -> std::io::Result<()> {
    // One deadline for the whole exchange, not one per read or write.
    let deadline = Instant::now() + TIMEOUT;
    let mut head = Vec::new();
    let mut buf = [0; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        stream.set_read_timeout(Some(left))?;
        let n = stream.read(&mut buf)?;
        if n == 0 || head.len() + n > HEAD {
            return Ok(());
        }
        head.extend_from_slice(&buf[..n]);
    }
    if let Some(take) = upgrade.and_then(|u| u(&request(&head).1, &head)) {
        stream.set_read_timeout(None)?;
        take(stream);
        return Ok(());
    }
    let response = respond(&head);
    let head_only = head.starts_with(b"HEAD ");
    let allow = if response.status == 405 {
        "Allow: GET, HEAD\r\n"
    } else {
        ""
    };
    let mut out = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{allow}{headers}Connection: close\r\n\r\n",
        response.status,
        reason(response.status),
        response.content_type,
        response.body.len()
    )
    .into_bytes();
    if !head_only {
        out.extend_from_slice(&response.body);
    }
    let mut sent = 0;
    while sent < out.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        stream.set_write_timeout(Some(left))?;
        match stream.write(&out[sent..])? {
            0 => return Ok(()),
            n => sent += n,
        }
    }
    Ok(())
}

/// The answer to the request whose head is `head`.
/// The method and path of a request's head.
fn request(head: &[u8]) -> (String, String) {
    let line = head.split(|&b| b == b'\r').next().unwrap_or_default();
    let line = String::from_utf8_lossy(line);
    let mut parts = line.split(' ');
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let path = target.split('?').next().unwrap_or("");
    (method.into(), path.into())
}

fn respond(head: &[u8], routes: &Routes) -> Response {
    let (method, path) = request(head);
    if method != "GET" && method != "HEAD" {
        return Response::text(405, "only GET and HEAD\n");
    }
    routes(&path).unwrap_or_else(|| Response::text(404, "not found\n"))
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        404 => "Not Found",
        405 => "Method Not Allowed",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(addr: SocketAddr, request: &str) -> String {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        s.write_all(request.as_bytes()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn it_answers_its_routes_and_refuses_the_rest() {
        let routes: Arc<Routes> =
            Arc::new(|path| (path == "/metrics").then(|| Response::text(200, "up 1\n")));
        let addr = serve(bind(Some("127.0.0.1:0")).unwrap(), routes).unwrap();
        let ok = get(addr, "GET /metrics?x=1 HTTP/1.1\r\nHost: a\r\n\r\n");
        assert!(ok.starts_with("HTTP/1.1 200 OK\r\n"), "{ok}");
        assert!(ok.contains("Content-Length: 5\r\n"), "{ok}");
        assert!(ok.ends_with("\r\n\r\nup 1\n"), "{ok}");
        let head = get(addr, "HEAD /metrics HTTP/1.1\r\n\r\n");
        assert!(head.ends_with("Connection: close\r\n\r\n"), "{head}");
        assert!(get(addr, "GET /nothing HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 404"));
        assert!(get(addr, "POST /metrics HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 405"));
    }

    // A browser reads an NMOS API from a page of another origin; the ops
    // port allows no other origin.
    #[test]
    fn only_a_server_for_any_origin_allows_one() {
        let any: Arc<AnyRoutes> = Arc::new(|method, _| Response::text(200, method));
        let cors = "Access-Control-Allow-Origin: *\r\n";
        let open = serve_any_origin(bind(Some("127.0.0.1:0")).unwrap(), any, None).unwrap();
        assert!(get(open, "GET / HTTP/1.1\r\n\r\n").contains(cors));
        // A preflight reaches the routes and is told what may follow.
        let preflight = get(open, "OPTIONS / HTTP/1.1\r\n\r\n");
        assert!(preflight.starts_with("HTTP/1.1 200"), "{preflight}");
        assert!(preflight.contains("Access-Control-Allow-Methods: GET, HEAD, PUT, OPTIONS\r\n"));
        assert!(preflight.ends_with("OPTIONS"));
        let routes: Arc<Routes> = Arc::new(|_| Some(Response::text(200, "x")));
        let ops = serve(bind(Some("127.0.0.1:0")).unwrap(), routes).unwrap();
        assert!(!get(ops, "GET / HTTP/1.1\r\n\r\n").contains(cors));
        assert!(get(ops, "OPTIONS / HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 405"));
    }

    // A connection the upgrade takes is no longer the listener's: it
    // holds none of its connections, and the routes never answer it.
    #[test]
    fn an_upgrade_takes_the_connection_from_the_listener() {
        let any: Arc<AnyRoutes> = Arc::new(|_, _| Response::text(200, "routes"));
        let held = Arc::new(std::sync::Mutex::new(Vec::new()));
        let keep = held.clone();
        let upgrade: Arc<Upgrade> = Arc::new(move |path, _| {
            let keep = keep.clone();
            (path == "/up").then(|| Box::new(move |s| keep.lock().unwrap().push(s)) as Takeover)
        });
        let addr =
            serve_any_origin(bind(Some("127.0.0.1:0")).unwrap(), any, Some(upgrade)).unwrap();
        let taken: Vec<_> = (0..CONNECTIONS + 1)
            .map(|_| {
                let mut s = TcpStream::connect(addr).unwrap();
                s.write_all(b"GET /up HTTP/1.1\r\n\r\n").unwrap();
                s
            })
            .collect();
        let deadline = Instant::now() + 2 * TIMEOUT;
        while held.lock().unwrap().len() < taken.len() {
            assert!(Instant::now() < deadline, "a connection was not taken");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(get(addr, "GET / HTTP/1.1\r\n\r\n").ends_with("routes"));
    }

    // A client that sends no request holds its connection only to the
    // timeout, and never the listener: others are answered meanwhile.
    #[test]
    fn a_silent_client_does_not_hold_the_others_up() {
        let routes: Arc<Routes> = Arc::new(|_| Some(Response::text(200, "")));
        let addr = serve(bind(Some("127.0.0.1:0")).unwrap(), routes).unwrap();
        let _silent = TcpStream::connect(addr).unwrap();
        assert!(get(addr, "GET / HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 200"));
    }

    // A client that reads a little at a time holds its connection only to
    // the timeout, however long the body would take it.
    #[test]
    fn a_slow_reader_is_cut_off_at_the_timeout() {
        let routes: Arc<Routes> = Arc::new(|_| Some(Response::text(200, "x".repeat(16 << 20))));
        let addr = serve(bind(Some("127.0.0.1:0")).unwrap(), routes).unwrap();
        let mut s = TcpStream::connect(addr).unwrap();
        // A small receive buffer, so little is in flight once the server
        // stops writing.
        let size: libc::c_int = 4096;
        // SAFETY: the fd is the open socket `s` owns, and `size` is a live
        // c_int whose size is passed with it.
        let set = unsafe {
            libc::setsockopt(
                std::os::fd::AsRawFd::as_raw_fd(&s),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&raw const size).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        assert_eq!(set, 0);
        s.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        s.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        let start = Instant::now();
        let mut buf = [0; 1 << 16];
        let mut poked = false;
        let closed = loop {
            if start.elapsed() > 3 * TIMEOUT {
                break false;
            }
            if !poked && start.elapsed() > TIMEOUT + TIMEOUT / 2 {
                // A socket its server closed answers data with a reset,
                // ahead of what it still had queued; an open one does not.
                s.write_all(b"x").unwrap();
                poked = true;
            }
            match s.read(&mut buf) {
                Ok(0) => break true,
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => break true,
                _ => thread::sleep(Duration::from_millis(200)),
            }
        };
        assert!(closed, "still written to after {:?}", start.elapsed());
    }
}
