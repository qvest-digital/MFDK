//! NMOS IS-04: the Node API every engine serves and the registration the
//! registrar keeps, the singleton or the engine that leads within its
//! lease. The witness has no NMOS role.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use mfdk_nmos::discovery::Discovery;
use mfdk_nmos::register::{self, Error, Fenced, Held, Http, Registration};
use mfdk_nmos::{Ids, Instance, Kind, Receiver, Sender};
use mfdk_obs::log::{events, log};
use mfdk_replica::contact::Timing;
use mfdk_replica::entry::Body;
use mfdk_replica::exchange::tai_now;
use serde_json::{Value, json};

use crate::exit::Exit;
use crate::replica::Replica;

/// How often the registrar heartbeats.
const HEARTBEAT: Duration = Duration::from_secs(5);
/// How often it looks at its role and the resources.
const TURN: Duration = Duration::from_secs(1);
/// The backoff after a failed request, doubling up to [`MAX_BACKOFF`].
const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(10);

// DNS changes do not reset the HTTP retry clock.
struct Schedule {
    due: Instant,
    backoff: Duration,
}

impl Schedule {
    fn new() -> Self {
        Self {
            due: Instant::now(),
            backoff: MIN_BACKOFF,
        }
    }

    fn ready(
        &self,
        now: Instant,
        reg: &mut Registration,
        old: Option<&[Http]>,
        endpoints: &[Http],
    ) -> bool {
        if let Some(old) = old {
            reg.refresh(old, endpoints);
        }
        !endpoints.is_empty() && now >= self.due
    }

    /// After a failed step of `reg`. One that progressed starts the backoff again:
    /// registries that fail in turn are each due before their Nodes expire.
    fn failed(&mut self, now: Instant, reg: &Registration) {
        if reg.progressed() {
            self.backoff = MIN_BACKOFF;
        }
        self.due = now + self.backoff;
        self.backoff = (self.backoff * 2).min(MAX_BACKOFF);
    }
}

/// The Node API's port when `MFDK_NMOS_LISTEN` names none.
pub const PORT: u16 = 8081;

/// The resources the Node API answers with.
pub type Served = Mutex<Vec<(Kind, Value)>>;

pub(crate) fn listen(
    addr: &str,
    served: Arc<Served>,
    upgrade: Option<Arc<mfdk_obs::ops::Upgrade>>,
) -> Result<std::net::SocketAddr, Exit> {
    let listener = mfdk_obs::ops::bind(Some(addr))
        .map_err(|e| Exit::refused(format!("MFDK_NMOS_LISTEN {addr}: {e}")))?;
    let routes = mfdk_nmos::node::routes(move || {
        served
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    });
    mfdk_obs::ops::serve_any_origin(listener, routes, upgrade)
        .map_err(|e| Exit::error(format!("the NMOS listener: {e}")))
}

/// What the instance's documents and registration need from its start.
pub struct Nmos {
    pub ids: Ids,
    pub label: String,
    pub pod_ip: String,
    pub port: u16,
    pub registries: Vec<Http>,
    pub senders: Vec<Sender>,
    pub receivers: Vec<Receiver>,
    /// The command API's base URL, from `MFDK_NMOS_CONTROL`, and whether
    /// it requires a token: any `MFDK_AUTH_MODE` but `off`.
    pub control: Option<(String, bool)>,
    /// The IS-12 device model, with IS-12 on.
    pub device: Option<Arc<mfdk_nmos::device::Device>>,
    /// When the process started, TAI ns: the version of a singleton's
    /// documents, which no log entry changes.
    pub started: u64,
    /// The raise allowance Y in ns, which the member flows' write
    /// lateness includes and the Flows' in force does not.
    pub raise: u64,
    /// The timing the member flows' write lateness and earliest commit
    /// were built from: a set's starting timing, a singleton's starting
    /// margin.
    pub base: Timing,
    /// Held across each step. A stop takes the last endpoints and
    /// prevents a later step from registering the Node again.
    discovery: Mutex<Option<Discovery>>,
}

impl Nmos {
    /// The configuration from the environment, `None` with IS-04 off or
    /// without `MFDK_NMOS_INSTANCE`, as a process started outside the
    /// chart is. With it, a missing seed, namespace or pod address, or a
    /// registry URL of another scheme than http, refuses the start.
    pub fn from_env(
        descriptor: &Value,
        var: impl Fn(&str) -> Option<String>,
        started: u64,
    ) -> Result<Option<Nmos>, Exit> {
        if descriptor["nmos"]["is04"] != true {
            return Ok(None);
        }
        let Some(instance) = var("MFDK_NMOS_INSTANCE").filter(|v| !v.is_empty()) else {
            let msg = "NMOS is on and MFDK_NMOS_INSTANCE is empty: no Node API, nothing registers";
            log(events::NMOS_UNREGISTERED, msg, Value::Null);
            return Ok(None);
        };
        let need = |name: &str| {
            var(name)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| Exit::refused(format!("NMOS is on and {name} is empty")))
        };
        let urls = var("MFDK_NMOS_REGISTRY").unwrap_or_default();
        let registries = Http::parse(&urls)
            .ok_or_else(|| Exit::refused(format!("MFDK_NMOS_REGISTRY {urls:?}: http only")))?;
        // The seed keeps two clusters' instances of one name apart, and is
        // needed from the first id served, so adding a registry later
        // changes none.
        let ids = Ids {
            seed: need("MFDK_NMOS_SEED")?,
            namespace: need("MFDK_NAMESPACE")?,
            instance,
        };
        let port = match var("MFDK_NMOS_LISTEN") {
            Some(listen) => listen
                .rsplit(':')
                .next()
                .and_then(|p| p.parse().ok())
                .ok_or_else(|| Exit::refused(format!("MFDK_NMOS_LISTEN {listen:?}")))?,
            None => PORT,
        };
        let pod_ip = need("MFDK_POD_IP")?;
        let local = pod_ip
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
            && var("MFDK_POD_NAME").is_none()
            && var("KUBERNETES_SERVICE_HOST").is_none();
        Ok(Some(Nmos {
            label: var("MFDK_NMOS_NODE_LABEL")
                .unwrap_or_else(|| format!("{} {}", ids.instance, ids.namespace)),
            ids,
            pod_ip,
            port,
            discovery: Mutex::new(Some(Discovery::new(registries.clone(), !local))),
            registries,
            senders: Vec::new(),
            receivers: Vec::new(),
            control: var("MFDK_NMOS_CONTROL")
                .filter(|v| !v.is_empty())
                .map(|href| (href, var("MFDK_AUTH_MODE").as_deref() != Some("off"))),
            device: None,
            started,
            raise: 0,
            base: Timing {
                w: 0,
                g: 0,
                d: 0,
                m: 0,
                cap: 0,
            },
        }))
    }

    /// The resources with the registrar `host` named at `registrar_at`
    /// and the timing in force `moved` from [`Nmos::base`]: each Flow's
    /// write lateness is the member flow's `W_0 + Y` less the raise
    /// allowance Y, and with its earliest commit moved as the timing is,
    /// and the ports' version is the later of the naming and the timing's
    /// apply point.
    pub fn instance(&self, host: &str, registrar_at: u64, moved: Moved) -> Instance {
        let (write, earliest, at) = moved;
        let senders = self.senders.iter().map(|s| {
            let mut s = s.clone();
            s.flow.lateness =
                (s.flow.lateness).map(|(w, e)| (w - self.raise as i64 + write, e + earliest));
            s
        });
        Instance {
            ids: self.ids.clone(),
            label: self.label.clone(),
            host: host.into(),
            port: self.port,
            senders: senders.collect(),
            receivers: self
                .receivers
                .iter()
                .cloned()
                .map(|mut r| {
                    r.read_lateness_ns += earliest;
                    r
                })
                .collect(),
            control: self.control.clone(),
            ncp: self.device.is_some(),
            ports_at: registrar_at.max(at),
            registrar_at,
        }
    }

    /// The resources at its start: a singleton's as its own, a set's as
    /// its log holds them.
    pub fn resources(&self, replica: Option<&Replica>) -> Vec<(Kind, Value)> {
        let v = replica.map_or_else(|| self.alone((self.base.m, self.started)), view);
        self.served(&v, tai_now())
    }

    /// A singleton's view: itself as registrar from its start, with the
    /// margin `m` in force from `at` on.
    fn alone(&self, (m, at): (u64, u64)) -> View {
        View {
            registrar: Some((0, self.pod_ip.clone(), self.started)),
            registered: None,
            timing: vec![(at, Timing { m, ..self.base })],
        }
    }

    /// The resources at `now` from `v`: none before a set's log names a
    /// registrar, as each engine's own address and start would differ.
    fn served(&self, v: &View, now: u64) -> Vec<(Kind, Value)> {
        let Some((_, host, at)) = &v.registrar else {
            return Vec::new();
        };
        let moved = moved(&self.base, &v.timing, now);
        self.instance(host, *at, moved).resources()
    }

    /// Keeps `served`, what the Node API answers, at the resources in
    /// force, and the registration while this process is the registrar,
    /// until `stop` is set.
    /// A singleton's documents follow `margin`, its margin in force.
    pub fn run(
        &self,
        replica: Option<&Replica>,
        margin: &AtomicU64,
        served: &Served,
        stop: &AtomicBool,
    ) {
        let mut reg = Registration::default();
        let mut warned = false;
        let mut schedule = Schedule::new();
        // When this leader last asked the log to name it registrar.
        let mut asked: Option<Instant> = None;
        // This process recorded the set's first registration as begun, in
        // its current reign, and so may take a Node it finds for a stale one.
        let mut fresh = false;
        let mut owner = None;
        // A singleton's margin in force, and since when.
        let mut alone = (self.base.m, self.started);
        while !stop.load(Ordering::Acquire) {
            thread::sleep(TURN);
            let mut guard = self
                .discovery
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(discovery) = guard.as_mut() else {
                return;
            };
            // The term first, then whether it leads, then one read of the
            // log for the documents and the registration: a view read in a
            // later term than the one captured fails the fence below.
            let term = replica.map(Replica::term);
            let leads = replica.is_some_and(Replica::leads);
            let v = replica.map(view);
            let stamp = v.as_ref().and_then(|v| v.registrar.as_ref().map(|r| r.2));
            let holds = || match (replica, term) {
                (Some(r), Some(term)) => {
                    let current = r.commands.get().observed().registrar.as_ref().map(|r| r.2);
                    let leads = r.leads();
                    owns((term, stamp), (r.term(), current), leads)
                }
                _ => true,
            };
            // Leadership can change twice between samples.
            if owner != term.zip(stamp) {
                owner = term.zip(stamp);
                (reg, asked, fresh, schedule) =
                    (Registration::default(), None, false, Schedule::new());
            }
            let m = margin.load(Ordering::Acquire);
            if m != alone.0 {
                alone = (m, tai_now());
            }
            let resources = match &v {
                Some(v) => self.served(v, tai_now()),
                None => self.served(&self.alone(alone), tai_now()),
            };
            *served.lock().unwrap_or_else(PoisonError::into_inner) = resources.clone();
            let me = (replica.map_or(0, |r| r.slot), self.pod_ip.as_str());
            let (reign, recorded) = match (turn(v, leads, me), replica) {
                (Turn::Step(reign, recorded), _) => (reign, recorded),
                (Turn::Name, Some(r)) => {
                    // Once per heartbeat at most, as a commit can take
                    // longer than a turn to apply.
                    if asked.is_none_or(|at| at.elapsed() >= HEARTBEAT) {
                        let pod_ip = self.pod_ip.clone();
                        if holds() {
                            r.commit(Body::Registrar {
                                ordinal: r.slot,
                                pod_ip,
                            });
                            asked = Some(Instant::now());
                        }
                    }
                    (reg, fresh) = (Registration::default(), false);
                    continue;
                }
                (Turn::Begin(registrar_at), Some(r)) => {
                    let begun = Body::Registered {
                        registrar_at,
                        held: Vec::new(),
                    };
                    fresh = holds() && r.commit(begun);
                    continue;
                }
                _ => {
                    (reg, asked, fresh) = (Registration::default(), None, false);
                    continue;
                }
            };
            let now = Instant::now();
            let old = discovery.refresh(now);
            let endpoints = discovery.current();
            if endpoints.is_empty() && !warned {
                log(
                    events::NMOS_UNREGISTERED,
                    "No compatible registry found. The Node API stays available while discovery retries.",
                    Value::Null,
                );
            }
            warned = endpoints.is_empty();
            if !schedule.ready(now, &mut reg, old.as_deref(), endpoints) {
                continue;
            }
            let held = (recorded.as_ref())
                .filter(|_| !fresh)
                .map(|r| r.iter().filter_map(held).collect::<Vec<_>>());
            // Each request only in the reign the step began in.
            let mut registries: Vec<_> = endpoints
                .iter()
                .map(|h| Fenced {
                    inner: h.clone(),
                    holds,
                })
                .collect();
            let at = endpoints[reg.current()].addr.clone();
            match reg.step(&mut registries, &resources, held.as_deref()) {
                Ok(changed) => {
                    fresh = false;
                    if let Some(all) = changed {
                        let msg = format!("registered {} resources at {at}", all.len());
                        log(events::NMOS_REGISTERED, &msg, json!({"registry": at}));
                    }
                    // Recorded until the log holds it: a write that did
                    // not commit is made again at the next step.
                    if let (Some(r), Some(registrar_at), Some(now)) =
                        (replica, reign, reg.registered())
                    {
                        let now: Vec<_> = (now.iter())
                            .map(|(k, id, v)| (k.name().into(), id.clone(), v.clone()))
                            .collect();
                        if recorded.as_ref() != Some(&now) && holds() {
                            r.commit(Body::Registered {
                                registrar_at,
                                held: now,
                            });
                        }
                    }
                    schedule = Schedule {
                        backoff: MIN_BACKOFF,
                        due: Instant::now() + HEARTBEAT,
                    };
                }
                // Deposed mid-step: the next turn starts over.
                Err(_) if !holds() => {}
                Err(
                    Error::Unreachable(why)
                    | Error::Refused(why)
                    | Error::Denied(why)
                    | Error::Conflict(why),
                ) => {
                    let msg = format!("NMOS registry {at}: {why}");
                    log(events::NMOS_REGISTRY_FAILED, &msg, json!({"registry": at}));
                    schedule.failed(Instant::now(), &reg);
                }
            }
        }
    }

    /// Removes the Node, and with it every resource of the instance, from
    /// every registry, as any of them may hold it.
    pub fn delete(&self) {
        let Some(discovery) = self
            .discovery
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return;
        };
        let node = self.ids.id(&["node"]);
        for registry in discovery.current() {
            let _ = register::delete(&mut registry.clone(), Kind::Node, &node);
        }
    }
}

/// Resolve one marked input after planning, before applying timing.
pub fn receiver(name: &str, port: &Value, planned: Option<&Value>) -> Option<Receiver> {
    if port["nmos"] != "receiver" {
        return None;
    }
    Some(Receiver {
        name: name.into(),
        caps: mfdk_nmos::caps::Constraints::resolve(port, planned)?,
        group_hint: mfdk_nmos::caps::hint(port, name)?,
        read_lateness_ns: 0,
        offset: 0,
    })
}

/// What an engine does in a turn.
#[derive(Debug, PartialEq)]
enum Turn {
    /// Nothing: it does not lead.
    Follow,
    /// Asks the log to name it registrar.
    Name,
    /// Records the set's first registration as begun, as the registrar
    /// named at this stamp, before any request.
    Begin(u64),
    /// Registers, as the registrar named at this stamp or as a singleton,
    /// from what the log recorded.
    Step(Option<u64>, Option<Vec<(String, String, String)>>),
}

/// The [`Turn`] of the engine at `me`, its ordinal and pod address, that
/// `leads` or not, with what its set's log holds, `v`, or as a singleton.
/// A registration none recorded begins with a record of its own, so no
/// later registrar, this engine started again included, takes a Node it
/// finds for a stale one.
fn turn(v: Option<View>, leads: bool, me: (u32, &str)) -> Turn {
    let Some(v) = v else {
        return Turn::Step(None, None);
    };
    match v.registrar {
        _ if !leads => Turn::Follow,
        Some((k, ip, at)) if (k, ip.as_str()) == me => match v.registered {
            None => Turn::Begin(at),
            recorded => Turn::Step(Some(at), recorded),
        },
        _ => Turn::Name,
    }
}

/// What a set's log holds for NMOS, read under one lock.
#[derive(Clone, Debug, Default)]
pub struct View {
    pub registrar: Option<(u32, String, u64)>,
    pub registered: Option<Vec<(String, String, String)>>,
    pub timing: Vec<(u64, Timing)>,
}

fn owns(captured: (u64, Option<u64>), current: (u64, Option<u64>), leads: bool) -> bool {
    leads && captured == current
}

fn view(r: &Replica) -> View {
    projection(r.commands.get().observed())
}

fn projection(o: &mfdk_replica::observe::Observed) -> View {
    View {
        registrar: o.registrar.clone(),
        registered: o.registered.clone(),
        timing: o.timing.clone(),
    }
}

/// How far the timing in force moved the write lateness and the earliest
/// commit from the base timing, in ns, and the apply point it comes from.
pub type Moved = (i64, i64, u64);

/// The [`Moved`] from `base` of the timing in force at `now`: the last of
/// `timing` applied by then, or its first when a prune ahead of `now`
/// left none. As `W = M + K + D + w - X` and `E = M + K - X`, a change of
/// M moves both, one of D or w the write lateness alone; no log entry
/// changes K or X. A proposal, which `timing` does not hold, moves
/// nothing.
pub fn moved(base: &Timing, timing: &[(u64, Timing)], now: u64) -> Moved {
    let in_force = timing.iter().rev().find(|(at, _)| *at <= now);
    let Some((at, t)) = in_force.or(timing.first()) else {
        return (0, 0, 0);
    };
    let by = |now: u64, then: u64| now as i64 - then as i64;
    let m = by(t.m, base.m);
    (m + by(t.d, base.d) + by(t.w, base.w), m, *at)
}

fn held((kind, id, version): &(String, String, String)) -> Option<Held> {
    Some((Kind::parse(kind)?, id.clone(), version.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mfdk_mxl::flow::{Essence, FlowDef};

    fn env(unset: &str) -> impl Fn(&str) -> Option<String> {
        let unset = unset.to_owned();
        move |name: &str| {
            let v = match name {
                "MFDK_NMOS_SEED" => "example-cluster",
                "MFDK_NAMESPACE" => "production-demo",
                "MFDK_NMOS_INSTANCE" => "mixer",
                "MFDK_POD_IP" => "10.0.0.7",
                "MFDK_NMOS_REGISTRY" => "http://reg-a:8010,http://reg-b:8010",
                _ => return None,
            };
            (name != unset).then(|| v.to_owned())
        }
    }

    #[test]
    fn dns_churn_cannot_shorten_a_total_outage_backoff() {
        let urls = Http::parse("http://a:80,http://b:80,http://c:80").unwrap();
        let mut schedule = Schedule::new();
        let start = schedule.due;
        let mut reg = Registration::default();
        let mut attempts = Vec::new();
        for t in 0..=35 {
            let now = start + Duration::from_secs(t);
            let n = 2 + (t % 2) as usize;
            if schedule.ready(now, &mut reg, Some(&urls[..5 - n]), &urls[..n]) {
                attempts.push(t);
                schedule.failed(now, &reg);
            }
        }
        assert_eq!(attempts, [0, 1, 3, 7, 15, 25, 35]);
    }

    /// A registry on a simulated clock: it drops a Node, and all under it,
    /// 12 s after its last heartbeat, and answers `code`, 0 for not at
    /// all, once it took `room` POSTs of resources.
    #[derive(Default)]
    struct Expiring {
        held: std::collections::BTreeSet<String>,
        now: u64,
        beat: u64,
        room: usize,
        code: u16,
    }

    impl mfdk_nmos::register::Transport for Expiring {
        fn send(&mut self, _: &str, path: &str, body: Option<&Value>) -> Result<u16, String> {
            if self.now > self.beat + 12 {
                self.held.clear();
            }
            let Some(body) = body else {
                assert!(path.contains("/health/nodes/"), "{path}");
                if !self.held.contains("n") {
                    return Ok(404);
                }
                self.beat = self.now;
                return Ok(200);
            };
            if self.room == 0 {
                return match self.code {
                    0 => Err("no answer".into()),
                    code => Ok(code),
                };
            }
            self.room -= 1;
            let id = body["data"]["id"].as_str().unwrap();
            if id == "n" {
                self.beat = self.now;
            }
            Ok(if self.held.insert(id.into()) {
                201
            } else {
                200
            })
        }
    }

    // Registries that fail in turn part way through ten resources get all
    // of them within a minute, at one step a second at most: each is asked
    // again before the Node there expires. Without progress the backoff
    // still grows to 10 s.
    #[test]
    fn a_failed_step_that_progressed_starts_the_backoff_again() {
        let doc = |k, id: String| (k, json!({"id": id, "version": "1:0"}));
        let mut all = vec![doc(Kind::Node, "n".into()), doc(Kind::Device, "d".into())];
        all.extend((0..8).map(|i| doc(Kind::Sender, format!("s{i}"))));
        let run = |urls: usize, room: usize, code: u16| {
            let mut registries: Vec<_> = (0..urls).map(|_| Expiring::default()).collect();
            let mut reg = Registration::default();
            let mut schedule = Schedule::new();
            let start = schedule.due;
            let mut waits = Vec::new();
            loop {
                let mut at = schedule.due;
                let t = (at - start).as_secs();
                if t > 60 {
                    return Err(waits);
                }
                for r in &mut registries {
                    (r.now, r.room, r.code) = (t, room, code);
                }
                if reg.step(&mut registries, &all, None).is_ok() {
                    return Ok(registries[reg.current()].held.len());
                }
                // A request without an answer times out.
                at += Duration::from_secs(if code == 0 { 2 } else { 0 });
                schedule.failed(at, &reg);
                waits.push((schedule.due - at).as_secs());
                assert!(waits.last() >= Some(&1));
            }
        };
        for urls in [1, 2] {
            for code in [429, 503, 0] {
                for room in 1..=4 {
                    let what = format!("{urls} registries, {room} a step, then {code}");
                    assert_eq!(run(urls, room, code), Ok(10), "{what}");
                }
            }
        }
        assert_eq!(run(2, 0, 503), Err(vec![1, 2, 4, 8, 10, 10, 10, 10, 10]));
    }

    #[test]
    fn only_explicit_local_addresses_without_cluster_markers_allow_multicast() {
        for (ip, marker, allowed) in [
            ("10.0.0.7", "", false),
            ("invalid", "", false),
            ("127.0.0.1", "MFDK_POD_NAME", false),
            ("127.0.0.1", "KUBERNETES_SERVICE_HOST", false),
            ("127.0.0.1", "", true),
        ] {
            let var = |key: &str| match key {
                "MFDK_POD_IP" => Some(ip.into()),
                k if k == marker => Some("present".into()),
                k => env("MFDK_NMOS_REGISTRY")(k),
            };
            let n = Nmos::from_env(&json!({"nmos":{"is04":true}}), var, 0)
                .unwrap()
                .unwrap();
            assert_eq!(
                n.discovery
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .allows_multicast(),
                allowed
            );
        }
    }

    /// A registry on a local port that holds the Node after a POST,
    /// forgets it on a DELETE and records each request line.
    fn registry() -> (String, std::sync::Arc<Mutex<Vec<String>>>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        thread::spawn(move || {
            let mut held = false;
            for s in l.incoming() {
                let mut r = BufReader::new(s.unwrap());
                let (mut line, mut len) = (String::new(), 0);
                r.read_line(&mut line).unwrap();
                loop {
                    let mut h = String::new();
                    r.read_line(&mut h).unwrap();
                    if let Some(n) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = n.trim().parse().unwrap();
                    }
                    if h == "\r\n" {
                        break;
                    }
                }
                r.read_exact(&mut vec![0; len]).unwrap();
                let (method, path) = line.split_once(' ').unwrap();
                let code = match (method, path.contains("/health/")) {
                    ("POST", true) if !held => 404,
                    ("POST", _) => {
                        held = true;
                        200
                    }
                    _ => {
                        held = false;
                        204
                    }
                };
                log.lock().unwrap().push(format!("{method} {}", held));
                let answer = format!("HTTP/1.1 {code} X\r\nContent-Length: 0\r\n\r\n");
                r.get_mut().write_all(answer.as_bytes()).unwrap();
            }
        });
        (addr, seen)
    }

    // The stop's DELETE waits for a step in flight, and no step runs
    // after it, so a heartbeat due later cannot answer 404 and register
    // the Node again.
    #[test]
    fn no_step_runs_after_the_node_is_deleted() {
        let (addr, seen) = registry();
        let at = format!("http://{addr}");
        let var = |n: &str| match n {
            "MFDK_NMOS_REGISTRY" => Some(at.clone()),
            n => env("")(n),
        };
        let on = json!({"nmos": {"is04": true}});
        let n = Nmos::from_env(&on, var, 7).unwrap().unwrap();
        let (served, stop) = (Served::default(), AtomicBool::new(false));
        thread::scope(|s| {
            s.spawn(|| n.run(None, &AtomicU64::new(0), &served, &stop));
            while seen.lock().unwrap().is_empty() {
                thread::sleep(Duration::from_millis(50));
            }
            n.delete();
            let deleted = seen.lock().unwrap().len();
            thread::sleep(HEARTBEAT + 2 * TURN);
            assert_eq!(
                seen.lock().unwrap().len(),
                deleted,
                "{:?}",
                seen.lock().unwrap()
            );
            stop.store(true, Ordering::Release);
        });
    }

    // A registry that answers 404 must not end the cleanup before one
    // that holds the Node.
    #[test]
    fn a_stop_deletes_the_node_at_every_registry() {
        let (a, seen_a) = registry();
        let (b, seen_b) = registry();
        let urls = format!("http://{a},http://{b}");
        let var = |n: &str| match n {
            "MFDK_NMOS_REGISTRY" => Some(urls.clone()),
            n => env("")(n),
        };
        let on = json!({"nmos": {"is04": true}});
        Nmos::from_env(&on, var, 7).unwrap().unwrap().delete();
        for seen in [seen_a, seen_b] {
            assert_eq!(*seen.lock().unwrap(), ["DELETE false"]);
        }
    }

    // Before its log names a registrar, a set's engine serves nothing,
    // as its own address and start would differ from the others'.
    #[test]
    fn a_set_serves_nothing_until_a_registrar_is_named() {
        let on = json!({"nmos": {"is04": true}});
        let n = Nmos::from_env(&on, env(""), 7).unwrap().unwrap();
        let host = |r: &[(Kind, Value)]| r[0].1["api"]["endpoints"][0]["host"].clone();
        assert_eq!(host(&n.resources(None)), "10.0.0.7");
        assert!(n.served(&View::default(), 9).is_empty());
        let named = View {
            registrar: Some((1, "10.0.0.9".to_owned(), 5)),
            ..View::default()
        };
        assert_eq!(host(&n.served(&named, 9)), "10.0.0.9");
    }

    #[test]
    fn a_new_term_or_registrar_invalidates_the_step() {
        let captured = (1, Some(5));
        assert!(owns(captured, captured, true));
        assert!(!owns(captured, captured, false));
        assert!(!owns(captured, (2, Some(5)), true));
        assert!(!owns(captured, (1, Some(6)), true));
    }

    // A registrar whose first registration the log has not recorded
    // records it as begun before any request; started again at the same
    // ordinal and address, it then continues what the log holds, so a
    // Node its lost record registered is never taken for a stale one.
    #[test]
    fn a_registrar_records_its_first_registration_before_sending() {
        let me = (1, "10.0.0.9");
        let mut v = View {
            registrar: Some((1, "10.0.0.9".to_owned(), 5)),
            ..View::default()
        };
        assert_eq!(turn(Some(v.clone()), true, me), Turn::Begin(5));
        v.registered = Some(Vec::new());
        assert_eq!(
            turn(Some(v.clone()), true, me),
            Turn::Step(Some(5), Some(Vec::new()))
        );
        assert_eq!(turn(Some(v.clone()), false, me), Turn::Follow);
        assert_eq!(turn(Some(v), true, (2, "10.0.0.9")), Turn::Name);
        assert_eq!(turn(None, false, me), Turn::Step(None, None));
    }

    /// `n` with one Sender, whose member flow publishes W = 5000 and
    /// E = -2000 at Y = 1000 from the base M = 100.
    fn sending(mut n: Nmos) -> Nmos {
        (n.raise, n.base) = (1_000, timing(100));
        n.senders.push(Sender {
            name: "out".into(),
            flow: FlowDef {
                id: "f".into(),
                label: "out".into(),
                group_hint: "out:Audio".into(),
                lateness: Some((5_000, -2_000)),
                its_shift: vec![("in".into(), 3)],
                rate: mfdk_time::Rate::new(48_000, 1).unwrap(),
                essence: Essence::Audio { channels: 2 },
            },
        });
        n
    }

    fn flow(r: Vec<(Kind, Value)>) -> Value {
        r.into_iter().find(|(k, _)| *k == Kind::Flow).unwrap().1
    }

    fn tags(f: &Value) -> (Value, Value) {
        let at = |k: &str| f["tags"][format!("urn:x-mfdk:{k}-ns")].clone();
        (at("write-lateness"), at("earliest-commit"))
    }

    fn timing(m: u64) -> Timing {
        Timing {
            w: 8,
            g: 1,
            d: 10,
            m,
            cap: 0,
        }
    }

    // A Flow's lateness tags and version are those in force: a raise of
    // M moves both tags from its apply point on and not before, and two
    // engines of other addresses and starts serve the same bytes from the
    // same log, as a replay, restart or takeover reads it.
    #[test]
    fn a_flow_follows_the_timing_in_force() {
        let on = json!({"nmos": {"is04": true}});
        let engine = |ip: &'static str, started| {
            let var = move |n: &str| match n {
                "MFDK_POD_IP" => Some(ip.to_owned()),
                n => env("")(n),
            };
            sending(Nmos::from_env(&on, var, started).unwrap().unwrap())
        };
        let (a, b) = (engine("10.0.0.7", 7), engine("10.0.0.8", 9));
        let mut log = mfdk_replica::observe::Observed::default();
        log.registrar(1, "10.0.0.9".into(), 5);
        let entry = |apply_ns, m| Body::Timing {
            timing: timing(m),
            apply_ns,
        };
        log.apply(&entry(3, 100));
        let proposal = entry(100, 400);
        let v = projection(&log);
        let before = flow(a.served(&v, 50));
        assert_eq!(tags(&before), (json!(["4000"]), json!(["-2000"])));
        assert_eq!(flow(a.served(&v, 101)), before);
        log.apply(&proposal);
        let v = projection(&log);
        assert_eq!(flow(a.served(&v, 99)), before);
        let after = flow(a.served(&v, 100));
        assert_eq!(tags(&after), (json!(["4300"]), json!(["-1700"])));
        assert_eq!(after["version"], mfdk_nmos::version(100));
        assert_eq!(after["tags"]["urn:x-mfdk:its-shift"], json!(["in=3"]));
        let bytes = |engine: &Nmos, v: &View| {
            engine
                .served(v, 110)
                .into_iter()
                .map(|(_, doc)| serde_json::to_vec(&doc).unwrap())
                .collect::<Vec<_>>()
        };
        let restored = serde_json::from_slice(&serde_json::to_vec(&log).unwrap()).unwrap();
        assert_eq!(bytes(&a, &v), bytes(&b, &projection(&restored)));
        log.registrar(2, "10.0.0.8".into(), 110);
        let takeover = projection(&log);
        assert_eq!(bytes(&a, &takeover), bytes(&b, &takeover));
        let taken = flow(b.served(&takeover, 110));
        assert_eq!(tags(&taken), tags(&after));
        assert_eq!(taken["version"], mfdk_nmos::version(110));
        // A prune ahead of the clock keeps the timing it applies next.
        let pruned = View {
            timing: v.timing[1..].to_vec(),
            ..v.clone()
        };
        assert_eq!(a.served(&pruned, 99), a.served(&v, 100));
    }

    // The move is what the schedule computes: the write lateness and
    // earliest commit of a set started at one timing, moved to another,
    // are those of a set started at the other.
    #[test]
    fn a_move_is_what_the_schedule_computes() {
        use mfdk_rt::schedule::{Profile, Schedule, Timing as Durations};
        let lateness = |t: &Timing| {
            let floor = Durations {
                margin: t.m,
                hold: t.d,
                window: t.w,
                compute: 0,
                jitter: 0,
            };
            let rate = mfdk_time::Rate::new(50, 1).unwrap();
            let mut s = Schedule::new(
                mfdk_time::Harness,
                rate,
                1,
                2,
                true,
                Profile::Replicated,
                floor,
            )
            .unwrap();
            s.write_ahead(3_000_000).unwrap();
            s.lateness()
        };
        let (from, to) = (
            timing(10_000_000),
            Timing {
                d: 13_000_000,
                w: 9_000_000,
                ..timing(25_000_000)
            },
        );
        let (write, earliest, _) = moved(&from, &[(1, to)], 1);
        let (a, b) = (lateness(&from), lateness(&to));
        assert_eq!(
            (a.write + write, a.earliest + earliest),
            (b.write, b.earliest)
        );
    }

    // A singleton's documents follow its margin in force: a raise moves
    // its Flow's tags, versioned from when it served the raise.
    #[test]
    fn a_singleton_follows_its_margin_in_force() {
        let on = json!({"nmos": {"is04": true}});
        let var = |n: &str| match n {
            "MFDK_NMOS_REGISTRY" => None,
            n => env("")(n),
        };
        let mut n = sending(Nmos::from_env(&on, var, 7).unwrap().unwrap());
        // No DNS answers. The listener must keep serving through retries.
        n.discovery = Mutex::new(Some(Discovery::from_resolv_conf(b"", true)));
        let (served, stop, margin) = (
            Arc::new(Served::default()),
            AtomicBool::new(false),
            AtomicU64::new(100),
        );
        let addr = listen("127.0.0.1:0", Arc::clone(&served), None).unwrap();
        let now = || {
            use std::io::{Read, Write};
            let mut socket = std::net::TcpStream::connect(addr).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            socket.write_all(b"GET /x-nmos/node/v1.3/flows HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").unwrap();
            let mut reply = String::new();
            socket.read_to_string(&mut reply).unwrap();
            let (header, body) = reply.split_once("\r\n\r\n").unwrap();
            assert!(header.contains(" 200 "), "{header}");
            serde_json::from_str::<Value>(body).unwrap()[0].clone()
        };
        let (started, raised, at) = thread::scope(|s| {
            s.spawn(|| n.run(None, &margin, &served, &stop));
            thread::sleep(TURN + TURN / 2);
            let started = now();
            let at = tai_now();
            margin.store(400, Ordering::Release);
            thread::sleep(2 * TURN);
            stop.store(true, Ordering::Release);
            (started, now(), at)
        });
        assert_eq!(tags(&started), (json!(["4000"]), json!(["-2000"])));
        assert_eq!(started["version"], mfdk_nmos::version(7));
        assert_eq!(tags(&raised), (json!(["4300"]), json!(["-1700"])));
        let version = |v: &Value| {
            v.as_str()
                .unwrap()
                .split_once(':')
                .map(|(s, n)| (s.parse::<u64>().unwrap(), n.parse::<u64>().unwrap()))
        };
        let at = mfdk_nmos::version(at);
        assert!(version(&raised["version"]) >= version(&json!(at)));
    }

    // A two-format input is a Receiver of both formats.
    #[test]
    fn a_receiver_takes_every_format_its_input_accepts() {
        let port = json!({"caps":{"formats":["video/v210","video/v210a"]},"formats": ["video/v210", "video/v210a"], "kind": "video", "nmos": "receiver"});
        let r = receiver("src", &port, None).unwrap();
        assert_eq!(
            r.caps.document()["media_types"],
            json!(["video/v210", "video/v210a"])
        );
        assert_eq!(r.caps.format(), "urn:x-nmos:format:video");
        assert!(receiver("src", &json!({"kind": "video"}), None).is_none());
    }

    #[test]
    fn the_configuration_comes_from_the_environment() {
        let on = json!({"nmos": {"is04": true}});
        let n = Nmos::from_env(&on, env(""), 7).unwrap().unwrap();
        assert_eq!(n.ids.id(&["node"]), "308b51d0-2615-5300-9bb5-e1b360915e9e");
        assert_eq!(n.label, "mixer production-demo");
        assert_eq!(n.port, PORT);
        assert_eq!(n.registries.len(), 2);
        assert_eq!(n.control, None);
        let api = |name: &str| match name {
            "MFDK_NMOS_CONTROL" => Some("http://mixer.production-demo:8080/api/v1".into()),
            "MFDK_AUTH_MODE" => Some("off".into()),
            n => env("")(n),
        };
        let n = Nmos::from_env(&on, api, 7).unwrap().unwrap();
        let control = Some(("http://mixer.production-demo:8080/api/v1".into(), false));
        assert_eq!(n.control, control);
        let off = json!({"nmos": {"is04": false}});
        assert!(Nmos::from_env(&off, env(""), 7).unwrap().is_none());
    }

    // Ids derived from a part left empty would collide across instances.
    #[test]
    fn a_missing_seed_namespace_or_address_refuses_the_start() {
        let on = json!({"nmos": {"is04": true}});
        for unset in ["MFDK_NMOS_SEED", "MFDK_NAMESPACE", "MFDK_POD_IP"] {
            let err = Nmos::from_env(&on, env(unset), 7).err().unwrap();
            assert_eq!(err.code, crate::exit::REFUSED, "{unset}");
        }
        let tls = |n: &str| match n {
            "MFDK_NMOS_REGISTRY" => Some("https://reg:443".into()),
            n => env("")(n),
        };
        assert!(Nmos::from_env(&on, tls, 7).is_err());
        // The seed is needed with no registry too, so ids never change
        // when one is added.
        let unregistered = |n: &str| match n {
            "MFDK_NMOS_REGISTRY" => None,
            n => env("")(n),
        };
        assert!(Nmos::from_env(&on, unregistered, 7).unwrap().is_some());
        let seedless = |n: &str| match n {
            "MFDK_NMOS_REGISTRY" | "MFDK_NMOS_SEED" => None,
            n => env("")(n),
        };
        assert!(Nmos::from_env(&on, seedless, 7).is_err());
        // A process started outside the chart runs without NMOS.
        let bare = Nmos::from_env(&on, env("MFDK_NMOS_INSTANCE"), 7).unwrap();
        assert!(bare.is_none());
    }
}
