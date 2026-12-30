//! NMOS IS-04: the Node API every engine serves and the registration the
//! registrar keeps, the singleton or the engine that leads within its
//! lease. The witness has no NMOS role.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use mfdk_nmos::discovery::Discovery;
use mfdk_nmos::register::{self, Error, Fenced, Held, Http, Registration};
use mfdk_nmos::{Ids, Instance, Kind, Receiver, Sender, Subscription};
use mfdk_obs::log::{events, log};
use mfdk_obs::metrics::{Counter, Gauge, Registry, closed, spec};
use mfdk_replica::contact::Timing;
use mfdk_replica::entry::{Body, Decl, Envelope};
use mfdk_replica::exchange::tai_now;
use mfdk_replica::observe::Observed;
use mfdk_replica::timeline::Slot;
use mfdk_time::Rate;
use serde_json::{Value, json};

use crate::exit::Exit;
use crate::replica::Replica;
use crate::replica::api::NO_LEADER;

/// How often the registrar heartbeats.
const HEARTBEAT: Duration = Duration::from_secs(5);
/// How often it looks at its role and the resources.
const TURN: Duration = Duration::from_secs(1);
/// How long a stop waits for the Node to leave every registry.
const DELETE: Duration = Duration::from_secs(2);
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
    connection: Option<Arc<mfdk_obs::ops::AnyRoutes>>,
    upgrade: Option<Arc<mfdk_obs::ops::Upgrade>>,
) -> Result<std::net::SocketAddr, Exit> {
    let listener = mfdk_obs::ops::bind(Some(addr))
        .map_err(|e| Exit::refused(format!("MFDK_NMOS_LISTEN {addr}: {e}")))?;
    let resources = move || {
        served
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    };
    let routes = mfdk_nmos::node::routes(resources, connection);
    mfdk_obs::ops::serve_any_origin(listener, routes, upgrade)
        .map_err(|e| Exit::error(format!("the NMOS listener: {e}")))
}

/// What the registrar and the Connection API report.
#[derive(Clone, Default)]
pub struct Series {
    registered: Gauge,
    heartbeat_age: Gauge,
    accepted: Counter,
    failed: Counter,
    /// By kind and outcome, with IS-05 on.
    activations: Vec<(String, String, Counter)>,
}

impl Series {
    pub fn register(r: &Registry, is05: bool) -> Series {
        const ACTIVATIONS: &str = "mfdk_nmos_activations_total";
        let values = |label| closed(spec(ACTIVATIONS), label);
        let activation = |kind: &String, outcome: String| {
            let c = r.counter(ACTIVATIONS, &[("kind", kind), ("outcome", &outcome)]);
            (kind.clone(), outcome, c)
        };
        let posts = |outcome| r.counter("mfdk_nmos_registrations_total", &[("outcome", outcome)]);
        let heartbeat_age = r.gauge("mfdk_nmos_heartbeat_age_seconds", &[]);
        heartbeat_age.set(f64::NAN);
        Series {
            registered: r.gauge("mfdk_nmos_registered", &[]),
            heartbeat_age,
            accepted: posts("ok"),
            failed: posts("failed"),
            activations: (values("kind").iter().filter(|_| is05))
                .flat_map(|k| values("outcome").into_iter().map(move |o| activation(k, o)))
                .collect(),
        }
    }

    fn turn(&self, reg: &Registration) {
        self.registered.set(f64::from(u8::from(reg.holds_node())));
        let age = reg.beaten().map(|at| at.elapsed().as_secs_f64());
        self.heartbeat_age.set(age.unwrap_or(f64::NAN));
    }

    fn activated(&self, kind: &str, ok: bool) {
        let outcome = if ok { "ok" } else { "failed" };
        let mut all = self.activations.iter();
        if let Some((.., c)) = all.find(|(k, o, _)| k == kind && o == outcome) {
            c.inc();
        }
    }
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
    /// The Connection API's backend, while it is served.
    pub connection: Option<Arc<Connect>>,
    /// The IS-12 device model, with IS-12 on.
    pub device: Option<Arc<mfdk_nmos::device::Device>>,
    /// The monitors of that model, which the supervisor feeds.
    pub monitors: Option<Arc<crate::monitor::Monitors>>,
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
    pub series: Series,
    /// Held across each step. A stop takes the last endpoints and
    /// prevents a later step from registering the Node again.
    discovery: Arc<Mutex<Option<Discovery>>>,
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
            discovery: Arc::new(Mutex::new(Some(Discovery::new(registries.clone(), !local)))),
            registries,
            series: Series::default(),
            senders: Vec::new(),
            receivers: Vec::new(),
            control: var("MFDK_NMOS_CONTROL")
                .filter(|v| !v.is_empty())
                .map(|href| (href, var("MFDK_AUTH_MODE").as_deref() != Some("off"))),
            connection: None,
            device: None,
            monitors: None,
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
            connection: self.connection.is_some(),
            ncp: self.device.is_some(),
            ports_at: registrar_at.max(at),
            registrar_at,
        }
    }

    /// Whether the MXL domain's id, which the Connection API names, was
    /// read; true while the API is not served.
    pub fn domain_read(&self) -> bool {
        use mfdk_nmos::connection::Backend;
        (self.connection.as_ref()).is_none_or(|c| c.domain().is_some())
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
        let mut instance = self.instance(host, *at, moved);
        if let Some(c) = &self.connection {
            let commands = c.path.commands.get();
            subscribe(&mut instance, commands.observed(), &c.ports, now);
        }
        instance.resources()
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
            // Deleted at a departure. The thread runs until the stop: one that
            // ends before it counts as failed.
            let Some(discovery) = guard.as_mut() else {
                continue;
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
            self.series.turn(&reg);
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
            let stepped = reg.step(&mut registries, &resources, held.as_deref());
            let (accepted, failed) = reg.posted();
            self.series.accepted.add(accepted);
            // One not sent for a lost lease did not fail.
            if holds() {
                self.series.failed.add(failed);
            }
            match stepped {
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
    /// every registry, as any of them may hold it. The caller is the
    /// supervisor, whose beat the liveness probe reads: it waits
    /// `DELETE` at most, over a registry's step under way, a name's
    /// lookup and every registry, each asked by a thread of its own.
    pub fn delete(&self) {
        let (discovery, node) = (self.discovery.clone(), self.ids.id(&["node"]));
        let (done, all) = mpsc::channel::<()>();
        thread::spawn(move || {
            let taken = (discovery.lock().unwrap_or_else(PoisonError::into_inner)).take();
            for mut registry in taken.iter().flat_map(|d| d.current().to_vec()) {
                let (done, node) = (done.clone(), node.clone());
                thread::spawn(move || {
                    let _ = register::delete(&mut registry, Kind::Node, &node);
                    drop(done);
                });
            }
        });
        // Nothing is sent: it ends with the last thread or the time.
        let _ = all.recv_timeout(DELETE);
        self.series.registered.set(0.0);
    }
}

/// The IS-05 command of each configured port that `descriptor` marks
/// as a sender or a receiver, by its role and name, with IS-04 and
/// IS-05 on; none with either off. `outputs` and `inputs` give each
/// configured port's name and its declared entry.
pub fn is05_commands<'a>(
    descriptor: &Value,
    outputs: impl Iterator<Item = (&'a str, usize)>,
    inputs: impl Iterator<Item = (&'a str, usize)>,
) -> Vec<String> {
    if descriptor["nmos"]["is04"] != true || descriptor["nmos"]["is05"] != true {
        return Vec::new();
    }
    let ports = &descriptor["components"][0];
    let marked = |role: &'static str, list: &'static str| {
        move |(name, entry): (&str, usize)| {
            (ports[list][entry]["nmos"] == role).then(|| crate::routes::command(role, name))
        }
    };
    let senders = outputs.filter_map(marked("sender", "outputs"));
    senders
        .chain(inputs.filter_map(marked("receiver", "inputs")))
        .collect()
}

/// The declaration every IS-05 command `name` is admitted under: it sets
/// its port, and a scheduled one locks the port until it applies, up to
/// 24 h ahead.
pub fn is05_decl(name: &str) -> Decl {
    Decl {
        keys: vec![name.to_owned()],
        set: true,
        lock: true,
        max_ahead: 24 * 3600 * 1_000_000_000,
    }
}

/// How long a PATCH waits for the definition of the flow it names.
const LOOKUP: Duration = Duration::from_secs(1);

/// The most such lookups at once, as each can outlast its PATCH.
const LOOKUPS: usize = 16;

/// How long a domain definition that could not be read is not read again.
const DOMAIN_RETRY: Duration = Duration::from_secs(10);

/// The id the definition of the MXL domain at `dir` gives it.
pub fn domain_id(dir: &std::path::Path) -> Option<String> {
    let def = std::fs::read(dir.join("domain_def.json")).ok()?;
    let def: Value = serde_json::from_slice(&def).ok()?;
    def["id"].as_str().map(str::to_owned)
}

/// What bounds the margin a new sender may ask of an input.
pub struct Ceiling {
    /// The timing the set starts with, and the raise allowance Y in ns.
    pub base: Timing,
    pub raise: u64,
    /// The write lateness `W_0 + Y` the outputs publish, in ns.
    pub published: i64,
    /// The margin input `input` needs reading a flow of a definition.
    pub floor: crate::replica::InputFloor,
}

impl Ceiling {
    /// Refuses, naming `margin_ceiling`, the flow of definition `def` for
    /// input `input` when the write lateness it publishes needs a margin
    /// the set cannot raise to from the timing `now` in force. One without
    /// a published write lateness passes.
    fn admits(&self, input: u16, def: &str, now: &Timing) -> Result<(), Refusal> {
        let floor = (self.floor)(input, Some(def));
        let most = [self.base.m, self.base.d, self.base.w, self.raise];
        let most = most.into_iter().fold(0, u64::saturating_add);
        let needs = floor.m.saturating_add(now.d).saturating_add(now.w);
        if !floor.tagged || needs <= most {
            return Ok(());
        }
        Err((
            400,
            format!(
                "margin_ceiling: the flow needs a margin of {} us, past what the write \
                 lateness of {} us the outputs publish allows",
                floor.m / 1000,
                self.published / 1000
            ),
        ))
    }
}

/// What `observed` holds staged and active on `port` at `now`, and as
/// pending the first activation taken out ahead of its apply point.
fn connected(observed: &Observed, port: &Port, now: u64) -> State {
    let parse = |s: &str| serde_json::from_str::<Value>(s).ok();
    let Some(c) = observed.connections.get(&port.command) else {
        return State::default();
    };
    let active = c.active_at(now);
    let taken = c.active.iter().find(|(at, _)| *at > now);
    State {
        staged: c.staged.as_deref().and_then(parse),
        pending: taken.and_then(|(at, (_, a))| Some((parse(a)?, *at))),
        active: active.and_then(|(at, (p, a))| Some((parse(p)?, parse(a)?, at))),
    }
}

/// Sets on the resources of `instance` what the connections active at `now`
/// say of `ports`, their version raised to the last one's apply point.
fn subscribe(instance: &mut Instance, observed: &Observed, ports: &[Port], now: u64) {
    let mut last = 0;
    let mut of = |role: &str, name: &str| {
        let command = crate::routes::command(role, name);
        let Some(port) = ports.iter().find(|p| p.command == command) else {
            return Subscription::default();
        };
        let state = connected(observed, port, now);
        last = last.max(state.active.as_ref().map_or(0, |(.., at)| *at));
        let active = mfdk_nmos::connection::active(port, &state, None);
        // IS-04 names the peer of an active Receiver alone, or of a Sender
        // that pushes to one unicast Receiver, which none does over MXL.
        let on = active["master_enable"] == true;
        let peer = active["sender_id"].as_str().filter(|_| on);
        Subscription {
            active: on,
            peer: peer.map(str::to_owned),
        }
    };
    for s in &mut instance.senders {
        s.subscription = of("sender", &s.name);
    }
    for r in &mut instance.receivers {
        r.subscription = of("receiver", &r.name);
    }
    instance.ports_at = instance.ports_at.max(last);
}

/// The IS-05 Connection API's backend on a replica's command path.
pub struct Connect {
    pub path: crate::replica::api::Path,
    /// The MXL domain's directory.
    pub domain: std::path::PathBuf,
    /// The caps of each receiver, by its IS-05 command.
    pub caps: std::collections::BTreeMap<String, mfdk_nmos::caps::Constraints>,
    /// The IS-05 command of each input, in the lane's order.
    pub inputs: Vec<String>,
    /// The domain's rate and its tick in indices.
    pub rate: (Rate, u64),
    pub ceiling: Ceiling,
    /// The ports, as the API serves them.
    pub ports: Vec<Port>,
    /// The domain's id once read, or when a read last failed.
    read: Mutex<Result<String, Option<Instant>>>,
    /// Held once by each lookup of a flow under way.
    lookups: Arc<()>,
    /// The commands it may still send the log now.
    writes: mfdk_nmos::Writes,
    pub series: Series,
}

/// Refuses the flow of definition `def` whose rate an input of a domain at
/// `rate` with ticks of `block` indices cannot read, as opening it would.
fn check_rate(def: &str, discrete: bool, (rate, block): (Rate, u64)) -> Result<(), String> {
    let why = |m: mfdk_mxl::flow::Mismatch| m.to_string();
    if discrete {
        return mfdk_mxl::flow::check_grain_rate(def, rate).map_err(why);
    }
    (mfdk_rt::lane::continuous_rate(def, rate, block).map(|_| ())).map_err(why)
}

impl Connect {
    pub fn new(
        path: crate::replica::api::Path,
        domain: std::path::PathBuf,
        caps: std::collections::BTreeMap<String, mfdk_nmos::caps::Constraints>,
        inputs: Vec<String>,
        rate: (Rate, u64),
        ceiling: Ceiling,
        ports: Vec<Port>,
    ) -> Connect {
        let read = Mutex::new(Err(None));
        Connect {
            path,
            domain,
            caps,
            inputs,
            rate,
            ceiling,
            ports,
            read,
            lookups: Default::default(),
            writes: Default::default(),
            series: Default::default(),
        }
    }

    fn principal() -> mfdk_replica::entry::Principal {
        mfdk_replica::entry::Principal {
            sub: "anonymous".into(),
            via: mfdk_replica::entry::Via::NmosIs05,
            ..Default::default()
        }
    }

    /// The definition of `flow`, `None` when the domain does not give it
    /// within [`LOOKUP`]. A listing would miss a flow the mount brings only
    /// once it is looked up by name, and an absent one can hold that lookup
    /// for seconds, so it runs on a thread of its own. With [`LOOKUPS`] of
    /// them under way, only a listed flow is read, which holds nothing.
    fn definition(&self, flow: &str) -> Option<String> {
        let dir = self.domain.join(format!("{flow}.mxl-flow"));
        let file = dir.join("flow_def.json");
        let one = self.lookups.clone();
        // Counts this lookup, those under way and `self`.
        if Arc::strong_count(&one) > LOOKUPS + 1 {
            let mut listed = std::fs::read_dir(&self.domain).ok()?.flatten();
            listed.find(|e| e.path() == dir)?;
            return std::fs::read_to_string(file).ok();
        }
        let (found, def) = mpsc::channel();
        let lookup = move || {
            let _ = found.send(std::fs::read_to_string(file));
            drop(one);
        };
        let thread = thread::Builder::new().name("flow-lookup".into());
        thread.spawn(lookup).ok()?;
        def.recv_timeout(LOOKUP).ok()?.ok()
    }

    /// The activation on `port` among `commands`: its command, as
    /// requested, and its apply point.
    fn activation<'a>(
        port: &Port,
        commands: impl Iterator<Item = (&'a Slot, &'a Envelope)>,
    ) -> Option<(mfdk_replica::entry::CommandId, Value, u64)> {
        let mut on = commands.filter(|(_, e)| e.name == port.command);
        on.find_map(|(slot, e)| {
            let args: Value = serde_json::from_slice(&e.args).ok()?;
            let a = &args["activation"];
            a.is_object().then(|| (e.id, a.clone(), slot.0))
        })
    }

    /// The answer to a write the command path refused with `p`, and whether
    /// it can still apply.
    fn failed(p: mfdk_api::Problem) -> Failed {
        let why = match p.code() {
            // IS-05 has no 422.
            "too_far_ahead" => (400, "the activation is over 24 h ahead".into()),
            // 409 is another API version's here too.
            "too_late" => (500, "it applies before the cancel: read /active".into()),
            // Until every engine enabled it; 409 is another API version's.
            "command_unavailable" => (503, "a replica does not take connections yet".into()),
            // It may still commit, so no 503: a client that sent it again
            // would meet its own activation or make a second.
            "not_applied" if p.detail.as_deref() != Some(NO_LEADER) => {
                (500, "not known to be applied: read /staged".into())
            }
            _ => {
                let why = p.detail.clone().unwrap_or_else(|| p.code().into());
                (p.status(), why)
            }
        };
        (why, p.code() == "not_applied")
    }

    /// Takes the write `args` on `port` to the command path.
    fn send(
        &self,
        port: &Port,
        mut args: Value,
        received: u64,
    ) -> Result<(u16, Option<u64>), Failed> {
        use mfdk_api::activation::parse_time;
        use mfdk_replica::entry::{Late, Request, Requested};
        if let Some(input) = self.inputs.iter().position(|c| *c == port.command) {
            args["input"] = json!(input);
        }
        let a = &args["activation"];
        let time = || {
            a["requested_time"]
                .as_str()
                .and_then(parse_time)
                .unwrap_or(0)
        };
        let requested = match a["mode"].as_str() {
            Some("activate_scheduled_absolute") => Requested::Absolute(time()),
            // From the one receipt, whichever ports of a bulk it activates.
            Some("activate_scheduled_relative") => {
                Requested::Absolute(received.saturating_add(time()))
            }
            _ => Requested::Immediate,
        };
        let stage_only = a.is_null();
        let immediate = requested == Requested::Immediate && !stage_only;
        let request = Request {
            key: None,
            principal: Connect::principal(),
            name: port.command.clone(),
            digest: mfdk_replica::entry::is05_digest(&port.command),
            args: args.to_string().into_bytes(),
            requested,
            late: Late::Earliest,
            expires: None,
            preempt: false,
        };
        let record = (self.path.submit)(request, stage_only).map_err(Connect::failed)?;
        use mfdk_api::Status::*;
        match record.status {
            Scheduled if stage_only => Ok((200, None)),
            Scheduled if immediate => {
                let why = "the activation is not applied yet: read /active";
                Err(((500, why.into()), true))
            }
            Scheduled => Ok((202, record.apply_at)),
            // A slow answer can find it applied already.
            Applied | Unchanged if !immediate && !stage_only => Ok((202, record.apply_at)),
            Applied | Unchanged => {
                // The reducer runs ahead of the clock: the answer says that
                // the connection is in use.
                let left = |at: u64| at.saturating_sub(tai_now());
                if immediate && let Some(left) = record.apply_at.map(left) {
                    thread::sleep(Duration::from_nanos(left));
                }
                Ok((200, record.apply_at))
            }
            _ => {
                let why = record.reason.unwrap_or_else(|| "not applied".into());
                Err(((500, why), false))
            }
        }
    }
}

use mfdk_nmos::connection::{Failed, Port, Refusal, State};

impl mfdk_nmos::connection::Backend for Connect {
    fn state(&self, port: &Port) -> State {
        let commands = self.path.commands.get();
        let mut state = connected(commands.observed(), port, tai_now());
        // One the reducer took out shows in what is observed only once the
        // state it leads to is recorded.
        let open = || Connect::activation(port, commands.unrecorded());
        state.pending = state.pending.or_else(|| open().map(|(_, a, at)| (a, at)));
        state
    }

    fn domain(&self) -> Option<String> {
        let mut read = self.read.lock().unwrap_or_else(PoisonError::into_inner);
        if let Err(at) = *read
            && at.is_none_or(|at| at.elapsed() >= DOMAIN_RETRY)
        {
            *read = domain_id(&self.domain).ok_or(Some(Instant::now()));
            if read.is_err() && at.is_none() {
                let msg = "the domain's domain_def.json cannot be read or gives no id: not ready until it does";
                log(events::NMOS_DOMAIN_UNREAD, msg, Value::Null);
            }
        }
        read.as_ref().ok().cloned()
    }

    fn check(&self, port: &Port, flow: &str) -> Result<(), Refusal> {
        let Some(def) = self.definition(flow) else {
            return Ok(());
        };
        let Ok(parsed) = serde_json::from_str(&def) else {
            return Ok(());
        };
        let caps = self.caps.get(&port.command);
        if caps.is_some_and(|caps| !caps.accepts(&parsed)) {
            return Err((400, format!("flow {flow} is outside the receiver's caps")));
        }
        let discrete = parsed["format"] != "urn:x-nmos:format:audio";
        check_rate(&def, discrete, self.rate)
            .map_err(|why| (400, format!("flow {flow}: {why}")))?;
        let input = self.inputs.iter().position(|c| *c == port.command);
        let Some(input) = input.and_then(|i| i.try_into().ok()) else {
            return Ok(());
        };
        let timing = (self.path.commands.get().observed()).timing_at(tai_now());
        self.ceiling
            .admits(input, &def, &timing.unwrap_or(self.ceiling.base))
    }

    fn now(&self) -> u64 {
        tai_now()
    }

    fn submit(
        &self,
        port: &Port,
        args: Value,
        received: u64,
    ) -> Result<(u16, Option<u64>), Failed> {
        if !self.writes.take() {
            return Err(((503, "too many connections asked for".into()), false));
        }
        let kind = match args["activation"]["mode"].as_str() {
            Some("activate_scheduled_absolute") => Some("absolute"),
            Some("activate_scheduled_relative") => Some("relative"),
            Some(_) => Some("immediate"),
            None => None,
        };
        let answer = self.send(port, args, received);
        if let Some(kind) = kind {
            self.series.activated(kind, answer.is_ok());
        }
        answer
    }

    /// Under no rate of its own: it needs an activation that was. One the
    /// reducer took out applies whatever is sent.
    fn cancel(&self, port: &Port) -> Result<(), Failed> {
        let open = Connect::activation(port, self.path.commands.get().pending());
        let state = connected(self.path.commands.get().observed(), port, tai_now());
        let Some((id, _, _)) = open.filter(|_| state.pending.is_none()) else {
            return Err(Connect::failed(mfdk_api::Problem::new("too_late")));
        };
        (self.path.cancel)(id, Connect::principal())
            .map(|_| ())
            .map_err(Connect::failed)
    }

    /// One that wrote leaves an audit record. The API names no client, so a
    /// refused one is an event under the rate limit: no client can fill the
    /// log with refusals.
    fn answered(&self, port: &Port, status: u16, wrote: bool) {
        static HELD: AtomicU64 = AtomicU64::new(0);
        if !wrote {
            if status >= 400 {
                mfdk_obs::log::log_counted(
                    events::NMOS_WRITE_REFUSED,
                    "connection PATCH refused",
                    json!({"object": port.command, "status": status}),
                    &HELD,
                );
            }
            return;
        }
        let outcome = match status {
            200 => "accepted",
            202 => "scheduled",
            _ => "not_applied",
        };
        let write = |r| mfdk_obs::log::audit("command", r);
        mfdk_api::Audit::begin(&port.command, &Connect::principal(), write)
            .answered(status, &json!({"status": outcome}));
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
        subscription: Subscription::default(),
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

fn projection(o: &Observed) -> View {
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
    use crate::common::logged::{Logged, logged};
    use mfdk_mxl::flow::{Essence, FlowDef};

    /// What a write asks of the command path.
    type Asked = (mfdk_replica::entry::Requested, Value);

    /// A backend with the inputs `cam-a` and `cam-b` whose command path
    /// answers `answer` and keeps what it was asked.
    fn connect(
        answer: impl Fn() -> Result<mfdk_api::Record, mfdk_api::Problem> + Send + Sync + 'static,
    ) -> (Connect, Port, Arc<Mutex<Vec<Asked>>>) {
        let known = mfdk_replica::timeline::Commands::new([].into(), [0; 32], [].into());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let into = asked.clone();
        let path = crate::replica::api::Path {
            submit: Arc::new(move |r, _| {
                let args = serde_json::from_slice(&r.args).unwrap();
                into.lock().unwrap().push((r.requested, args));
                answer()
            }),
            cancel: Arc::new(|_, _| unreachable!()),
            commands: crate::replica::Live::new(known),
        };
        let ceiling = Ceiling {
            base: timing(100),
            raise: 0,
            published: 0,
            floor: Box::new(|_, _| Default::default()),
        };
        let command = |name| crate::routes::command("receiver", name);
        let port = Port {
            role: mfdk_nmos::connection::Role::Receiver,
            id: "r".into(),
            command: command("cam-b"),
            flow: None,
        };
        let inputs = vec![command("cam-a"), command("cam-b")];
        let rate = (Rate::new(50, 1).unwrap(), 1);
        let c = Connect::new(path, "/".into(), [].into(), inputs, rate, ceiling, vec![]);
        (c, port, asked)
    }

    fn scheduled() -> mfdk_api::Record {
        mfdk_api::Record {
            id: mfdk_replica::entry::CommandId([1; 16]),
            name: String::new(),
            status: mfdk_api::Status::Scheduled,
            requested: mfdk_replica::entry::Requested::Immediate,
            apply_at: Some(5),
            late_by: 0,
            restamps: 0,
            reason: None,
            idem: None,
            revision: None,
            cancellable_until: None,
        }
    }

    // A lookup the domain holds holds no PATCH, and past the most at once an
    // unlisted flow has none, so none outlives its PATCH without bound. A
    // listed flow is judged all the same, and one that only a lookup by name
    // finds is while there is room. A pipe in place of the definition holds a
    // read of it until something writes there; a path out of the domain names
    // a flow that no listing does.
    #[test]
    fn held_lookups_hold_no_connection_and_are_bounded() {
        use mfdk_nmos::connection::Backend as _;
        let (mut c, port, _) = connect(|| Ok(scheduled()));
        let root = std::env::temp_dir().join(format!("mfdk-held-{}", std::process::id()));
        c.domain = root.join("domain");
        let dir = |at: &str| {
            let flow = root.join(at);
            std::fs::create_dir_all(&flow).unwrap();
            flow.join("flow_def.json")
        };
        let other =
            r#"{"format":"urn:x-nmos:format:video","grain_rate":{"numerator":25,"denominator":1}}"#;
        for at in ["domain/listed.mxl-flow", "brought.mxl-flow"] {
            std::fs::write(dir(at), other).unwrap();
        }
        let pipe = std::ffi::CString::new(dir("held.mxl-flow").to_str().unwrap()).unwrap();
        // SAFETY: `pipe` is a string that ends in NUL.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        let (c, port) = (Arc::new(c), Arc::new(port));
        assert_eq!(c.check(&port, "../brought").unwrap_err().0, 400);
        while Arc::strong_count(&c.lookups) > 1 {
            thread::yield_now();
        }
        let (done, checked) = mpsc::channel();
        for _ in 0..LOOKUPS {
            let (c, port, done) = (c.clone(), port.clone(), done.clone());
            thread::spawn(move || done.send(c.check(&port, "../held")));
        }
        for _ in 0..LOOKUPS {
            let within = Duration::from_secs(4);
            assert_eq!(checked.recv_timeout(within), Ok(Ok(())));
        }
        let asked = Instant::now();
        assert_eq!(c.check(&port, "../held"), Ok(()));
        assert!(asked.elapsed() < LOOKUP, "a lookup past the most at once");
        assert_eq!(c.check(&port, "listed").unwrap_err().0, 400);
        std::fs::remove_dir_all(root).unwrap();
    }

    // A domain without its definition is told once, not at each read.
    #[test]
    fn an_unread_domain_is_told_once() {
        use mfdk_nmos::connection::Backend as _;
        if let Some(log) = logged("nmos::tests::an_unread_domain_is_told_once") {
            let msg = "the domain's domain_def.json cannot be read or gives no id: \
                       not ready until it does";
            assert_eq!(log.of("nmos.domain_unread"), [json!({"msg": msg})]);
            return;
        }
        let (c, ..) = connect(|| Ok(scheduled()));
        assert_eq!([c.domain(), c.domain()], [None, None]);
    }

    // A receiver's command names its input by the lane's order, by which an
    // activation brings the input up, and a relative time counts from the
    // PATCH's receipt, one for all ports of a bulk, not from the submit.
    #[test]
    fn a_connections_command_names_its_input_and_counts_from_the_receipt() {
        use mfdk_nmos::connection::Backend as _;
        use mfdk_replica::entry::Requested;
        let (c, port, asked) = connect(|| Ok(scheduled()));
        let relative = json!({"params": {}, "activation":
            {"mode": "activate_scheduled_relative", "requested_time": "2:0"}});
        assert_eq!(c.submit(&port, relative.clone(), 7), Ok((202, Some(5))));
        let (requested, args) = asked.lock().unwrap()[0].clone();
        assert_eq!(args["input"], 1);
        assert_eq!(requested, Requested::Absolute(2_000_000_007));
        // An answer so late that it is applied is still that of a schedule.
        let applied = || {
            let mut record = scheduled();
            record.status = mfdk_api::Status::Applied;
            Ok(record)
        };
        let (c, port, _) = connect(applied);
        assert_eq!(c.submit(&port, relative, 7), Ok((202, Some(5))));
    }

    // Each activation counts by its kind and by whether the command path
    // took it, and parameters staged alone count nowhere.
    #[test]
    fn an_activation_counts_by_kind_and_outcome() {
        use mfdk_nmos::connection::Backend as _;
        let r = Registry::new();
        let series = Series::register(&r, true);
        let kinds = [
            ("activate_immediate", "immediate"),
            ("activate_scheduled_absolute", "absolute"),
            ("activate_scheduled_relative", "relative"),
        ];
        let send = |ok: bool, activation| {
            let answer = move || match ok {
                true => Ok(mfdk_api::Record {
                    status: mfdk_api::Status::Applied,
                    ..scheduled()
                }),
                false => Err(mfdk_api::Problem::new("too_far_ahead")),
            };
            let (mut c, port, _) = connect(answer);
            c.series = series.clone();
            let _ = c.submit(&port, json!({"params": {}, "activation": activation}), 7);
        };
        let counts = || {
            let page = r.render();
            let of = |kind, outcome| {
                let labels = format!("{{kind=\"{kind}\",outcome=\"{outcome}\"}}");
                let name = format!("mfdk_nmos_activations_total{labels} ");
                let line = page.lines().find_map(|l| l.strip_prefix(&name)).unwrap();
                line.parse::<u32>().unwrap()
            };
            kinds.map(|(_, k)| (of(k, "ok"), of(k, "failed")))
        };
        send(true, Value::Null);
        assert_eq!(counts(), [(0, 0); 3]);
        for (n, (mode, _)) in kinds.into_iter().enumerate() {
            let activation = json!({"mode": mode, "requested_time": "2:0"});
            send(true, activation.clone());
            assert_eq!(counts()[n], (1, 0), "{mode}");
            send(false, activation);
            assert_eq!(counts()[n], (1, 1), "{mode}");
        }
    }

    // Each refusal of the command path as IS-05 answers it, and whether the
    // write can still apply: only one whose fate nobody knows.
    #[test]
    fn a_refused_connection_says_whether_it_can_still_apply() {
        use mfdk_nmos::connection::Backend as _;
        let now = || json!({"params": {}, "activation": {"mode": "activate_immediate"}});
        for (code, status, may) in [
            ("too_far_ahead", 400, false),
            ("command_unavailable", 503, false),
            ("not_applied", 500, true),
            ("too_late", 500, false),
        ] {
            let (c, port, _) = connect(move || Err(mfdk_api::Problem::new(code)));
            let ((s, _), can) = c.submit(&port, now(), 0).unwrap_err();
            assert_eq!((s, can), (status, may), "{code}");
        }
        let gone = || Err(mfdk_api::Problem::new("not_applied").detail(NO_LEADER));
        let (c, port, _) = connect(gone);
        assert_eq!(c.submit(&port, now(), 0).unwrap_err().0.0, 503);
        let (c, port, _) = connect(|| Ok(scheduled()));
        let ((status, _), can) = c.submit(&port, now(), 0).unwrap_err();
        assert_eq!((status, can), (500, true), "without a fate");
    }

    // One client cannot keep the log busy: a write past the rate is
    // refused and never handed on, and a later one is taken again.
    #[test]
    fn connections_past_the_rate_are_refused() {
        use mfdk_nmos::connection::Backend as _;
        let (c, port, asked) = connect(|| Ok(scheduled()));
        let stage = || c.submit(&port, json!({"params": {}, "activation": null}), 0);
        let taken = (0..10_000).take_while(|_| stage().is_ok()).count();
        assert!((256..10_000).contains(&taken), "{taken}");
        assert_eq!(asked.lock().unwrap().len(), taken);
        std::thread::sleep(Duration::from_millis(60));
        assert!(stage().is_ok());
    }

    // A PATCH that wrote leaves one audit record with its outcome. A
    // refused one is an event that names the port, and however many come,
    // few are written.
    #[test]
    fn a_write_is_audited_and_refusals_leave_few_records() {
        use mfdk_nmos::connection::Backend as _;
        let name = "nmos::tests::a_write_is_audited_and_refusals_leave_few_records";
        if let Some(Logged(records)) = logged(name) {
            let (audits, events): (Vec<_>, Vec<_>) =
                records.into_iter().partition(|r| r["kind"] == "audit");
            let outcomes: Vec<_> = audits.iter().map(|r| r["outcome"].clone()).collect();
            assert_eq!(outcomes, ["accepted", "scheduled", "not_applied"]);
            assert!((1..100).contains(&events.len()), "{events:?}");
            for r in &events {
                assert_eq!(r["event"], "nmos.write_refused");
                assert_eq!(r["object"], "mfdk.is05.receiver.cam-b");
                assert_eq!(r["status"], 423);
            }
            return;
        }
        let (c, port, _) = connect(|| Ok(scheduled()));
        c.answered(&port, 200, true);
        c.answered(&port, 202, true);
        c.answered(&port, 503, true);
        c.answered(&port, 200, false);
        (0..1000).for_each(|_| c.answered(&port, 423, false));
    }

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

    // Only marked ports get an IS-05 command, and only with IS-04 and
    // IS-05 both declared, so a descriptor without IS-05 enables none.
    #[test]
    fn the_is05_flag_and_port_roles_select_the_commands() {
        let mut d = json!({"nmos": {"is04": true, "is05": true}, "components": [{
            "outputs": [{"nmos": "sender"}, {}],
            "inputs": [{"nmos": "receiver"}],
        }]});
        let outputs = || [("program", 0), ("preview", 1)].into_iter();
        let inputs = || [("cam-a", 0)].into_iter();
        assert_eq!(
            is05_commands(&d, outputs(), inputs()),
            ["mfdk.is05.sender.program", "mfdk.is05.receiver.cam-a"]
        );
        d["nmos"]["is05"] = json!(false);
        assert!(is05_commands(&d, outputs(), inputs()).is_empty());
        let decl = is05_decl("mfdk.is05.receiver.cam-a");
        assert!(decl.lock && decl.set);
        assert_eq!(decl.max_ahead, 24 * 3600 * 1_000_000_000);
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
        registry_down(Arc::default())
    }

    /// As [`registry`], answering 500 while `down`.
    fn registry_down(down: Arc<AtomicBool>) -> (String, Arc<Mutex<Vec<String>>>) {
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
                    _ if down.load(Ordering::Acquire) => 500,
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

    /// Stops the registrar when dropped, so a failed assert ends the scope
    /// that joins its thread.
    struct Stop<'a>(&'a AtomicBool);

    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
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
            let _stop = Stop(&stop);
            let run = s.spawn(|| n.run(None, &AtomicU64::new(0), &served, &stop));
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
            // A control thread that ends before the stop fails the process.
            assert!(!run.is_finished());
        });
    }

    // The registrar's series follow the registry: a post it does not take
    // fails, a taken Node registers, a heartbeat it accepts has an age,
    // and one that stops answering or the stop's DELETE ends the
    // registration.
    #[test]
    fn the_series_follow_the_registration() {
        if let Some(log) = logged("nmos::tests::the_series_follow_the_registration") {
            let registered = log.of("nmos.registered").swap_remove(0);
            let at = registered["registry"].as_str().unwrap();
            assert!(at.starts_with("127.0.0.1:"), "{at}");
            let msg = format!("registered 2 resources at {at}");
            assert_eq!(registered, json!({"msg": msg, "registry": at}));
            let msg = format!("NMOS registry {at}: HTTP 500");
            let failed = json!({"msg": msg, "registry": at});
            assert_eq!(log.of("nmos.registry_failed")[0], failed);
            return;
        }
        let down = Arc::new(AtomicBool::new(true));
        let (addr, _) = registry_down(down.clone());
        let at = format!("http://{addr}");
        let var = |n: &str| match n {
            "MFDK_NMOS_REGISTRY" => Some(at.clone()),
            n => env("")(n),
        };
        let on = json!({"nmos": {"is04": true}});
        let mut n = Nmos::from_env(&on, var, 7).unwrap().unwrap();
        let r = Registry::new();
        n.series = Series::register(&r, false);
        let read = |name: &str| {
            let text = r.render();
            let line = text
                .lines()
                .find_map(|l| l.strip_prefix(name)?.strip_prefix(' '));
            line.unwrap().parse::<f64>().unwrap()
        };
        let registered = || read("mfdk_nmos_registered");
        let age = || read("mfdk_nmos_heartbeat_age_seconds");
        let posts = |o| read(&format!("mfdk_nmos_registrations_total{{outcome=\"{o}\"}}"));
        assert_eq!(
            (registered(), posts("ok"), posts("failed")),
            (0.0, 0.0, 0.0)
        );
        let until = |what: &str, done: &dyn Fn() -> bool| {
            let start = Instant::now();
            while !done() {
                assert!(start.elapsed() < 4 * HEARTBEAT, "{what}: {}", r.render());
                thread::sleep(Duration::from_millis(50));
            }
        };
        let (served, stop) = (Served::default(), AtomicBool::new(false));
        thread::scope(|s| {
            let _stop = Stop(&stop);
            s.spawn(|| n.run(None, &AtomicU64::new(0), &served, &stop));
            until("refused", &|| posts("failed") > 0.0);
            assert_eq!((registered(), posts("ok")), (0.0, 0.0));
            assert!(age().is_nan());
            down.store(false, Ordering::Release);
            until("registered", &|| registered() == 1.0);
            let resources = served.lock().unwrap().len() as f64;
            assert_eq!(posts("ok"), resources);
            until("heartbeat", &|| age() < HEARTBEAT.as_secs_f64());
            down.store(true, Ordering::Release);
            until("lost", &|| registered() == 0.0);
            let since = age();
            until("ageing", &|| age() > since);
            down.store(false, Ordering::Release);
            until("back", &|| registered() == 1.0);
        });
        n.delete();
        assert_eq!(registered(), 0.0);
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

    // A step at a registry that does not answer holds the discovery, and
    // the supervisor that takes the Node off beats for the liveness probe.
    #[test]
    fn a_stop_waits_a_bounded_time_for_a_step_under_way() {
        let on = json!({"nmos": {"is04": true}});
        let n = Nmos::from_env(&on, env(""), 7).unwrap().unwrap();
        let step = n.discovery.lock().unwrap();
        let (ended, end) = mpsc::channel();
        thread::scope(|s| {
            s.spawn(|| {
                n.delete();
                ended.send(()).unwrap();
            });
            let within = end.recv_timeout(DELETE + Duration::from_secs(1));
            drop(step);
            assert!(within.is_ok());
        });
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
                ordered_merge: false,
                rate: mfdk_time::Rate::new(48_000, 1).unwrap(),
                essence: Essence::Audio { channels: 2 },
            },
            subscription: Subscription::default(),
        });
        n
    }

    // A port's IS-04 subscription is what its active connection says, and
    // its version that activation's apply point: as started before it, and
    // from it on enabled or not. A Receiver names its peer while active
    // only, and a Sender none. A pending one shows nothing yet.
    #[test]
    fn the_subscription_and_version_follow_the_active_connection() {
        let n = Nmos::from_env(&json!({"nmos": {"is04": true}}), env(""), 7);
        let n = sending(n.unwrap().unwrap());
        let ports = [Port {
            role: mfdk_nmos::connection::Role::Sender,
            id: "s".into(),
            command: "mfdk.is05.sender.out".into(),
            flow: Some("f".into()),
        }];
        let mut o = Observed::default();
        let peer = "5fbec3b1-1b0f-417d-9059-8b94a47197ed";
        let args = json!({"activation": {"mode": "activate_immediate"},
            "params": {"master_enable": false, "receiver_id": peer}});
        o.activate(&ports[0].command, args.to_string().as_bytes(), 900);
        let sender = |now| {
            let mut i = n.instance("h", 5, (0, 0, 6));
            subscribe(&mut i, &o, &ports, now);
            let all = i.resources();
            let (_, s) = all.into_iter().find(|(k, _)| *k == Kind::Sender).unwrap();
            (s["subscription"].clone(), s["version"].clone())
        };
        let before = json!({"receiver_id": null, "active": true});
        assert_eq!(sender(899), (before, json!("0:6")));
        let after = json!({"receiver_id": null, "active": false});
        assert_eq!(sender(900), (after, json!("0:900")));

        let mut n = n;
        let input = json!({"kind": "video", "nmos": "receiver", "formats": ["video/v210"],
            "caps": {"formats": ["video/v210"]}});
        n.receivers.push(receiver("in", &input, None).unwrap());
        let ports = [Port {
            role: mfdk_nmos::connection::Role::Receiver,
            command: "mfdk.is05.receiver.in".into(),
            ..ports[0].clone()
        }];
        for (at, on) in [(1000, true), (2000, false)] {
            let args = json!({"activation": {"mode": "activate_immediate"},
                "params": {"master_enable": on, "sender_id": peer}});
            o.activate(&ports[0].command, args.to_string().as_bytes(), at);
        }
        let receiver = |now| {
            let mut i = n.instance("h", 5, (0, 0, 6));
            subscribe(&mut i, &o, &ports, now);
            let all = i.resources();
            let (_, r) = all.into_iter().find(|(k, _)| *k == Kind::Receiver).unwrap();
            r["subscription"].clone()
        };
        assert_eq!(receiver(1000), json!({"sender_id": peer, "active": true}));
        assert_eq!(receiver(2000), json!({"sender_id": null, "active": false}));
    }

    // A set that starts at M 100, D 0 and w 8 with Y 1000 reads a new
    // flow that needs up to 1100, less what D and w grew since. One past it
    // is refused by name; a floor no write lateness published is not.
    #[test]
    fn a_flow_that_needs_more_than_the_ceiling_is_refused_by_name() {
        let ceiling = |tagged| Ceiling {
            base: timing(100),
            raise: 1_000,
            published: 5_000_000,
            floor: Box::new(move |_, def| mfdk_replica::observe::Floor {
                m: def.unwrap().parse().unwrap(),
                tagged,
            }),
        };
        let now = timing(700);
        assert_eq!(ceiling(true).admits(0, "1100", &now), Ok(()));
        let (status, why) = ceiling(true).admits(0, "1101", &now).unwrap_err();
        assert_eq!(status, 400);
        assert!(
            why.starts_with("margin_ceiling: ") && why.contains("5000 us"),
            "{why}"
        );
        assert_eq!(ceiling(false).admits(0, "9000", &now), Ok(()));
        let grown = Timing { w: 18, ..now };
        assert!(ceiling(true).admits(0, "1091", &grown).is_err());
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
        if let Some(log) = logged("nmos::tests::a_singleton_follows_its_margin_in_force") {
            let msg = "No compatible registry found. The Node API stays available while discovery retries.";
            assert_eq!(log.of("nmos.unregistered"), [json!({"msg": msg})]);
            return;
        }
        let on = json!({"nmos": {"is04": true}});
        let var = |n: &str| match n {
            "MFDK_NMOS_REGISTRY" => None,
            n => env("")(n),
        };
        let mut n = sending(Nmos::from_env(&on, var, 7).unwrap().unwrap());
        // No DNS answers. The listener must keep serving through retries.
        n.discovery = Arc::new(Mutex::new(Some(Discovery::from_resolv_conf(b"", true))));
        let (served, stop, margin) = (
            Arc::new(Served::default()),
            AtomicBool::new(false),
            AtomicU64::new(100),
        );
        let addr = listen("127.0.0.1:0", Arc::clone(&served), None, None).unwrap();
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
        if let Some(log) =
            logged("nmos::tests::a_missing_seed_namespace_or_address_refuses_the_start")
        {
            let msg = "NMOS is on and MFDK_NMOS_INSTANCE is empty: no Node API, nothing registers";
            assert_eq!(log.of("nmos.unregistered"), [json!({"msg": msg})]);
            return;
        }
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
