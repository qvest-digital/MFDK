//! IS-04 registry selection. Configured URLs bypass DNS entirely.
//!
//! ```text
//! resolver search domains -> PTR -> SRV + TXT -> A or AAAA
//! no unicast advertisement -> local mDNS outside a cluster -> retry
//! ```

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

use hickory_proto::op::{Message, MessageType, Query, ResponseCode};
use hickory_proto::rr::{Name, RData, Record, RecordType, rdata::TXT};

use crate::{API_VERSION, register::Http};

const SECOND: Duration = Duration::from_secs(1);
/// How long one question waits for its answer.
const WAIT: Duration = Duration::from_millis(200);
const SERVICE: &str = "_nmos-register._tcp";

/// Current endpoints and the next time their DNS records need refreshing.
pub struct Discovery {
    servers: Vec<(SocketAddr, Name)>,
    next_server: Option<usize>,
    pending: Option<Browse>,
    advertised: bool,
    order: RandomState,
    current: Vec<Http>,
    due: Option<Instant>,
    retry: Duration,
}

impl Discovery {
    /// Use the resolver's search domains. A local process also browses
    /// .local by multicast when unicast yields no service advertisement.
    pub fn new(configured: Vec<Http>, cluster: bool) -> Self {
        if !configured.is_empty() {
            return Self::with_servers(configured, Vec::new());
        }
        let bytes = std::fs::read("/etc/resolv.conf").unwrap_or_default();
        Self::from_resolv_conf(&bytes, cluster)
    }

    /// Build the browse list from resolv.conf, with multicast disabled
    /// whenever the process runs in a cluster.
    pub fn from_resolv_conf(bytes: &[u8], cluster: bool) -> Self {
        let mut servers = Vec::new();
        let (config, _) = resolv_conf::Config::parse_with_errors(bytes);
        for domain in config.get_last_search_or_domain() {
            let suffix = domain.trim_end_matches('.');
            let Ok(name) = Name::from_ascii(format!("{SERVICE}.{suffix}.")) else {
                continue;
            };
            for ip in &config.nameservers {
                let ip = IpAddr::from(ip);
                if !ip.is_multicast() {
                    servers.push((SocketAddr::new(ip, 53), name.clone()));
                }
            }
        }
        if !cluster {
            servers.push((
                "224.0.0.251:5353".parse().unwrap(),
                Name::from_ascii(format!("{SERVICE}.local.")).unwrap(),
            ));
        }
        Self::with_servers(Vec::new(), servers)
    }

    fn with_servers(current: Vec<Http>, servers: Vec<(SocketAddr, Name)>) -> Self {
        Self {
            servers,
            next_server: None,
            pending: None,
            advertised: false,
            order: RandomState::new(),
            due: current.is_empty().then(Instant::now),
            current,
            retry: SECOND,
        }
    }

    /// Whether a local multicast browse is allowed.
    pub fn allows_multicast(&self) -> bool {
        self.servers.iter().any(|(s, _)| s.ip().is_multicast())
    }

    /// The last result, without performing I/O during shutdown.
    pub fn current(&self) -> &[Http] {
        // Preserve the last ordering for registration, but never send
        // requests to expired addresses during a suspended search.
        if self.next_server.is_some() {
            &[]
        } else {
            &self.current
        }
    }

    /// Return the previous list when the endpoints change. An empty
    /// result expires old addresses and backs off from one to ten seconds.
    pub fn refresh(&mut self, now: Instant) -> Option<Vec<Http>> {
        self.refresh_with(now, Browse::start)
    }

    fn refresh_with(
        &mut self,
        now: Instant,
        mut lookup: impl FnMut(SocketAddr, &Name, Instant) -> Browse,
    ) -> Option<Vec<Http>> {
        if self.due.is_none_or(|due| now < due) {
            return None;
        }
        // A pause is not a DNS withdrawal. Publish only after all the
        // instances from a resolver have had a chance to supply records.
        let yield_at = Instant::now() + SECOND;
        let mut found = Vec::new();
        let index = self.next_server.get_or_insert(0);
        while let Some((server, name)) = self.servers.get(*index) {
            if server.ip().is_multicast() && self.advertised {
                break;
            }
            if Instant::now() >= yield_at {
                return None;
            }
            let batch = self
                .pending
                .get_or_insert_with(|| lookup(*server, name, now));
            self.advertised |= !server.ip().is_multicast() && !batch.instances.is_empty();
            while !batch.instances.is_empty() {
                if Instant::now() >= yield_at {
                    return None;
                }
                batch.resolve_next(*server, now);
            }
            // A record that expired during the search is asked for once
            // more, with a fresh PTR answer that drops withdrawn instances.
            // That answer stands, so a search ends however short the TTLs.
            let cutoff = now.max(Instant::now());
            if !batch.renewed && batch.endpoints.iter().any(|e| e.expiry <= cutoff) {
                let kept = std::mem::take(&mut batch.records)
                    .into_iter()
                    .filter(|(_, expiry)| *expiry > cutoff);
                *batch = lookup(*server, name, now);
                batch.records.extend(kept);
                batch.renewed = true;
                continue;
            }
            let batch = self.pending.take().unwrap();
            *index += 1;
            if !batch.endpoints.is_empty() {
                found = batch.endpoints;
                break;
            }
        }
        self.advertised = false;
        self.update(now, found)
    }

    fn update(&mut self, now: Instant, mut found: Vec<Endpoint>) -> Option<Vec<Http>> {
        let shortest = found.iter().map(|r| r.expiry).min();
        // Randomize equal priorities once per process, not on every refresh.
        found.sort_by_key(|r| (r.priority, self.order.hash_one(r.addr)));
        let mut next = Vec::new();
        for r in found {
            let http = Http::new(r.addr.to_string());
            if !next.contains(&http) {
                next.push(http);
            }
        }
        self.due = Some(match shortest {
            Some(expiry) => {
                self.retry = SECOND;
                expiry
            }
            None => {
                let delay = self.retry;
                self.retry = (delay * 2).min(10 * SECOND);
                now + delay
            }
        });
        self.next_server = None;
        (self.current != next).then(|| std::mem::replace(&mut self.current, next))
    }
}

struct Endpoint {
    priority: u16,
    addr: SocketAddr,
    expiry: Instant,
}

fn priority(txt: &TXT) -> Option<u16> {
    let get = |key: &str| {
        txt.txt_data.iter().find_map(|s| {
            let (k, v) = std::str::from_utf8(s).ok()?.split_once('=')?;
            k.eq_ignore_ascii_case(key).then_some(v)
        })
    };
    if get("api_proto")? != "http"
        || get("api_auth")? != "false"
        || !get("api_ver")?.split(',').any(|v| v == API_VERSION)
    {
        return None;
    }
    get("pri")?.parse().ok().filter(|pri| *pri < 100)
}

// DNS over TCP prefixes each message with its two-byte length.
// Recheck the deadline between reads, including partial responses.
fn tcp_query(server: SocketAddr, request: &[u8], deadline: Instant) -> Option<Message> {
    let remaining = || deadline.checked_duration_since(Instant::now());
    let mut stream = TcpStream::connect_timeout(&server, remaining()?).ok()?;
    let mut frame = (request.len() as u16).to_be_bytes().to_vec();
    frame.extend_from_slice(request);
    stream.set_write_timeout(Some(remaining()?)).ok()?;
    stream.write_all(&frame).ok()?;
    let mut read = |mut dst: &mut [u8]| {
        while !dst.is_empty() {
            stream.set_read_timeout(Some(remaining()?)).ok()?;
            let n = stream.read(dst).ok()?;
            if n == 0 {
                return None;
            }
            dst = &mut dst[n..];
        }
        Some(())
    };
    let mut size = [0; 2];
    read(&mut size)?;
    let mut body = vec![0; u16::from_be_bytes(size) as usize];
    read(&mut body)?;
    Message::from_vec(&body).ok()
}

// Use a fresh ephemeral port for each question. On multicast this
// requests a legacy unicast reply, so no multicast listener is needed.
fn query(
    server: SocketAddr,
    name: &Name,
    kind: RecordType,
    deadline: Instant,
    wait: Duration,
) -> Option<Vec<Record>> {
    if Instant::now() >= deadline {
        return None;
    }
    let multicast = server.ip().is_multicast();
    let socket = UdpSocket::bind(if server.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })
    .ok()?;
    let mut request = Message::query();
    request.metadata.recursion_desired = !multicast;
    request.add_query(Query::query(name.clone(), kind));
    let bytes = request.to_vec().ok()?;
    if multicast {
        socket.set_multicast_ttl_v4(255).ok()?;
        socket.send_to(&bytes, server).ok()?;
    } else {
        socket.connect(server).ok()?;
        socket.send(&bytes).ok()?;
    }
    let until = deadline.min(Instant::now() + wait);
    let mut records = Vec::new();
    let mut buf = [0; 9000];
    while let Some(left) = until.checked_duration_since(Instant::now()) {
        socket.set_read_timeout(Some(left)).ok()?;
        let Ok((len, from)) = socket.recv_from(&mut buf) else {
            break;
        };
        let Ok(msg) = Message::from_vec(&buf[..len]) else {
            continue;
        };
        let matches = |m: &Message| {
            m.metadata.id == request.metadata.id
                && m.metadata.message_type == MessageType::Response
                && m.queries == request.queries
        };
        if from.port() != server.port() || !matches(&msg) {
            continue;
        }
        let msg = if msg.metadata.truncation && !multicast {
            tcp_query(server, &bytes, deadline).filter(matches)?
        } else {
            msg
        };
        if msg.metadata.response_code != ResponseCode::NoError || msg.metadata.truncation {
            break;
        }
        // TTL 0 is a goodbye in mDNS (RFC 6762 section 10.1) and good
        // for the transaction in progress in unicast (RFC 1035 section 3.2.1).
        records.extend(
            msg.answers
                .into_iter()
                .chain(msg.additionals)
                .filter(|r| !multicast || r.ttl > 0),
        );
        if !multicast || kind != RecordType::PTR {
            break;
        }
    }
    Some(records)
}

// Each record expires its TTL after the turn that asked for it.
fn ask(
    server: SocketAddr,
    name: &Name,
    kind: RecordType,
    deadline: Instant,
    wait: Duration,
    now: Instant,
) -> impl Iterator<Item = (Record, Instant)> {
    let records = query(server, name, kind, deadline, wait).unwrap_or_default();
    records.into_iter().map(move |r| {
        let expiry = now + Duration::from_secs(r.ttl.into());
        (r, expiry)
    })
}

// A single PTR answer, including any additional records and the
// results of follow-up questions. Only one answer is in flight.
#[derive(Default)]
struct Browse {
    records: Vec<(Record, Instant)>,
    instances: std::collections::VecDeque<(Name, Instant)>,
    endpoints: Vec<Endpoint>,
    renewed: bool,
    /// How long each question waits; an instance's together five times that.
    wait: Duration,
}

impl Browse {
    fn start(server: SocketAddr, service: &Name, now: Instant) -> Self {
        Self::start_waiting(server, service, now, WAIT)
    }

    fn start_waiting(server: SocketAddr, service: &Name, now: Instant, wait: Duration) -> Self {
        let deadline = Instant::now() + 5 * wait;
        let records: Vec<_> = ask(server, service, RecordType::PTR, deadline, wait, now).collect();
        let instances = records
            .iter()
            .filter_map(|(r, expiry)| match &r.data {
                RData::PTR(ptr) if r.name == *service && service.zone_of(&ptr.0) => {
                    Some((ptr.0.clone(), *expiry))
                }
                _ => None,
            })
            .collect();
        Self {
            records,
            instances,
            wait,
            ..Self::default()
        }
    }

    fn resolve_next(&mut self, server: SocketAddr, now: Instant) {
        let (name, ptr_expiry) = self.instances.pop_front().unwrap();
        let records = &mut self.records;
        let wait = self.wait;
        let deadline = Instant::now() + 5 * wait;
        // A DNS-SD response often includes all the dependent records.
        for kind in [RecordType::SRV, RecordType::TXT] {
            if !records
                .iter()
                .any(|(r, _)| r.name == name && r.record_type() == kind)
            {
                records.extend(ask(server, &name, kind, deadline, wait, now));
            }
        }
        let Some((pri, txt_expiry)) = records.iter().find_map(|(r, expiry)| match &r.data {
            RData::TXT(txt) if r.name == name => Some((priority(txt)?, *expiry)),
            _ => None,
        }) else {
            return;
        };
        let Some((srv, srv_expiry)) = records.iter().find_map(|(r, expiry)| match &r.data {
            RData::SRV(s) if r.name == name && s.port != 0 && !s.target.is_root() => {
                Some((s.clone(), *expiry))
            }
            _ => None,
        }) else {
            return;
        };
        for kind in [RecordType::A, RecordType::AAAA] {
            if records
                .iter()
                .any(|(r, _)| r.name == srv.target && r.data.ip_addr().is_some())
            {
                break;
            }
            records.extend(ask(server, &srv.target, kind, deadline, wait, now));
        }
        for (r, expiry) in records.iter().filter(|(r, _)| r.name == srv.target) {
            if let Some(ip) = r.data.ip_addr() {
                self.endpoints.push(Endpoint {
                    priority: pri,
                    addr: SocketAddr::new(ip, srv.port),
                    expiry: ptr_expiry.min(srv_expiry).min(txt_expiry).min(*expiry),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Kind,
        register::{Error, Registration},
    };
    use hickory_proto::rr::rdata::{A, PTR, SRV};
    use serde_json::json;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;

    // A fake server's thread can lose the CPU for longer than an answer
    // may take, which none of the tests with a slow server is about.
    fn patient(server: SocketAddr, service: &Name, now: Instant) -> Browse {
        Browse::start_waiting(server, service, now, 2 * SECOND)
    }

    #[test]
    fn configured_urls_never_browse() {
        let urls = Http::parse("http://b:8080,http://a:8090").unwrap();
        let mut d = Discovery::new(urls.clone(), false);
        assert!(d.servers.is_empty());
        assert_eq!(d.refresh(Instant::now() + 60 * SECOND), None);
        assert_eq!(d.current(), urls);
    }

    #[test]
    fn only_a_local_process_falls_back_to_multicast() {
        let config = b"nameserver 127.0.0.1\nsearch first.test second.test\n";
        let cluster = Discovery::from_resolv_conf(config, true);
        let local = Discovery::from_resolv_conf(config, false);
        assert_eq!(cluster.servers.len(), 2);
        assert!(cluster.servers.iter().all(|(s, _)| !s.ip().is_multicast()));
        assert_eq!(
            cluster.servers[0].1.to_string(),
            "_nmos-register._tcp.first.test."
        );
        assert_eq!(local.servers[..2], cluster.servers);
        assert!(local.servers[2].0.ip().is_multicast());
        assert_eq!(local.servers[2].1.to_string(), "_nmos-register._tcp.local.");
    }

    #[test]
    fn empty_answers_back_off_to_ten_seconds() {
        let mut d = Discovery::from_resolv_conf(b"", true);
        let mut now = Instant::now();
        for delay in [1, 2, 4, 8, 10, 10] {
            d.refresh(now);
            now += SECOND * delay;
            assert_eq!(d.due, Some(now));
            assert!(d.current().is_empty());
        }
    }

    #[test]
    fn refresh_uses_the_shortest_lifetime_and_resets_the_retry_delay() {
        let mut d = Discovery::from_resolv_conf(b"", true);
        let now = Instant::now();
        d.refresh(now);
        let at = now + SECOND;
        let endpoint = |port, ttl, priority| Endpoint {
            addr: SocketAddr::from(([127, 0, 0, 1], port)),
            expiry: at + ttl * SECOND,
            priority,
        };
        d.update(at, vec![endpoint(80, 4, 50), endpoint(81, 60, 1)]);
        assert_eq!(d.current()[0].addr, "127.0.0.1:81");
        assert_eq!(d.due, Some(at + 4 * SECOND));
        d.refresh(at + 3 * SECOND);
        assert_eq!(d.current().len(), 2);
        d.refresh(at + 4 * SECOND);
        assert!(d.current().is_empty());
        assert_eq!(d.due, Some(at + 5 * SECOND));
    }

    fn txt(pri: u16) -> TXT {
        TXT::new(vec![
            format!("pri={pri}"),
            "api_ver=v1.2,v1.3".into(),
            "api_proto=http".into(),
            "api_auth=false".into(),
        ])
    }

    #[test]
    fn only_compatible_registries_have_a_priority() {
        assert_eq!(priority(&txt(0)), Some(0));
        assert_eq!(priority(&txt(99)), Some(99));
        assert_eq!(priority(&txt(100)), None);
        for (i, bad) in [
            (0, "pri=-1"),
            (1, "api_ver=v1.30"),
            (2, "api_proto=https"),
            (3, "api_auth=true"),
        ] {
            let mut advert = txt(1);
            advert.txt_data[i] = bad.as_bytes().into();
            assert_eq!(priority(&advert), None);
        }
    }

    #[test]
    fn only_a_missing_unicast_advertisement_allows_local_fallback() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_read_timeout(Some(SECOND)).unwrap();
        for (cluster, positive, expected) in [
            (false, true, false),
            (false, false, true),
            (true, false, false),
        ] {
            let mut d =
                Discovery::from_resolv_conf(b"nameserver 127.0.0.1\nsearch test\n", cluster);
            d.servers[0].0 = socket.local_addr().unwrap();
            let mut multicast = false;
            thread::scope(|s| {
                s.spawn(|| {
                    let mut buf = [0; 512];
                    let (len, to) = socket.recv_from(&mut buf).unwrap();
                    let mut reply = Message::from_vec(&buf[..len]).unwrap().into_response();
                    let service = Name::from_ascii("_nmos-register._tcp.test.").unwrap();
                    assert_eq!(
                        reply.queries[0],
                        Query::query(service.clone(), RecordType::PTR)
                    );
                    if positive {
                        let instance = Name::from_ascii(format!("r.{service}")).unwrap();
                        let host = Name::from_ascii("r.test.").unwrap();
                        let mut advert = txt(1);
                        advert.txt_data[2] = b"api_proto=https".as_slice().into();
                        reply.add_answer(Record::from_rdata(
                            service,
                            10,
                            RData::PTR(PTR(instance.clone())),
                        ));
                        reply.add_additional(Record::from_rdata(
                            instance.clone(),
                            10,
                            RData::SRV(SRV::new(0, 0, 80, host)),
                        ));
                        reply.add_additional(Record::from_rdata(instance, 10, RData::TXT(advert)));
                    }
                    socket.send_to(&reply.to_vec().unwrap(), to).unwrap();
                });
                d.refresh_with(Instant::now(), |server, name, now| {
                    if server.ip().is_multicast() {
                        multicast = true;
                        Browse::default()
                    } else {
                        Browse::start(server, name, now)
                    }
                });
            });
            assert!(d.current().is_empty());
            assert_eq!(multicast, expected);
        }
    }

    #[test]
    fn truncated_udp_retries_the_same_question_over_tcp() {
        // A port free for UDP can be taken for TCP.
        let (socket, addr, tcp) = (0..100)
            .find_map(|_| {
                let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
                let addr = socket.local_addr().unwrap();
                Some((socket, addr, TcpListener::bind(addr).ok()?))
            })
            .unwrap();
        tcp.set_nonblocking(true).unwrap();
        let name = Name::from_ascii("r.test.").unwrap();
        thread::scope(|s| {
            let client =
                s.spawn(|| query(addr, &name, RecordType::TXT, Instant::now() + SECOND, WAIT));
            let mut buf = [0; 512];
            socket.set_read_timeout(Some(SECOND)).unwrap();
            let (len, to) = socket.recv_from(&mut buf).unwrap();
            let mut reply = Message::from_vec(&buf[..len]).unwrap().into_response();
            reply.metadata.truncation = true;
            socket.send_to(&reply.to_vec().unwrap(), to).unwrap();
            let deadline = Instant::now() + SECOND;
            let mut stream = loop {
                if let Ok((stream, _)) = tcp.accept() {
                    break stream;
                }
                assert!(Instant::now() < deadline, "no TCP retry");
                thread::sleep(Duration::from_millis(2));
            };
            stream.set_read_timeout(Some(SECOND)).unwrap();
            let mut size = [0; 2];
            stream.read_exact(&mut size).unwrap();
            let mut request = vec![0; u16::from_be_bytes(size) as usize];
            stream.read_exact(&mut request).unwrap();
            assert_eq!(request, &buf[..len]);
            reply.metadata.truncation = false;
            reply.add_answer(Record::from_rdata(name.clone(), 10, RData::TXT(txt(7))));
            let bytes = reply.to_vec().unwrap();
            stream
                .write_all(&(bytes.len() as u16).to_be_bytes())
                .unwrap();
            stream.write_all(&bytes).unwrap();
            let records = client.join().unwrap().unwrap();
            assert_eq!(records, reply.answers);
        });
    }

    #[test]
    fn a_bare_pointer_triggers_service_text_and_address_queries() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_read_timeout(Some(3 * SECOND)).unwrap();
        let service = Name::from_ascii("_nmos-register._tcp.test.").unwrap();
        let instance = Name::from_ascii(format!("r.{service}")).unwrap();
        let host = Name::from_ascii("host.test.").unwrap();
        let server = socket.local_addr().unwrap();
        let answers = [
            Record::from_rdata(service.clone(), 30, RData::PTR(PTR(instance.clone()))),
            Record::from_rdata(
                instance.clone(),
                15,
                RData::SRV(SRV::new(0, 0, 8010, host.clone())),
            ),
            Record::from_rdata(instance, 10, RData::TXT(txt(7))),
            Record::from_rdata(host, 45, RData::A(A(Ipv4Addr::LOCALHOST))),
        ];
        thread::scope(|s| {
            s.spawn(|| {
                for answer in answers {
                    let mut buf = [0; 512];
                    let (len, to) = socket.recv_from(&mut buf).unwrap();
                    let mut reply = Message::from_vec(&buf[..len]).unwrap().into_response();
                    assert_eq!(
                        reply.queries[0],
                        Query::query(answer.name.clone(), answer.record_type())
                    );
                    thread::sleep(Duration::from_millis(90));
                    reply.add_answer(answer);
                    socket.send_to(&reply.to_vec().unwrap(), to).unwrap();
                }
            });
            let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
            let mut servers = vec![(silent.local_addr().unwrap(), service.clone()); 6];
            servers.push((server, service.clone()));
            let mut d = Discovery::with_servers(vec![], servers);
            // Six silent servers take one turn and part of the next.
            for _ in 0..2 {
                d.refresh_with(Instant::now(), |to, name, now| {
                    if to == server {
                        patient(to, name, now)
                    } else {
                        Browse::start(to, name, now)
                    }
                });
            }
            let found = d.current();
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].addr.to_string(), "127.0.0.1:8010");
        });
    }

    #[test]
    fn slow_split_records_include_the_last_and_best_instance() {
        split_answer(30);
    }

    #[test]
    fn expired_split_answer_is_requeried_before_registration() {
        split_answer(1);
    }

    fn split_answer(ttl: u32) {
        let withdrawn = TcpListener::bind("127.0.0.1:0").unwrap();
        withdrawn.set_nonblocking(true).unwrap();
        let best = withdrawn.local_addr().unwrap();
        let dns = UdpSocket::bind("127.0.0.1:0").unwrap();
        dns.set_read_timeout(Some(2 * SECOND)).unwrap();
        let service = Name::from_ascii("_nmos-register._tcp.test.").unwrap();
        let mut d =
            Discovery::with_servers(vec![], vec![(dns.local_addr().unwrap(), service.clone())]);
        thread::scope(|s| {
            s.spawn(|| {
                let respond = |records: Vec<Record>| {
                    let mut buf = [0; 512];
                    let (len, to) = dns.recv_from(&mut buf).unwrap();
                    let mut reply = Message::from_vec(&buf[..len]).unwrap().into_response();
                    for record in records {
                        assert_eq!(
                            reply.queries[0],
                            Query::query(record.name.clone(), record.record_type())
                        );
                        reply.add_answer(record);
                    }
                    thread::sleep(Duration::from_millis(90));
                    dns.send_to(&reply.to_vec().unwrap(), to).unwrap();
                };
                let names: Vec<_> = (0..5)
                    .map(|i| Name::from_ascii(format!("r{i}.{service}")).unwrap())
                    .collect();
                respond(
                    names
                        .iter()
                        .map(|name| {
                            Record::from_rdata(service.clone(), ttl, RData::PTR(PTR(name.clone())))
                        })
                        .collect(),
                );
                for (i, name) in names.into_iter().enumerate() {
                    let host = Name::from_ascii(format!("h{i}.test.")).unwrap();
                    respond(vec![Record::from_rdata(
                        name.clone(),
                        30,
                        RData::SRV(SRV::new(
                            0,
                            0,
                            if i == 4 { best.port() } else { 8000 + i as u16 },
                            host.clone(),
                        )),
                    )]);
                    respond(vec![Record::from_rdata(
                        name,
                        30,
                        RData::TXT(txt(4 - i as u16)),
                    )]);
                    respond(vec![Record::from_rdata(
                        host,
                        30,
                        RData::A(A(Ipv4Addr::LOCALHOST)),
                    )]);
                }
                if ttl == 1 {
                    // The next PTR answer no longer advertises any registries.
                    respond(vec![]);
                }
            });
            assert_eq!(d.refresh_with(Instant::now(), patient), None);
            assert!(d.current().is_empty());
            for _ in 0..4 {
                d.refresh_with(Instant::now(), patient);
                if !d.current().is_empty() || d.due.unwrap() > Instant::now() {
                    break;
                }
            }
            if ttl == 1 {
                let mut urls = d.current().to_vec();
                if !urls.is_empty() {
                    let node = [(Kind::Node, json!({"id":"n","version":"1:0"}))];
                    let _ = Registration::default().step(&mut urls, &node, None);
                }
                assert_eq!(
                    withdrawn.accept().unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
                assert!(urls.is_empty());
            } else {
                assert_eq!(d.current().len(), 5);
                assert_eq!(d.current()[0].addr, best.to_string());
            }
        });
    }

    #[test]
    fn one_second_pointers_still_publish() {
        // One more PTR question; the other records are still valid.
        assert_eq!(stable_zone(1, 30, 30), 17);
    }

    #[test]
    fn a_short_address_counts_from_its_own_answer() {
        assert_eq!(stable_zone(30, 30, 1), 16);
    }

    #[test]
    fn one_second_records_still_publish() {
        stable_zone(1, 1, 1);
    }

    #[test]
    fn zero_ttl_unicast_records_still_publish() {
        // Every record is asked for twice, and the second answer stands.
        assert_eq!(stable_zone(0, 0, 0), 32);
    }

    // A resolver answering every question from an unchanging zone, 90 ms
    // late, so five instances take longer than one turn. Each turn moves
    // the clock 2 s, a runtime turn and its pause. Returns the number of
    // questions asked until the five registries are published.
    fn stable_zone(ptr: u32, ttl: u32, last_address: u32) -> usize {
        let dns = UdpSocket::bind("127.0.0.1:0").unwrap();
        dns.set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let service = Name::from_ascii("_nmos-register._tcp.test.").unwrap();
        let mut zone = Vec::new();
        for i in 0..5 {
            let instance = Name::from_ascii(format!("r{i}.{service}")).unwrap();
            let host = Name::from_ascii(format!("h{i}.test.")).unwrap();
            let srv = SRV::new(0, 0, 8000 + i, host.clone());
            let address = if i == 4 { last_address } else { ttl };
            zone.extend([
                Record::from_rdata(service.clone(), ptr, RData::PTR(PTR(instance.clone()))),
                Record::from_rdata(instance.clone(), ttl, RData::SRV(srv)),
                Record::from_rdata(instance, ttl, RData::TXT(txt(i))),
                Record::from_rdata(host, address, RData::A(A(Ipv4Addr::LOCALHOST))),
            ]);
        }
        let (stop, asked) = (AtomicBool::new(false), AtomicUsize::new(0));
        let server = (dns.local_addr().unwrap(), service);
        let mut d = Discovery::with_servers(vec![], vec![server]);
        thread::scope(|s| {
            s.spawn(|| {
                let mut buf = [0; 512];
                while !stop.load(Ordering::Relaxed) {
                    let Ok((len, to)) = dns.recv_from(&mut buf) else {
                        continue;
                    };
                    asked.fetch_add(1, Ordering::Relaxed);
                    let mut reply = Message::from_vec(&buf[..len]).unwrap().into_response();
                    let q = reply.queries[0].clone();
                    for r in &zone {
                        if r.name == *q.name() && r.record_type() == q.query_type() {
                            reply.add_answer(r.clone());
                        }
                    }
                    thread::sleep(Duration::from_millis(90));
                    dns.send_to(&reply.to_vec().unwrap(), to).unwrap();
                }
            });
            let mut now = Instant::now();
            let published = (0..6).any(|_| {
                d.refresh_with(now, patient);
                now += 2 * SECOND;
                d.current().len() == 5
            });
            stop.store(true, Ordering::Relaxed);
            assert!(published, "no registry after six turns");
            asked.load(Ordering::Relaxed)
        })
    }

    fn registry(listener: TcpListener, replies: &[u16]) -> Vec<String> {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + 5 * SECOND;
        let mut lines = Vec::new();
        while lines.len() < replies.len() {
            let Ok((s, _)) = listener.accept() else {
                assert!(Instant::now() < deadline, "missing request after {lines:?}");
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            s.set_read_timeout(Some(SECOND)).unwrap();
            let mut reader = BufReader::new(s);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut size = 0;
            for header in reader.by_ref().lines() {
                let header = header.unwrap();
                if header.is_empty() {
                    break;
                }
                if let Some(len) = header.strip_prefix("Content-Length: ") {
                    size = len.parse().unwrap();
                }
            }
            reader.read_exact(&mut vec![0; size]).unwrap();
            write!(
                reader.get_mut(),
                "HTTP/1.1 {} X\r\nContent-Length: 0\r\n\r\n",
                replies[lines.len()]
            )
            .unwrap();
            lines.push(line);
        }
        lines
    }

    // One registry fails, its successor accepts the Node, and a DNS
    // refresh promotes the recovered registry while its Node is still live.
    #[test]
    fn a_dns_refresh_reconciles_after_an_http_outage() {
        let bind = || TcpListener::bind("127.0.0.1:0").unwrap();
        let (a, b) = (bind(), bind());
        let ports = [
            a.local_addr().unwrap().port(),
            b.local_addr().unwrap().port(),
        ];
        let dns = UdpSocket::bind("127.0.0.1:0").unwrap();
        dns.set_read_timeout(Some(3 * SECOND)).unwrap();
        let service = Name::from_ascii("_nmos-register._tcp.test.").unwrap();
        let mut d =
            Discovery::with_servers(vec![], vec![(dns.local_addr().unwrap(), service.clone())]);
        thread::scope(|s| {
            let first = s.spawn(|| registry(a, &[503, 200, 200]));
            let second = s.spawn(|| registry(b, &[404, 201]));
            s.spawn(|| {
                for count in [2, 2, 1, 0] {
                    let mut buf = [0; 512];
                    let (len, to) = dns.recv_from(&mut buf).unwrap();
                    let mut response = Message::from_vec(&buf[..len]).unwrap().into_response();
                    assert_eq!(
                        response.queries[0],
                        Query::query(service.clone(), RecordType::PTR)
                    );
                    for i in (0..count).rev() {
                        let instance = Name::from_ascii(format!("r{i}.{service}")).unwrap();
                        let host = Name::from_ascii(format!("h{i}.test.")).unwrap();
                        response.add_answer(Record::from_rdata(
                            service.clone(),
                            60,
                            RData::PTR(PTR(instance.clone())),
                        ));
                        response.add_additional(Record::from_rdata(
                            instance.clone(),
                            40,
                            RData::SRV(SRV::new(9 - i as u16, 0, ports[i], host.clone())),
                        ));
                        response.add_additional(Record::from_rdata(
                            instance,
                            30,
                            RData::TXT(txt(i as u16)),
                        ));
                        response.add_additional(Record::from_rdata(
                            host,
                            3,
                            RData::A(A(Ipv4Addr::LOCALHOST)),
                        ));
                    }
                    dns.send_to(&response.to_vec().unwrap(), to).unwrap();
                }
            });
            let now = Instant::now();
            let node = [(Kind::Node, json!({"id":"n","version":"1:0"}))];
            let mut reg = Registration::default();
            let old = d.refresh(now).unwrap();
            reg.refresh(&old, d.current());
            assert_eq!(d.current()[0].addr, format!("127.0.0.1:{}", ports[0]));
            let mut urls = d.current().to_vec();
            assert!(matches!(
                reg.step(&mut urls, &node, None),
                Err(Error::Unreachable(_))
            ));
            // The addresses expire while B is pending. A slow resolver
            // yields before the next resolver returns the same pair.
            let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
            let slow = (silent.local_addr().unwrap(), service.clone());
            d.servers.splice(0..0, vec![slow; 6]);
            assert_eq!(d.refresh(now + 3 * SECOND), None);
            assert!(d.current().is_empty());
            assert_eq!(d.refresh(now + 3 * SECOND), None);
            assert_eq!(d.current(), urls);
            assert_eq!(reg.current(), 1);
            d.servers.drain(..6);
            let now = now + 3 * SECOND;
            reg.step(&mut urls, &node, None).unwrap();
            assert_eq!(reg.current(), 1);
            assert_eq!(d.refresh(now + 2 * SECOND), None);
            assert_eq!(d.current().len(), 2);
            let old = d.refresh(now + 3 * SECOND).unwrap();
            reg.refresh(&old, d.current());
            assert_eq!(reg.current(), 0);
            reg.step(&mut d.current().to_vec(), &node, None).unwrap();
            assert!(d.refresh(now + 6 * SECOND).is_some());
            assert!(d.current().is_empty());
            let a = first.join().unwrap();
            assert!(a[1].contains("/health/nodes/n "));
            assert!(a[2].contains("/resource "));
            assert!(second.join().unwrap()[0].contains("/health/nodes/n "));
        });
    }
}
