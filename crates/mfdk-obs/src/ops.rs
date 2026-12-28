//! The ops listener: plain HTTP/1.1, one request a connection, each on a
//! thread of its own up to [`CONNECTIONS`] at once.
//! It serves what [`serve`]'s routes answer, reading atomics and
//! snapshots only, never waiting on a lock a replica holds; the routes of
//! [`serve_any_origin`] may wait for a commit.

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
/// The longest request body read; a longer one is answered 413.
pub const BODY: usize = 64 << 10;
/// How long the listener waits after a failed accept.
pub const BACKOFF: Duration = Duration::from_millis(100);

/// An answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
    /// The methods a 405 names.
    pub allow: &'static str,
}

impl Response {
    pub fn text(status: u16, body: impl Into<String>) -> Response {
        Response {
            status,
            content_type: "text/plain; charset=utf-8",
            body: body.into().into_bytes(),
            allow: "GET, HEAD",
        }
    }

    pub fn json(status: u16, body: &serde_json::Value) -> Response {
        Response {
            status,
            content_type: "application/json",
            body: body.to_string().into_bytes(),
            allow: "GET, HEAD",
        }
    }
}

/// The answer to a GET of a path, `None` for a path it does not serve.
pub type Routes = dyn Fn(&str) -> Option<Response> + Send + Sync;

/// Routes that answer every request, by method, path and body.
pub type AnyRoutes = dyn Fn(&str, &str, &[u8]) -> Response + Send + Sync;

/// What takes over a connection: its request's head is read, and nothing
/// was answered.
pub type Takeover = Box<dyn FnOnce(TcpStream) + Send>;

/// Takes over a connection by its path and request head, such as an
/// upgrade to a WebSocket; `None` leaves it to the routes.
pub type Upgrade = dyn Fn(&str, &[u8]) -> Option<Takeover> + Send + Sync;

type Respond = dyn Fn(&[u8], &[u8]) -> Response + Send + Sync;

/// What a page of any origin may send, as an NMOS API allows.
const ANY_ORIGIN: &str = "Access-Control-Allow-Origin: *\r\n\
    Access-Control-Allow-Methods: GET, HEAD, PUT, PATCH, POST, OPTIONS\r\n\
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
        Arc::new(move |head, _| respond(head, &*routes)),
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
    let respond = move |head: &[u8], body: &[u8]| {
        let (method, path) = request(head);
        routes(&method, &path, body)
    };
    run(listener, Arc::new(respond), ANY_ORIGIN, upgrade)
}

/// A connection's place among the [`CONNECTIONS`], given back when its
/// thread ends, by a panic of a route too.
struct Held(Arc<AtomicUsize>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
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
            let held = Held(open.clone());
            let (routes, upgrade) = (routes.clone(), upgrade.clone());
            // One that fails to spawn drops the closure, and its place with it.
            let _ = thread::Builder::new()
                .name("ops-conn".into())
                .spawn(move || {
                    let _held = held;
                    let _ = answer(stream, &*routes, headers, upgrade.as_deref());
                });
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
    // One deadline for reading the request and one for writing the
    // answer, not one per read or write; the routes may take longer.
    let deadline = Instant::now() + TIMEOUT;
    let mut head = Vec::new();
    let mut buf = [0; 1024];
    let read = |stream: &mut TcpStream, buf: &mut [u8]| {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(0);
        }
        stream.set_read_timeout(Some(left))?;
        stream.read(buf)
    };
    let end = loop {
        if let Some(i) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        let n = read(&mut stream, &mut buf)?;
        if n == 0 || head.len() + n > HEAD + BODY {
            return Ok(());
        }
        head.extend_from_slice(&buf[..n]);
    };
    if end > HEAD {
        return Ok(());
    }
    if let Some(take) = upgrade.and_then(|u| u(&request(&head).1, &head)) {
        stream.set_read_timeout(None)?;
        take(stream);
        return Ok(());
    }
    let mut body = head.split_off(end);
    let response = match content_length(&head) {
        _ if header(&head, "transfer-encoding").is_some() => {
            Response::text(411, "a body needs a Content-Length\n")
        }
        Some(len) if len > BODY => Response::text(413, "request body too large\n"),
        len => {
            while body.len() < len.unwrap_or(0) {
                let n = read(&mut stream, &mut buf)?;
                if n == 0 {
                    return Ok(());
                }
                body.extend_from_slice(&buf[..n]);
            }
            body.truncate(len.unwrap_or(0));
            respond(&head, &body)
        }
    };
    let deadline = Instant::now() + TIMEOUT;
    let head_only = head.starts_with(b"HEAD ");
    let allow = match response.status {
        405 => format!("Allow: {}\r\n", response.allow),
        503 => "Retry-After: 1\r\n".into(),
        _ => String::new(),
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

/// The `Content-Length` a request's head names, if any.
fn content_length(head: &[u8]) -> Option<usize> {
    header(head, "content-length")?.parse().ok()
}

/// The value of the header `name` in a request's head.
fn header(head: &[u8], name: &str) -> Option<String> {
    let head = String::from_utf8_lossy(head);
    head.split("\r\n").skip(1).find_map(|line| {
        let (n, value) = line.split_once(':')?;
        n.trim()
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().into())
    })
}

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
        202 => "Accepted",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Content Too Large",
        423 => "Locked",
        500 => "Internal Server Error",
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
        let any: Arc<AnyRoutes> = Arc::new(|method, _, _| Response::text(200, method));
        let cors = "Access-Control-Allow-Origin: *\r\n";
        let open = serve_any_origin(bind(Some("127.0.0.1:0")).unwrap(), any, None).unwrap();
        assert!(get(open, "GET / HTTP/1.1\r\n\r\n").contains(cors));
        // A preflight reaches the routes and is told what may follow.
        let preflight = get(open, "OPTIONS / HTTP/1.1\r\n\r\n");
        assert!(preflight.starts_with("HTTP/1.1 200"), "{preflight}");
        let methods = "Access-Control-Allow-Methods: GET, HEAD, PUT, PATCH, POST, OPTIONS\r\n";
        assert!(preflight.contains(methods));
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
        let any: Arc<AnyRoutes> = Arc::new(|_, _, _| Response::text(200, "routes"));
        let held = Arc::new(std::sync::Mutex::new(Vec::new()));
        let keep = held.clone();
        let upgrade: Arc<Upgrade> = Arc::new(move |path, _| {
            let keep = keep.clone();
            (path == "/up").then(|| Box::new(move |s| keep.lock().unwrap().push(s)) as Takeover)
        });
        let addr =
            serve_any_origin(bind(Some("127.0.0.1:0")).unwrap(), any, Some(upgrade)).unwrap();
        let mut open = Vec::new();
        // As many as the listener serves at once, all taken before one more
        // is opened: it closes one that comes while it still counts them.
        for connections in [CONNECTIONS, 1] {
            for _ in 0..connections {
                let mut s = TcpStream::connect(addr).unwrap();
                s.write_all(b"GET /up HTTP/1.1\r\n\r\n").unwrap();
                open.push(s);
            }
            let deadline = Instant::now() + 2 * TIMEOUT;
            while held.lock().unwrap().len() < open.len() {
                assert!(Instant::now() < deadline, "a connection was not taken");
                thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(get(addr, "GET / HTTP/1.1\r\n\r\n").ends_with("routes"));
    }

    // One connection more than the port has places is closed, and its
    // request reaches no route.
    #[test]
    fn a_connection_past_the_limit_is_closed_unread() {
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let any: Arc<AnyRoutes> = Arc::new(move |_, _, _| {
            count.fetch_add(1, Ordering::AcqRel);
            Response::text(200, "")
        });
        let addr = serve_any_origin(bind(Some("127.0.0.1:0")).unwrap(), any, None).unwrap();
        let mut open: Vec<_> = (0..CONNECTIONS)
            .map(|_| TcpStream::connect(addr).unwrap())
            .collect();
        let mut over = TcpStream::connect(addr).unwrap();
        let mut out = String::new();
        let _ = over.write_all(b"PATCH /x HTTP/1.1\r\n\r\n");
        let _ = over.read_to_string(&mut out);
        assert_eq!((out.as_str(), asked.load(Ordering::Acquire)), ("", 0));
        // The places are held, so one of them is still answered.
        let held = &mut open[0];
        held.write_all(b"PATCH /x HTTP/1.1\r\n\r\n").unwrap();
        held.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 200"), "{out}");
        assert_eq!(asked.load(Ordering::Acquire), 1);
    }

    // An NMOS write reaches the routes with its body, read to its
    // Content-Length across reads, and a busy answer says when to retry.
    #[test]
    fn a_request_body_reaches_the_routes() {
        let any: Arc<AnyRoutes> = Arc::new(|method, path, body| match path {
            "/busy" => Response::text(503, "busy"),
            _ => Response::text(200, format!("{method} {}", String::from_utf8_lossy(body))),
        });
        let addr = serve_any_origin(bind(Some("127.0.0.1:0")).unwrap(), any, None).unwrap();
        let mut s = TcpStream::connect(addr).unwrap();
        s.write_all(b"PATCH /x HTTP/1.1\r\nContent-length: 10\r\n\r\n{\"a\"")
            .unwrap();
        thread::sleep(Duration::from_millis(50));
        s.write_all(b":true}").unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        assert!(out.ends_with("PATCH {\"a\":true}"), "{out}");
        let busy = get(addr, "GET /busy HTTP/1.1\r\n\r\n");
        assert!(busy.contains("Retry-After: 1\r\n"), "{busy}");
        let large = format!("POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n", BODY + 1);
        assert!(get(addr, &large).starts_with("HTTP/1.1 413"));
        let chunked = "PATCH / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n";
        assert!(get(addr, chunked).starts_with("HTTP/1.1 411 Length Required"));
    }

    // A route that panics as often as the port has places leaves it answering.
    #[test]
    fn a_route_that_panics_gives_its_place_back() {
        let routes: Arc<Routes> = Arc::new(|path| {
            assert_ne!(path, "/panics");
            Some(Response::text(200, "x"))
        });
        let addr = serve(bind(Some("127.0.0.1:0")).unwrap(), routes).unwrap();
        for _ in 0..CONNECTIONS {
            assert_eq!(get(addr, "GET /panics HTTP/1.1\r\n\r\n"), "");
        }
        // The last panicked thread may still be ending as its socket closes.
        let deadline = Instant::now() + TIMEOUT;
        let answers = || {
            let mut s = TcpStream::connect(addr).unwrap();
            let mut out = String::new();
            s.write_all(b"GET / HTTP/1.1\r\n\r\n").is_ok()
                && s.read_to_string(&mut out).is_ok()
                && out.ends_with('x')
        };
        while !answers() {
            assert!(Instant::now() < deadline, "no place is free");
            thread::sleep(Duration::from_millis(10));
        }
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
