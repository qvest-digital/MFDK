//! Registration of an instance's resources with an IS-04 registry over
//! plain HTTP.
//!
//! ```text
//! fresh     POST Node -- 201 --> POST the rest ---------------+
//!                     -- 200 --> DELETE Node, POST all -------+--> registered
//! held      heartbeat -- 200 --> DELETE removed, POST all ----+
//!                     -- 404 --> POST all --------------------+
//! registered: heartbeat; a changed resource is POSTed, a removed one
//! DELETEd; 404 registers in full again
//! unreachable or 5xx: the next registry, where the first request is a
//! heartbeat; 401, 403, 408, 429: asked again after the backoff
//! a step that stops part way: a later one at the same registry goes on
//! with what is left
//! a resource answered another 4xx: held back until it changes, and with
//! it what the registry lacks the parent of; the rest goes on
//! ```
//!
//! `held` is what the log records as registered, which a takeover
//! continues; a fresh log meeting a Node the registry holds deletes it
//! first, so nothing a predecessor left stays registered.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::{API_VERSION, Kind};

/// How long one request may take.
pub const TIMEOUT: Duration = Duration::from_secs(2);

/// Sends one request and answers its status.
pub trait Transport {
    fn send(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<u16, String>;
}

/// A registry's Registration API at `host:port`.
#[derive(Debug, Clone, Eq)]
pub struct Http {
    pub addr: String,
    /// The address of `addr` that accepted last, tried first.
    used: Option<SocketAddr>,
}

/// The same registry, whichever of its addresses accepted last.
impl PartialEq for Http {
    fn eq(&self, other: &Http) -> bool {
        self.addr == other.addr
    }
}

impl Http {
    pub fn new(addr: String) -> Self {
        Http { addr, used: None }
    }

    /// The registries of a comma-separated list of `http://host:port`
    /// URLs, in priority order, port 80 without one. `None` for a URL of
    /// another scheme.
    pub fn parse(urls: &str) -> Option<Vec<Http>> {
        let urls = urls.split(',').map(str::trim).filter(|u| !u.is_empty());
        urls.map(|u| {
            let rest = u.strip_prefix("http://")?;
            let addr = rest.split('/').next()?;
            let addr = addr.strip_suffix(':').unwrap_or(addr);
            // The colons of an IPv6 address are inside its brackets.
            let port = addr.rsplit(']').next()?.contains(':');
            let addr = format!("{addr}{}", if port { "" } else { ":80" });
            (addr != ":80").then(|| Http::new(addr))
        })
        .collect()
    }
}

/// Connects to the first of `to` that accepts, `used` before the others,
/// all of them within [`TIMEOUT`]. `used` becomes the one that accepted.
fn connect(mut to: Vec<SocketAddr>, used: &mut Option<SocketAddr>) -> Result<TcpStream, String> {
    to.sort_by_key(|addr| Some(*addr) != *used);
    let mut failed = "no address".to_owned();
    for addr in &to {
        match TcpStream::connect_timeout(addr, TIMEOUT / to.len() as u32) {
            Ok(s) => {
                *used = Some(*addr);
                return Ok(s);
            }
            Err(e) => failed = e.to_string(),
        }
    }
    Err(failed)
}

impl Transport for Http {
    fn send(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<u16, String> {
        let body = body.map(Value::to_string).unwrap_or_default();
        let to = self.addr.to_socket_addrs().map_err(|e| e.to_string())?;
        let mut s = connect(to.collect(), &mut self.used)?;
        s.set_read_timeout(Some(TIMEOUT))
            .map_err(|e| e.to_string())?;
        s.set_write_timeout(Some(TIMEOUT))
            .map_err(|e| e.to_string())?;
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.addr,
            body.len()
        );
        s.write_all(request.as_bytes()).map_err(|e| e.to_string())?;
        let mut head = [0u8; 12];
        s.read_exact(&mut head).map_err(|e| e.to_string())?;
        let status = std::str::from_utf8(&head[9..12]).ok();
        status
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| "no HTTP status".into())
    }
}

impl<T: Transport + ?Sized> Transport for &mut T {
    fn send(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<u16, String> {
        (**self).send(method, path, body)
    }
}

/// A transport that sends only while `holds` answers true, so a
/// registrar that lost its lease sends nothing more, mid-step included.
pub struct Fenced<T, F> {
    pub inner: T,
    pub holds: F,
}

impl<T: Transport, F: Fn() -> bool> Transport for Fenced<T, F> {
    fn send(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<u16, String> {
        if !(self.holds)() {
            return Err("no longer the registrar".into());
        }
        self.inner.send(method, path, body)
    }
}

/// Why a step stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The registry refused these resources: a 4xx but those below, or a
    /// 409 to another resource than the Node. They are not sent again until
    /// they change; the step sent all others.
    Refused(String),
    /// The registry denied access (401, 403), asked for time (408, 429)
    /// or refused a heartbeat: the next step asks again.
    Denied(String),
    /// The Node is registered under another API version (409): every
    /// step asks with a heartbeat until that is resolved.
    Conflict(String),
    /// No answer, or a server error: the next step heartbeats first at
    /// the next registry.
    Unreachable(String),
}

fn refusal(code: u16, kind: Kind, what: String) -> Error {
    let why = format!("{what}: HTTP {code}");
    match code {
        401 | 403 | 408 | 429 => Error::Denied(why),
        409 if kind == Kind::Node => Error::Conflict(why),
        _ => Error::Refused(why),
    }
}

/// A resource registered: its type, id and version, empty when what the
/// registry holds is not known.
pub type Held = (Kind, String, String);

fn base() -> String {
    format!("/x-nmos/registration/{API_VERSION}")
}

fn key(kind: Kind, doc: &Value) -> Held {
    let s = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    (kind, s(&doc["id"]), s(&doc["version"]))
}

const HISTORY_CAP: usize = 64;
const HISTORY_AGE: Duration = Duration::from_secs(600);

/// The registrar's view of what the registries hold.
#[derive(Debug, Default)]
pub struct Registration {
    /// What this process registered, `None` until it has.
    registered: Option<Vec<Held>>,
    /// What each URL held when the registrar left it, for removing stale
    /// children on return and going on where it stopped.
    previous: Vec<Vec<Held>>,
    /// A DNS withdrawal can be shorter than the life of a registered Node.
    withdrawn: std::collections::VecDeque<(Instant, Http, Vec<Held>)>,
    /// The registry changed: what the one in use holds is taken from
    /// `previous` once a heartbeat confirms the Node there.
    switched: bool,
    /// Something was registered or removed since a step last said so.
    changed: bool,
    /// The last step registered or removed something.
    progressed: bool,
    /// What the registry in use refused to register or delete, which is
    /// not sent again, each with the reason until a step returned it.
    refused: Vec<(Held, Option<String>)>,
    /// The Node is registered under another API version.
    conflict: bool,
    /// The registry in use answered the last step, refused resources or not.
    answered: bool,
    /// When the registry in use accepted a heartbeat last.
    beaten: Option<Instant>,
    /// The resources the last step posted: accepted, and not.
    posted: (u64, u64),
    /// The registry in use, an index into the step's list.
    current: usize,
}

impl Registration {
    /// What this process registered, `None` until it has.
    pub fn registered(&self) -> Option<&[Held]> {
        self.registered.as_deref()
    }

    /// The index of the registry in use.
    pub fn current(&self) -> usize {
        self.current
    }

    /// Whether the last step registered or removed something, an error at
    /// its end or not.
    pub fn progressed(&self) -> bool {
        self.progressed
    }

    /// Whether the registry in use holds the Node, as it answered the last
    /// step.
    pub fn holds_node(&self) -> bool {
        self.answered && self.registered().is_some_and(|r| holds(r, Kind::Node))
    }

    /// When a registry accepted a heartbeat last.
    pub fn beaten(&self) -> Option<Instant> {
        self.beaten
    }

    /// How many resources the last step posted that the registry accepted,
    /// and how many it did not.
    pub fn posted(&self) -> (u64, u64) {
        self.posted
    }

    fn post(&mut self, t: &mut impl Transport, kind: Kind, doc: &Value) -> Result<u16, Error> {
        let posted = post(t, kind, doc);
        match posted {
            Ok(_) => self.posted.0 += 1,
            Err(_) => self.posted.1 += 1,
        }
        posted
    }

    fn beat(&mut self, t: &mut impl Transport, node: &str) -> Result<bool, Error> {
        let held = beat(t, node)?;
        if held {
            self.beaten = Some(Instant::now());
        }
        Ok(held)
    }

    fn progress(&mut self) {
        self.changed = true;
        self.progressed = true;
    }

    /// DNS may replace or reorder the endpoints between steps. Keep
    /// history and the pending attempt attached to their addresses.
    pub fn refresh(&mut self, old: &[Http], new: &[Http]) {
        self.refresh_at(old, new, Instant::now());
    }

    fn refresh_at(&mut self, old: &[Http], new: &[Http], now: Instant) {
        let active = old.get(self.current);
        self.previous.resize_with(old.len(), Vec::new);
        if active.is_some() && !self.switched {
            self.previous[self.current] = self.registered.clone().unwrap_or_default();
        }
        // Restore returning addresses before evicting any history to
        // make room for this turn's withdrawals.
        self.withdrawn
            .retain(|(at, _, _)| now.duration_since(*at) < HISTORY_AGE);
        let mut next = vec![Vec::new(); new.len()];
        for (i, http) in new.iter().enumerate() {
            if let Some(j) = self.withdrawn.iter().position(|(_, h, _)| h == http) {
                next[i] = self.withdrawn.remove(j).unwrap().2;
            }
        }
        for (http, held) in old.iter().zip(self.previous.drain(..)) {
            if held.is_empty() {
                continue;
            }
            if let Some(i) = new.iter().position(|h| h == http) {
                next[i] = held;
            } else {
                if self.withdrawn.len() == HISTORY_CAP {
                    self.withdrawn.pop_front();
                }
                self.withdrawn.push_back((now, http.clone(), held));
            }
        }
        self.previous = next;
        // Preserve the next attempt even if DNS reorders the list.
        self.current = active
            .and_then(|a| new.iter().position(|h| h == a))
            .unwrap_or(0);
        if active != new.get(self.current) {
            self.switched = self.registered.is_some();
            self.answered = false;
            self.refused.clear();
        }
    }

    /// One step at the registry in use of `registries`: registers
    /// `resources` in full, continues `held`, or heartbeats and updates
    /// what changed. `Ok(Some(..))` when what is registered changed since a
    /// step last answered so. What a step registered before an error is not
    /// sent again. An unreachable registry moves on to the next registry,
    /// where the next step heartbeats first; as the registry may hold what
    /// was sent, no later step takes a Node it finds for a stale one. A
    /// refused resource is held back until it changes, the registry forgets
    /// the Node or its parent, or another registry is in use; a conflict
    /// until a heartbeat answers otherwise.
    pub fn step<T: Transport>(
        &mut self,
        registries: &mut [T],
        resources: &[(Kind, Value)],
        held: Option<&[Held]>,
    ) -> Result<Option<Vec<Held>>, Error> {
        self.progressed = false;
        self.posted = (0, 0);
        let want: Vec<Held> = resources.iter().map(|(k, d)| key(*k, d)).collect();
        // No Node to register: nothing is sent, nothing deleted.
        if want.first().is_none_or(|(k, _, _)| *k != Kind::Node) || registries.is_empty() {
            return Ok(None);
        }
        // The Node refused and none registered: nothing to keep alive.
        let registered = self.registered.as_deref();
        if self.refuses(&want[0]) && registered.is_some_and(|r| !holds(r, Kind::Node)) {
            return Ok(None);
        }
        self.current %= registries.len();
        let t = &mut registries[self.current];
        // A takeover posts every resource again, as a request in flight
        // when the registrar changed may have left one stale under a live
        // Node, which no heartbeat reports.
        if let (None, Some(held)) = (&self.registered, held) {
            self.registered = Some(held.to_vec());
            self.registered.iter_mut().for_each(forget);
        }
        let stepped = match self.conflict {
            true => self.beat(t, &want[0].1).map(|_| None),
            false => self.apply(t, resources, &want),
        };
        self.answered = matches!(stepped, Ok(_) | Err(Error::Refused(_)));
        match &stepped {
            Err(Error::Conflict(_)) => self.conflict = true,
            Err(e) => {
                let registered = self.registered.get_or_insert_default();
                if matches!(e, Error::Unreachable(_)) && registries.len() > 1 {
                    if !self.switched {
                        self.previous.resize_with(registries.len(), Vec::new);
                        self.previous[self.current] = registered.clone();
                    }
                    self.current = (self.current + 1) % registries.len();
                    self.switched = true;
                    self.refused.clear();
                }
            }
            Ok(_) => self.conflict = false,
        }
        stepped
    }

    /// Takes no version for granted at the registries not in use, which may
    /// share their records with the one in use or not.
    fn forget_others(&mut self) {
        self.previous.iter_mut().for_each(forget);
        self.withdrawn.iter_mut().for_each(|w| forget(&mut w.2));
    }

    fn refuses(&self, resource: &Held) -> bool {
        self.refused.iter().any(|(r, _)| r == resource)
    }

    fn apply(
        &mut self,
        t: &mut impl Transport,
        resources: &[(Kind, Value)],
        want: &[Held],
    ) -> Result<Option<Vec<Held>>, Error> {
        let node = want
            .first()
            .map(|(_, id, _)| id.clone())
            .unwrap_or_default();
        // Every step but a fresh one heartbeats first, so a registry asked
        // after a failover is never sent a diff it may not hold.
        let mut now = match self.registered.clone() {
            Some(mut known) if self.beat(t, &node)? => {
                if self.switched {
                    // The URLs may share a database or have independent
                    // histories: what only the other one took is not known here.
                    let here = self.previous.get(self.current).cloned();
                    let had = std::mem::replace(&mut known, here.unwrap_or_default());
                    for (kind, id, _) in had {
                        if !known.iter().any(|h| h.1 == id) {
                            known.push((kind, id, String::new()));
                        }
                    }
                }
                if !holds(&known, Kind::Node) {
                    // Registered by a request whose answer was lost.
                    known.insert(0, (Kind::Node, node, String::new()));
                }
                known
            }
            Some(_) => {
                // A full registration offers what was refused once more: the
                // Node's expiry between two requests also refuses its children.
                self.refused.clear();
                self.forget_others();
                Vec::new()
            }
            None => {
                let (kind, doc) = &resources[0];
                let posted = self.post(t, *kind, doc).inspect_err(|e| {
                    if matches!(e, Error::Refused(_)) {
                        self.refused.push((want[0].clone(), None));
                    }
                })?;
                self.progress();
                if posted == 200 {
                    delete(t, Kind::Node, &node)?;
                    Vec::new()
                } else {
                    want[..1].to_vec()
                }
            }
        };
        self.switched = false;
        let sent = self.update(t, resources, want, &mut now);
        // Kept at every error, so the next step sends only what is left.
        self.registered = Some(now.clone());
        sent?;
        self.forget_others();
        let why: Vec<_> = (self.refused.iter_mut())
            .filter_map(|(_, why)| why.take())
            .collect();
        match why.is_empty() {
            true => Ok(std::mem::take(&mut self.changed).then_some(now)),
            false => Err(Error::Refused(why.join("; "))),
        }
    }

    /// Brings what the registry holds, `now`, to `want`, leaving out what
    /// the registry refused.
    fn update(
        &mut self,
        t: &mut impl Transport,
        resources: &[(Kind, Value)],
        want: &[Held],
        now: &mut Vec<Held>,
    ) -> Result<(), Error> {
        self.refused
            .retain(|(r, _)| want.contains(r) || now.contains(r));
        // Children go before their parents, so none is left orphaned.
        for gone in now.clone().into_iter().rev() {
            if want.iter().any(|w| w.1 == gone.1) || self.refuses(&gone) {
                continue;
            }
            match delete(t, gone.0, &gone.1) {
                Ok(()) => {
                    now.retain(|h| *h != gone);
                    self.progress();
                }
                Err(Error::Refused(why)) => self.refused.push((gone, Some(why))),
                Err(e) => return Err(e),
            }
        }
        for ((kind, doc), key) in resources.iter().zip(want) {
            // A registry accepts a resource only while it holds its parent:
            // the Node for a Device, the Device for all others (IS-04 v1.3,
            // Referential Integrity).
            let orphan = match kind {
                Kind::Node => false,
                Kind::Device => !holds(now, Kind::Node),
                _ => !holds(now, Kind::Device),
            };
            if orphan || self.refuses(key) || now.contains(key) {
                continue;
            }
            match self.post(t, *kind, doc) {
                Ok(code) => {
                    if code == 201 && matches!(kind, Kind::Node | Kind::Device) {
                        // The registry did not hold it, so nothing under it
                        // either, and refused that for want of it.
                        let stays = |k: Kind| k == Kind::Node || k == *kind;
                        now.retain(|h| stays(h.0));
                        self.refused.retain(|(r, _)| stays(r.0));
                        // Not for a Device: a registry of its own answers
                        // that 201 in the course of a registration.
                        if *kind == Kind::Node {
                            self.forget_others();
                        }
                    }
                    match now.iter_mut().find(|h| h.1 == key.1) {
                        Some(h) => *h = key.clone(),
                        None => now.push(key.clone()),
                    }
                    self.progress();
                }
                Err(Error::Refused(why)) => self.refused.push((key.clone(), Some(why))),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// Clears the versions, so that every resource is posted again.
fn forget<'a>(held: impl IntoIterator<Item = &'a mut Held>) {
    held.into_iter().for_each(|h| h.2.clear());
}

fn holds(held: &[Held], kind: Kind) -> bool {
    held.iter().any(|(k, _, _)| *k == kind)
}

fn status(sent: Result<u16, String>) -> Result<u16, Error> {
    match sent {
        Ok(code) if code < 500 => Ok(code),
        Ok(code) => Err(Error::Unreachable(format!("HTTP {code}"))),
        Err(e) => Err(Error::Unreachable(e)),
    }
}

fn post(t: &mut impl Transport, kind: Kind, doc: &Value) -> Result<u16, Error> {
    let body = json!({"type": kind.name(), "data": doc});
    match status(t.send("POST", &format!("{}/resource", base()), Some(&body)))? {
        code @ (200 | 201) => Ok(code),
        code => Err(refusal(
            code,
            kind,
            format!("{} {}", kind.name(), doc["id"]),
        )),
    }
}

/// Whether the registry still holds the Node `node`: 200 it does, 404 it
/// does not. Any other 4xx but a conflict is asked again, as a heartbeat
/// carries no document that could change.
fn beat(t: &mut impl Transport, node: &str) -> Result<bool, Error> {
    let path = format!("{}/health/nodes/{node}", base());
    match status(t.send("POST", &path, None))? {
        200 => Ok(true),
        404 => Ok(false),
        code => Err(match refusal(code, Kind::Node, "heartbeat".into()) {
            Error::Refused(why) => Error::Denied(why),
            e => e,
        }),
    }
}

/// Removes a resource; one the registry no longer holds is gone already.
pub fn delete(t: &mut impl Transport, kind: Kind, id: &str) -> Result<(), Error> {
    let path = format!("{}/resource/{}/{id}", base(), kind.plural());
    match status(t.send("DELETE", &path, None))? {
        204 | 404 => Ok(()),
        code => Err(refusal(code, kind, format!("DELETE {}", kind.plural()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

    /// A registry in memory, which records each request.
    #[derive(Default)]
    struct Fake {
        held: BTreeMap<String, Value>,
        log: Vec<String>,
        down: bool,
        /// Answers every request with this status.
        refuse: Option<u16>,
        /// Answers a request with a status by its method and the id it
        /// names, 0 for no answer.
        answers: Vec<(&'static str, &'static str, u16)>,
        /// How many POSTs and DELETEs of resources it still takes, and the
        /// status it answers after that, 0 for no answer.
        room: Option<(usize, u16)>,
    }

    /// `code`, or no answer for 0.
    fn answer(code: u16) -> Result<u16, String> {
        match code {
            0 => Err("timed out".into()),
            code => Ok(code),
        }
    }

    impl Transport for Fake {
        fn send(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<u16, String> {
            if self.down {
                return Err("refused".into());
            }
            let path = path.strip_prefix("/x-nmos/registration/v1.3/").unwrap();
            self.log.push(format!("{method} {path}"));
            if let Some(code) = self.refuse {
                return Ok(code);
            }
            let last = path.rsplit('/').next().unwrap().to_owned();
            let id = body.map_or(last.as_str(), |b| b["data"]["id"].as_str().unwrap());
            let request = match path.starts_with("health") {
                true => "BEAT",
                false => method,
            };
            if let Some((_, _, code)) = (self.answers.iter()).find(|a| (a.0, a.1) == (request, id))
            {
                return answer(*code);
            }
            if let (Some((room, code)), true) = (&mut self.room, path.starts_with("resource")) {
                if *room == 0 {
                    return answer(*code);
                }
                *room -= 1;
            }
            Ok(match (method, path) {
                ("POST", "resource") => {
                    let data = &body.unwrap()["data"];
                    let id = data["id"].as_str().unwrap().to_owned();
                    match self.held.insert(id, data.clone()) {
                        Some(_) => 200,
                        None => 201,
                    }
                }
                ("POST", _) => self.held.get(&last).map_or(404, |_| 200),
                ("DELETE", _) => self.held.remove(&last).map_or(404, |_| 204),
                _ => 405,
            })
        }
    }

    fn resources(version: &str, senders: &[&str]) -> Vec<(Kind, Value)> {
        let mut all = vec![
            (Kind::Node, json!({"id": "n", "version": version})),
            (Kind::Device, json!({"id": "d", "version": version})),
        ];
        for s in senders {
            all.push((Kind::Sender, json!({"id": s, "version": "1:0"})));
        }
        all
    }

    #[test]
    fn a_fresh_log_registers_in_full_and_then_heartbeats() {
        let mut fake = Fake::default();
        let mut r = Registration::default();
        let all = resources("1:0", &["s"]);
        let held = r.step(&mut [&mut fake], &all, None).unwrap().unwrap();
        assert_eq!(held.len(), 3);
        assert_eq!(fake.log, ["POST resource"; 3]);
        fake.log.clear();
        assert_eq!(r.step(&mut [&mut fake], &all, None), Ok(None));
        assert_eq!(fake.log, ["POST health/nodes/n"]);
    }

    // A registry that does not answer for a while leaves the
    // registration as it was: the next step heartbeats, and nothing is
    // deleted and registered again.
    #[test]
    fn an_unreachable_registry_keeps_the_registration_and_heartbeats_next() {
        let mut fake = Fake::default();
        let mut r = Registration::default();
        let all = resources("1:0", &["s"]);
        r.step(&mut [&mut fake], &all, None).unwrap();
        fake.down = true;
        assert!(matches!(
            r.step(&mut [&mut fake], &all, None),
            Err(Error::Unreachable(_))
        ));
        fake.down = false;
        fake.log.clear();
        assert_eq!(r.step(&mut [&mut fake], &all, None), Ok(None));
        assert_eq!(fake.log, ["POST health/nodes/n"]);
    }

    // A Node the registry holds from before a fresh log is deleted, so
    // nothing an earlier registration left stays.
    #[test]
    fn a_fresh_log_meeting_a_held_node_deletes_it_first() {
        let mut fake = Fake::default();
        fake.held.insert("n".into(), json!({}));
        fake.held.insert("stale".into(), json!({}));
        let mut r = Registration::default();
        r.step(&mut [&mut fake], &resources("1:0", &[]), None)
            .unwrap();
        assert_eq!(
            fake.log,
            [
                "POST resource",
                "DELETE resource/nodes/n",
                "POST resource",
                "POST resource"
            ]
        );
    }

    // A takeover continues what the log holds: it heartbeats first,
    // deletes what the model lacks and posts every resource again.
    #[test]
    fn a_takeover_continues_the_registration_the_log_holds() {
        let mut fake = Fake::default();
        let mut first = Registration::default();
        let held = first.step(&mut [&mut fake], &resources("1:0", &["a", "b"]), None);
        let held = held.unwrap().unwrap();
        fake.log.clear();
        let mut next = Registration::default();
        let now = resources("2:0", &["a"]);
        let recorded = next
            .step(&mut [&mut fake], &now, Some(&held))
            .unwrap()
            .unwrap();
        assert_eq!(
            fake.log,
            [
                "POST health/nodes/n",
                "DELETE resource/senders/b",
                "POST resource",
                "POST resource",
                "POST resource"
            ]
        );
        assert_eq!(recorded.len(), 3);
        assert!(!fake.held.contains_key("b"));
        // The Node was collected meanwhile: everything again.
        fake.held.clear();
        fake.log.clear();
        let mut late = Registration::default();
        late.step(&mut [&mut fake], &now, Some(&recorded)).unwrap();
        assert_eq!(fake.log[0], "POST health/nodes/n");
        assert_eq!(fake.log.len(), 4);
        // A child lost under a live Node, its POST in flight when the
        // registrar changed, is posted again at the takeover.
        fake.held.remove("a");
        let mut again = Registration::default();
        again.step(&mut [&mut fake], &now, Some(&recorded)).unwrap();
        assert!(fake.held.contains_key("a"));
    }

    #[test]
    fn a_registry_that_forgot_the_node_gets_everything_again() {
        let mut fake = Fake::default();
        let mut r = Registration::default();
        let all = resources("1:0", &["s"]);
        r.step(&mut [&mut fake], &all, None).unwrap();
        fake.held.clear();
        fake.log.clear();
        assert!(r.step(&mut [&mut fake], &all, None).unwrap().is_some());
        assert_eq!(fake.log.len(), 4);
        assert_eq!(fake.held.len(), 3);
    }

    #[test]
    fn an_unreachable_registry_is_reported_and_the_next_step_starts_over() {
        let mut fake = Fake {
            down: true,
            ..Fake::default()
        };
        let mut r = Registration::default();
        let all = resources("1:0", &[]);
        let err = r.step(&mut [&mut fake], &all, None).unwrap_err();
        assert!(matches!(err, Error::Unreachable(_)));
        fake.down = false;
        assert!(r.step(&mut [&mut fake], &all, None).unwrap().is_some());
    }

    /// Sends through to a registry, then loses the lease.
    struct Lose<'a>(&'a mut Fake, &'a Cell<bool>);

    impl Transport for Lose<'_> {
        fn send(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<u16, String> {
            let sent = self.0.send(method, path, body);
            self.1.set(false);
            sent
        }
    }

    // A registrar deposed while its Node POST is answered 200 does not
    // delete the Node its successor may already have registered.
    #[test]
    fn a_registrar_that_loses_its_lease_mid_step_sends_nothing_more() {
        let mut fake = Fake::default();
        fake.held.insert("n".into(), json!({}));
        let lease = Cell::new(true);
        let holds = || lease.get();
        let mut fenced = [Fenced {
            inner: Lose(&mut fake, &lease),
            holds,
        }];
        let all = resources("1:0", &[]);
        let err = Registration::default().step(&mut fenced, &all, None);
        assert!(matches!(err, Err(Error::Unreachable(_))));
        assert_eq!(fake.log, ["POST resource"]);
        assert!(fake.held.contains_key("n"));
    }

    /// One registry behind two addresses, either of which may be down.
    struct Via<'a> {
        fake: &'a RefCell<Fake>,
        down: bool,
    }

    impl Transport for Via<'_> {
        fn send(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<u16, String> {
            if self.down {
                return Err("refused".into());
            }
            self.fake.borrow_mut().send(method, path, body)
        }
    }

    // After a failover the first request is a heartbeat: a registry
    // sharing the first one's records continues, with nothing deleted.
    #[test]
    fn a_failover_to_a_shared_registry_heartbeats_and_continues() {
        let fake = RefCell::new(Fake::default());
        let mut regs = [
            Via {
                fake: &fake,
                down: false,
            },
            Via {
                fake: &fake,
                down: false,
            },
        ];
        let mut r = Registration::default();
        let all = resources("1:0", &["s"]);
        r.step(&mut regs, &all, None).unwrap();
        regs[0].down = true;
        assert!(matches!(
            r.step(&mut regs, &all, None),
            Err(Error::Unreachable(_))
        ));
        fake.borrow_mut().log.clear();
        assert!(r.step(&mut regs, &all, None).unwrap().is_some());
        assert_eq!(
            fake.borrow().log,
            [
                "POST health/nodes/n",
                "POST resource",
                "POST resource",
                "POST resource"
            ]
        );
        fake.borrow_mut().log.clear();
        // The first coming back changes nothing: the second stays in use.
        regs[0].down = false;
        assert_eq!(r.step(&mut regs, &all, None), Ok(None));
        assert_eq!((r.current(), fake.borrow().log.len()), (1, 1));
    }

    #[test]
    fn a_takeover_keeps_the_log_through_a_failed_first_heartbeat() {
        let mut regs = [Fake::default(), Fake::default()];
        let held = Registration::default()
            .step(&mut [&mut regs[1]], &resources("1:0", &["old"]), None)
            .unwrap()
            .unwrap();
        regs[1].log.clear();
        regs[0].down = true;
        let mut next = Registration::default();
        let now = resources("2:0", &["new"]);
        assert!(matches!(
            next.step(&mut regs, &now, Some(&held)),
            Err(Error::Unreachable(_))
        ));
        for _ in 0..3 {
            next.step(&mut regs, &now, Some(&held)).unwrap();
        }
        let expected = now
            .into_iter()
            .map(|(_, doc)| (doc["id"].as_str().unwrap().to_owned(), doc))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(regs[1].held, expected);
        assert_eq!(
            regs[1].log,
            [
                "POST health/nodes/n",
                "DELETE resource/senders/old",
                "POST resource",
                "POST resource",
                "POST resource",
                "POST health/nodes/n",
                "POST health/nodes/n",
            ]
        );
    }

    #[test]
    fn a_retried_takeover_reposts_even_when_the_log_matches() {
        let mut registry = Fake::default();
        let now = resources("1:0", &["s"]);
        let held = Registration::default()
            .step(&mut [&mut registry], &now, None)
            .unwrap()
            .unwrap();
        registry.held.remove("s");
        registry.down = true;
        let mut next = Registration::default();
        assert!(next.step(&mut [&mut registry], &now, Some(&held)).is_err());
        registry.down = false;
        next.step(&mut [&mut registry], &now, Some(&held)).unwrap();
        assert!(registry.held.contains_key("s"));
    }

    // A registry's name can stand for several addresses, one of them down.
    #[test]
    fn an_address_that_refuses_leaves_the_next_to_connect() {
        let bind = || std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (gone, up) = (bind(), bind());
        let to = [gone.local_addr().unwrap(), up.local_addr().unwrap()];
        drop(gone);
        let mut used = None;
        let s = connect(to.to_vec(), &mut used).unwrap();
        assert_eq!((s.peer_addr().unwrap(), used), (to[1], Some(to[1])));
        assert!(connect(to[..1].to_vec(), &mut used).is_err());
        assert_eq!(connect(vec![], &mut used).unwrap_err(), "no address");
    }

    // An address that never answers would take its wait from every request
    // of a registration, which then outlasts the Node's expiry.
    #[test]
    fn the_address_that_accepted_is_tried_first() {
        let bind = || std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let up = [bind(), bind()];
        let to = up.each_ref().map(|l| l.local_addr().unwrap());
        let mut used = Some(to[1]);
        let s = connect(to.to_vec(), &mut used).unwrap();
        assert_eq!(s.peer_addr().unwrap(), to[1]);
    }

    #[test]
    fn unrelated_dns_changes_preserve_pending_failover() {
        let urls = Http::parse("http://a:80,http://b:80,http://c:80").unwrap();
        let mut r = Registration::default();
        let mut regs = [Fake::default(), Fake::default(), Fake::default()];
        regs[0].down = true;
        let docs = resources("1:0", &[]);
        assert!(r.step(&mut regs[..2], &docs, None).is_err());
        r.refresh(&urls[..2], &urls);
        r.step(&mut regs, &docs, None).unwrap();
        assert!(regs[1].held.contains_key("n"));
    }

    #[test]
    fn a_returning_registry_with_an_expired_node_needs_no_deletes() {
        let a = Http::parse("http://a:80").unwrap();
        let mut r = Registration::default();
        r.step(&mut [Fake::default()], &resources("1:0", &["old"]), None)
            .unwrap();
        r.refresh(&a, &[]);
        r.refresh(&[], &a);
        let mut empty = Fake::default();
        r.step(&mut [&mut empty], &resources("2:0", &["new"]), None)
            .unwrap();
        assert_eq!(empty.log[0], "POST health/nodes/n");
        assert!(!empty.log.iter().any(|entry| entry.starts_with("DELETE")));
        assert!(empty.held.contains_key("new"));
    }

    #[test]
    fn sustained_dns_churn_evicts_the_oldest_history() {
        let mut r = Registration::default();
        let mut urls = Vec::new();
        let docs = resources("1:0", &["s"]);
        for i in 0..4097 {
            let next = vec![Http::new(format!("r{i}:80"))];
            r.refresh(&urls, &next);
            r.step(&mut [Fake::default()], &docs, None).unwrap();
            urls = next;
        }
        assert_eq!(r.withdrawn.len(), 64);
        assert_eq!(r.withdrawn.front().unwrap().1.addr, "r4032:80");
        let later = Instant::now() + Duration::from_secs(600);
        r.refresh_at(&urls, &[], later);
        assert_eq!(r.withdrawn.len(), 1);
        assert_eq!(r.withdrawn.front().unwrap().1.addr, "r4096:80");
    }

    #[test]
    fn a_registry_returning_to_dns_still_knows_its_old_children() {
        let a = Http::parse("http://a:80").unwrap();
        let b = Http::parse("http://b:80").unwrap();
        let (mut first, mut second) = (Fake::default(), Fake::default());
        let mut r = Registration::default();
        r.step(&mut [&mut first], &resources("1:0", &["old"]), None)
            .unwrap();
        assert!(r.holds_node());
        let now = Instant::now();
        r.refresh_at(&a, &b, now);
        assert!(!r.holds_node(), "the registry in use has not answered yet");
        let new = resources("2:0", &["new"]);
        r.step(&mut [&mut second], &new, None).unwrap();
        r.refresh_at(&b, &a, now + Duration::from_secs(61));
        first.log.clear();
        r.step(&mut [&mut first], &new, None).unwrap();
        assert_eq!(first.log[0], "POST health/nodes/n");
        assert_eq!(first.held, second.held);
    }

    #[test]
    fn failback_repairs_a_live_node_before_expiry() {
        let mut regs = [Fake::default(), Fake::default()];
        let mut r = Registration::default();
        let old = resources("1:0", &["old"]);
        let new = resources("2:0", &["new"]);
        r.step(&mut regs, &old, None).unwrap();
        regs[0].down = true;
        assert!(r.step(&mut regs, &new, None).is_err());
        r.step(&mut regs, &new, None).unwrap();
        regs[1].down = true;
        regs[0].down = false;
        assert!(r.step(&mut regs, &new, None).is_err());
        regs[0].log.clear();
        r.step(&mut regs, &new, None).unwrap();
        assert_eq!(regs[0].held, regs[1].held);
        assert_eq!(
            regs[0].log,
            [
                "POST health/nodes/n",
                "DELETE resource/senders/old",
                "POST resource",
                "POST resource",
                "POST resource"
            ]
        );
    }

    // An independent registry answers the heartbeat 404 and gets every
    // resource, without a DELETE.
    #[test]
    fn a_failover_to_an_independent_registry_registers_there() {
        let mut regs = [Fake::default(), Fake::default()];
        let mut r = Registration::default();
        let all = resources("1:0", &["s"]);
        r.step(&mut regs, &all, None).unwrap();
        regs[0].down = true;
        assert!(r.step(&mut regs, &all, None).is_err());
        assert!(r.step(&mut regs, &all, None).unwrap().is_some());
        let sent = [
            "POST health/nodes/n",
            "POST resource",
            "POST resource",
            "POST resource",
        ];
        assert_eq!(regs[1].log, sent);
        assert_eq!(regs[1].held.len(), 3);
    }

    // Refused documents are not sent again until they change.
    #[test]
    fn refused_documents_are_held_until_they_change() {
        let mut fake = Fake::default();
        let mut r = Registration::default();
        let all = resources("1:0", &["s"]);
        fake.refuse = Some(400);
        assert!(matches!(
            r.step(&mut [&mut fake], &all, None),
            Err(Error::Refused(_))
        ));
        assert_eq!(r.posted(), (0, 1));
        fake.refuse = None;
        fake.log.clear();
        assert_eq!(r.step(&mut [&mut fake], &all, None), Ok(None));
        assert_eq!(r.posted(), (0, 0), "nothing sent");
        assert!(fake.log.is_empty(), "{:?}", fake.log);
        let changed = resources("2:0", &["s"]);
        assert!(r.step(&mut [&mut fake], &changed, None).unwrap().is_some());
    }

    /// `resources` with the document of `id` at `version`.
    fn at(mut all: Vec<(Kind, Value)>, id: &str, version: &str) -> Vec<(Kind, Value)> {
        let (_, doc) = all.iter_mut().find(|(_, d)| d["id"] == id).unwrap();
        doc["version"] = json!(version);
        all
    }

    // A registry drops a Node without heartbeats, so one refused change
    // must stop neither them nor the changes of other resources.
    #[test]
    fn a_refused_change_stops_neither_heartbeats_nor_other_changes() {
        for id in ["n", "d", "s"] {
            let mut fake = Fake::default();
            let mut r = Registration::default();
            let old = resources("1:0", &["s"]);
            r.step(&mut [&mut fake], &old, None).unwrap();
            fake.answers = vec![("POST", id, 400)];
            let new = at(old.clone(), id, "2:0");
            let refused = r.step(&mut [&mut fake], &new, None).unwrap_err();
            assert!(matches!(&refused, Error::Refused(w) if w.contains(id)));
            fake.answers.clear();
            for _ in 0..3 {
                fake.log.clear();
                assert_eq!(r.step(&mut [&mut fake], &new, None), Ok(None));
                assert_eq!(fake.log, ["POST health/nodes/n"], "{id}");
            }
            let mut more = new.clone();
            more.push((Kind::Sender, json!({"id": "t", "version": "3:0"})));
            fake.log.clear();
            assert!(r.step(&mut [&mut fake], &more, None).unwrap().is_some());
            assert_eq!(fake.log, ["POST health/nodes/n", "POST resource"], "{id}");
            assert!(fake.held.contains_key("t"));
            assert_eq!(fake.held[id]["version"], "1:0");
            let fixed = at(more, id, "4:0");
            assert!(r.step(&mut [&mut fake], &fixed, None).unwrap().is_some());
            assert_eq!(fake.held[id]["version"], "4:0");
        }
    }

    // Each refused resource is named once, and the rest is registered.
    #[test]
    fn a_refused_child_does_not_block_its_siblings() {
        let mut fake = Fake {
            answers: vec![("POST", "a", 400), ("POST", "b", 422)],
            ..Fake::default()
        };
        let mut r = Registration::default();
        let all = resources("1:0", &["a", "b", "c"]);
        let refused = r.step(&mut [&mut fake], &all, None).unwrap_err();
        let why = r#"sender "a": HTTP 400; sender "b": HTTP 422"#;
        assert_eq!(refused, Error::Refused(why.into()));
        let ids = |held: &[Held]| held.iter().map(|h| h.1.clone()).collect::<Vec<_>>();
        assert_eq!(fake.held.keys().collect::<Vec<_>>(), ["c", "d", "n"]);
        assert_eq!(ids(r.registered().unwrap()), ["n", "d", "c"]);
        assert!(r.holds_node(), "a refused child leaves the Node registered");
        assert_eq!(r.posted(), (3, 2));
        fake.log.clear();
        // The step that was refused two registered the others, which the
        // next one says.
        let said = r.step(&mut [&mut fake], &all, None).unwrap().unwrap();
        assert_eq!(ids(&said), ["n", "d", "c"]);
        assert_eq!(fake.log, ["POST health/nodes/n"]);
        assert_eq!(r.step(&mut [&mut fake], &all, None), Ok(None));
    }

    // A registry takes a child only while it holds the parent, so without
    // a Device its children are not sent, and follow once it is taken.
    #[test]
    fn a_device_never_registered_holds_back_its_children() {
        let mut fake = Fake {
            answers: vec![("POST", "d", 400)],
            ..Fake::default()
        };
        let mut r = Registration::default();
        let all = resources("1:0", &["s"]);
        assert!(r.step(&mut [&mut fake], &all, None).is_err());
        assert_eq!(fake.log, ["POST resource"; 2]);
        fake.log.clear();
        let said = r.step(&mut [&mut fake], &all, None).unwrap().unwrap();
        assert_eq!(said, [key(Kind::Node, &all[0].1)]);
        assert_eq!(fake.log, ["POST health/nodes/n"]);
        fake.answers.clear();
        let changed = at(all, "d", "2:0");
        r.step(&mut [&mut fake], &changed, None).unwrap();
        assert_eq!(fake.held.len(), 3);
    }

    // Once the registry dropped the Node, a refused Node document is
    // offered once more and then nothing is sent until it changes.
    #[test]
    fn a_refused_node_the_registry_forgot_is_offered_once() {
        let mut fake = Fake::default();
        let mut r = Registration::default();
        let old = resources("1:0", &["s"]);
        r.step(&mut [&mut fake], &old, None).unwrap();
        fake.answers = vec![("POST", "n", 400)];
        let new = at(old, "n", "2:0");
        assert!(r.step(&mut [&mut fake], &new, None).is_err());
        fake.held.clear();
        fake.log.clear();
        assert!(r.step(&mut [&mut fake], &new, None).is_err());
        assert_eq!(fake.log, ["POST health/nodes/n", "POST resource"]);
        assert_eq!(r.step(&mut [&mut fake], &new, None), Ok(None));
        assert_eq!(fake.log.len(), 2);
    }

    // A Node that expires between the heartbeat and a POST has its
    // children refused for want of it: they come back with the Node.
    #[test]
    fn a_registry_that_forgot_the_node_is_offered_refused_children_again() {
        let mut fake = Fake::default();
        let mut r = Registration::default();
        let old = resources("1:0", &["s"]);
        r.step(&mut [&mut fake], &old, None).unwrap();
        fake.answers = vec![("POST", "d", 400), ("POST", "s", 400)];
        let new = at(at(old, "d", "2:0"), "s", "2:0");
        assert!(r.step(&mut [&mut fake], &new, None).is_err());
        fake.answers.clear();
        fake.held.clear();
        r.step(&mut [&mut fake], &new, None).unwrap();
        assert_eq!(fake.held.len(), 3);
    }

    // A Node whose first answer was lost is alive although nothing is
    // recorded: a refusal of its document must not end its heartbeats.
    #[test]
    fn a_node_alive_at_an_unknown_version_keeps_its_heartbeats() {
        let mut fake = Fake::default();
        fake.held.insert("n".into(), json!({}));
        fake.answers = vec![("POST", "n", 400)];
        let all = resources("1:0", &[]);
        let mut r = Registration::default();
        // A successor that finds the registration begun, nothing more.
        assert!(r.step(&mut [&mut fake], &all, Some(&[])).is_err());
        fake.log.clear();
        r.step(&mut [&mut fake], &all, Some(&[])).unwrap();
        assert_eq!(fake.log, ["POST health/nodes/n"]);
    }

    // A timeout or a rate limit says nothing about the document: the same
    // request goes out again at the next step.
    #[test]
    fn a_busy_registry_is_asked_again() {
        for code in [408, 429] {
            for (method, id) in [("BEAT", "n"), ("POST", "s"), ("DELETE", "gone")] {
                let mut fake = Fake::default();
                let mut r = Registration::default();
                let old = resources("1:0", &["s", "gone"]);
                r.step(&mut [&mut fake], &old, None).unwrap();
                fake.answers = vec![(method, id, code)];
                let new = at(resources("1:0", &["s"]), "s", "2:0");
                for _ in 0..3 {
                    let busy = r.step(&mut [&mut fake], &new, None);
                    assert!(matches!(busy, Err(Error::Denied(_))), "{method} {busy:?}");
                }
                fake.answers.clear();
                r.step(&mut [&mut fake], &new, None).unwrap();
                assert_eq!(fake.held["s"]["version"], "2:0", "{method} {code}");
                assert!(!fake.held.contains_key("gone"), "{method} {code}");
            }
            let mut fake = Fake {
                answers: vec![("POST", "n", code)],
                ..Fake::default()
            };
            let mut r = Registration::default();
            let all = resources("1:0", &["s"]);
            assert!(r.step(&mut [&mut fake], &all, None).is_err());
            fake.answers.clear();
            r.step(&mut [&mut fake], &all, None).unwrap();
            assert_eq!(fake.held.len(), 3, "{code}");
        }
    }

    // A heartbeat carries no document that could change, so any refusal
    // of one is asked again.
    #[test]
    fn a_refused_heartbeat_is_asked_again() {
        let mut fake = Fake::default();
        let mut r = Registration::default();
        let all = resources("1:0", &["s"]);
        r.step(&mut [&mut fake], &all, None).unwrap();
        fake.answers = vec![("BEAT", "n", 400)];
        assert!(r.step(&mut [&mut fake], &all, None).is_err());
        fake.answers.clear();
        fake.log.clear();
        assert_eq!(r.step(&mut [&mut fake], &all, None), Ok(None));
        assert_eq!(fake.log, ["POST health/nodes/n"]);
    }

    /// The Node, the Device and eight Senders.
    fn ten() -> Vec<(Kind, Value)> {
        resources("1:0", &["a", "b", "c", "e", "f", "g", "h", "i"])
    }

    // A registry that takes one to three resources a step gets all of them
    // in turn, not the same ones for ever, from every way a registration
    // starts. Every step keeps the Node alive and is stopped once.
    #[test]
    fn a_rate_limit_below_the_resources_still_registers_all() {
        let all = ten();
        let new: Vec<_> = (all.iter().cloned())
            .map(|(k, mut doc)| {
                doc["version"] = json!("2:0");
                (k, doc)
            })
            .collect();
        for start in ["fresh", "restart", "expired", "takeover", "empty", "shared"] {
            for (limit, code) in [1, 2, 3].map(|l| [(l, 429), (l, 503), (l, 0)]).concat() {
                let what = format!("{start}, {limit} a step, then {code}");
                let mut first = Fake::default();
                let mut r = Registration::default();
                let held = match start {
                    "fresh" => None,
                    _ => r.step(&mut [&mut first], &all, None).unwrap(),
                };
                match start {
                    "expired" | "takeover" => r = Registration::default(),
                    "empty" | "shared" => r.refresh(
                        &Http::parse("http://a").unwrap(),
                        &Http::parse("http://b").unwrap(),
                    ),
                    _ => {}
                }
                if ["restart", "expired", "empty"].contains(&start) {
                    first.held.clear();
                }
                let mut steps = 0;
                let mut posts = 0;
                loop {
                    first.log.clear();
                    first.room = Some((limit, code));
                    let stepped = r.step(&mut [&mut first], &new, held.as_deref());
                    steps += 1;
                    let beats = first.log.iter().filter(|l| l.contains("health")).count();
                    if (start, steps) != ("fresh", 1) {
                        assert_eq!(first.log[0], "POST health/nodes/n", "{what}");
                        assert_eq!(beats, 1, "{what}");
                    }
                    posts += first.log.len() - beats;
                    if stepped.is_ok() {
                        break;
                    }
                    assert!(steps < 10usize.div_ceil(limit), "{what}: {:?}", first.held);
                }
                // Each resource once, and the one each step was stopped at.
                assert_eq!(posts, 10 + steps - 1, "{what}");
                assert!(first.held.values().all(|d| d["version"] == "2:0"), "{what}");
                assert_eq!(first.held.len(), 10, "{what}");
            }
        }
    }

    // A registry that lost everything and then fails one request of the
    // registration is given the rest, whichever request it was.
    #[test]
    fn one_failure_of_a_registration_is_made_up_for() {
        let all = ten();
        for code in [0, 408, 429, 500, 503] {
            for id in ["n", "d", "a", "i"] {
                let mut fake = Fake::default();
                let mut r = Registration::default();
                r.step(&mut [&mut fake], &all, None).unwrap();
                fake.held.clear();
                fake.answers = vec![("POST", id, code)];
                assert!(r.step(&mut [&mut fake], &all, None).is_err());
                fake.answers.clear();
                r.step(&mut [&mut fake], &all, None).unwrap();
                assert_eq!(fake.held.len(), 10, "{code} to {id}");
            }
        }
    }

    // Two registries that each fail part way are left in turn, and each
    // goes on where it stopped, sharing their records or not.
    #[test]
    fn registries_failing_in_turn_are_each_continued() {
        let all = ten();
        let mut own = [Fake::default(), Fake::default()];
        let mut r = Registration::default();
        let mut steps = 0;
        while {
            own.iter_mut().for_each(|f| f.room = Some((2, 503)));
            r.step(&mut own, &all, None).is_err()
        } {
            steps += 1;
            assert!(steps < 10, "{:?}", own.map(|f| f.held));
        }
        assert_eq!(own[r.current()].held.len(), 10);

        // The first held everything when it was left, and lost it with the
        // records it shares: the 404 at the second says so.
        let shared = RefCell::new(Fake::default());
        let mut regs = [false, false].map(|down| Via {
            fake: &shared,
            down,
        });
        let mut r = Registration::default();
        r.step(&mut regs, &all, None).unwrap();
        regs[0].down = true;
        assert!(r.step(&mut regs, &all, None).is_err());
        regs[0].down = false;
        shared.borrow_mut().held.clear();
        let mut steps = 0;
        while {
            shared.borrow_mut().room = Some((2, 503));
            r.step(&mut regs, &all, None).is_err()
        } {
            steps += 1;
            assert!(steps < 10, "{:?}", shared.borrow().held);
        }
        assert_eq!(shared.borrow().held.len(), 10);
    }

    // A registry that failed its first heartbeat took nothing, so what the
    // one before it holds is not recorded as its own.
    #[test]
    fn a_registry_never_reached_is_sent_everything() {
        let mut regs = [Fake::default(), Fake::default()];
        let mut r = Registration::default();
        let all = resources("1:0", &["s"]);
        r.step(&mut regs, &all, None).unwrap();
        regs[1].held.insert("n".into(), json!({}));
        regs.iter_mut().for_each(|f| f.down = true);
        for _ in 0..3 {
            assert!(r.step(&mut regs, &all, None).is_err());
        }
        regs[1].down = false;
        r.step(&mut regs, &all, None).unwrap();
        assert_eq!(regs[1].held.len(), 3);
    }

    // What a registry took counts there until a registration completes at
    // another one, which may have changed the records they share.
    #[test]
    fn a_registration_completed_elsewhere_is_repeated_on_return() {
        for dns in [false, true] {
            let fake = RefCell::new(Fake::default());
            let via = |down| Via { fake: &fake, down };
            let a = Http::parse("http://a").unwrap();
            let b = Http::parse("http://b").unwrap();
            let with = resources("1:0", &["s"]);
            let mut r = Registration::default();
            r.step(&mut [via(false), via(false)], &with, None).unwrap();
            if dns {
                r.refresh(&a, &b);
            } else {
                assert!(r.step(&mut [via(true), via(false)], &with, None).is_err());
            }
            let without = resources("1:0", &[]);
            r.step(&mut [via(false), via(false)], &without, None)
                .unwrap();
            assert!(!fake.borrow().held.contains_key("s"));
            if dns {
                r.refresh(&b, &a);
            } else {
                assert!(r.step(&mut [via(false), via(true)], &with, None).is_err());
            }
            r.step(&mut [via(false), via(false)], &with, None).unwrap();
            assert!(fake.borrow().held.contains_key("s"), "by DNS: {dns}");
        }
    }

    // A 409 to another resource than the Node holds back that one alone.
    #[test]
    fn a_conflict_on_one_child_does_not_block_the_others() {
        let mut fake = Fake::default();
        let mut r = Registration::default();
        r.step(&mut [&mut fake], &resources("1:0", &["old"]), None)
            .unwrap();
        fake.answers = vec![("POST", "a", 409), ("DELETE", "old", 409)];
        let all = resources("1:0", &["a", "b"]);
        let refused = r.step(&mut [&mut fake], &all, None);
        assert!(matches!(refused, Err(Error::Refused(_))), "{refused:?}");
        assert!(fake.held.contains_key("b"));
        fake.log.clear();
        r.step(&mut [&mut fake], &all, None).unwrap();
        assert_eq!(fake.log, ["POST health/nodes/n"]);
    }

    // A parent answered 201 was not held, so nothing under it is either:
    // the children go out again, those refused for want of it included.
    #[test]
    fn a_parent_the_registry_lacked_brings_its_children_back() {
        for parent in ["n", "d"] {
            let mut fake = Fake::default();
            let mut r = Registration::default();
            let old = resources("1:0", &["a", "b"]);
            r.step(&mut [&mut fake], &old, None).unwrap();
            fake.held.retain(|id, _| parent == "d" && id == "n");
            fake.answers = vec![("BEAT", "n", 200), ("POST", "a", 400)];
            let new = at(old, "a", "2:0");
            assert!(r.step(&mut [&mut fake], &new, None).is_err());
            fake.answers.pop();
            let new = at(new, parent, "2:0");
            r.step(&mut [&mut fake], &new, None).unwrap();
            assert_eq!(fake.held.len(), 4, "{parent}");
        }
    }

    // What was refused is forgotten once its document changed, so the list
    // does not grow with every version.
    #[test]
    fn only_the_current_refusals_are_kept() {
        let mut fake = Fake {
            answers: vec![("POST", "s", 400)],
            ..Fake::default()
        };
        let mut r = Registration::default();
        for v in ["1:0", "2:0", "3:0"] {
            let all = at(resources("1:0", &["s"]), "s", v);
            assert!(r.step(&mut [&mut fake], &all, None).is_err());
            assert_eq!(r.refused.len(), 1);
        }
    }

    // Another registry found by DNS may take what the first one refused,
    // also when it holds the Node and the Device already.
    #[test]
    fn a_registry_new_in_dns_is_offered_what_another_refused() {
        let mut fake = Fake {
            answers: vec![("POST", "s", 400)],
            ..Fake::default()
        };
        let mut r = Registration::default();
        let all = resources("1:0", &["s"]);
        assert!(r.step(&mut [&mut fake], &all, None).is_err());
        r.refresh(
            &Http::parse("http://a").unwrap(),
            &Http::parse("http://b").unwrap(),
        );
        let mut next = Fake::default();
        for parent in ["n", "d"] {
            next.held.insert(parent.into(), json!({}));
        }
        r.step(&mut [&mut next], &all, None).unwrap();
        assert_eq!(next.held.len(), 3);
    }

    // A refused DELETE is not repeated and holds nothing else back.
    #[test]
    fn a_refused_delete_is_sent_once_and_blocks_nothing() {
        let mut fake = Fake::default();
        let mut r = Registration::default();
        r.step(&mut [&mut fake], &resources("1:0", &["old"]), None)
            .unwrap();
        fake.answers = vec![("DELETE", "old", 400)];
        let new = resources("1:0", &["new"]);
        assert!(matches!(
            r.step(&mut [&mut fake], &new, None),
            Err(Error::Refused(_))
        ));
        assert!(fake.held.contains_key("new"));
        fake.log.clear();
        r.step(&mut [&mut fake], &new, None).unwrap();
        assert_eq!(fake.log, ["POST health/nodes/n"]);
    }

    // What one registry refused another may take. A takeover that ends in
    // a refusal has posted the rest and does not post it again.
    #[test]
    fn a_refusal_counts_for_one_registry_and_ends_a_takeover() {
        let mut regs = [Fake::default(), Fake::default()];
        let all = resources("1:0", &["s"]);
        let held = Registration::default()
            .step(&mut [&mut regs[0]], &all, None)
            .unwrap();
        regs[0].answers = vec![("POST", "s", 400)];
        let mut r = Registration::default();
        let new = at(all, "s", "2:0");
        assert!(matches!(
            r.step(&mut regs, &new, held.as_deref()),
            Err(Error::Refused(_))
        ));
        regs[0].log.clear();
        r.step(&mut regs, &new, held.as_deref()).unwrap();
        assert_eq!(regs[0].log, ["POST health/nodes/n"]);
        // The second registry holds the parents, so neither a 404 nor a 201
        // clears the refusal.
        for parent in ["n", "d"] {
            regs[1].held.insert(parent.into(), json!({}));
        }
        regs[0].down = true;
        assert!(r.step(&mut regs, &new, held.as_deref()).is_err());
        r.step(&mut regs, &new, held.as_deref()).unwrap();
        assert_eq!(regs[1].held["s"]["version"], "2:0");
    }

    // Access denied for a while holds nothing: once it returns, the
    // next step heartbeats and continues.
    #[test]
    fn a_denied_registry_is_asked_again() {
        let mut fake = Fake::default();
        let mut r = Registration::default();
        let all = resources("1:0", &["s"]);
        r.step(&mut [&mut fake], &all, None).unwrap();
        fake.refuse = Some(401);
        assert!(matches!(
            r.step(&mut [&mut fake], &all, None),
            Err(Error::Denied(_))
        ));
        fake.refuse = None;
        fake.log.clear();
        assert_eq!(r.step(&mut [&mut fake], &all, None), Ok(None));
        assert_eq!(fake.log, ["POST health/nodes/n"]);
    }

    // A Node registered under another API version blocks registration
    // until a heartbeat no longer answers 409, new documents or not.
    #[test]
    fn a_conflict_holds_until_a_heartbeat_resolves_it() {
        let mut fake = Fake::default();
        let mut r = Registration::default();
        r.step(&mut [&mut fake], &resources("1:0", &["s"]), None)
            .unwrap();
        fake.refuse = Some(409);
        let all = resources("2:0", &["s"]);
        assert!(matches!(
            r.step(&mut [&mut fake], &all, None),
            Err(Error::Conflict(_))
        ));
        let all = resources("3:0", &["s"]);
        fake.log.clear();
        assert!(matches!(
            r.step(&mut [&mut fake], &all, None),
            Err(Error::Conflict(_))
        ));
        assert_eq!(fake.log, ["POST health/nodes/n"]);
        fake.refuse = None;
        assert_eq!(r.step(&mut [&mut fake], &all, None), Ok(None));
        assert!(r.step(&mut [&mut fake], &all, None).unwrap().is_some());
    }

    // An empty projection sends nothing and deletes nothing.
    #[test]
    fn no_node_sends_nothing() {
        let mut fake = Fake::default();
        let mut r = Registration::default();
        assert_eq!(r.step(&mut [&mut fake], &[], None), Ok(None));
        assert_eq!(r.step(&mut [&mut fake], &[], Some(&[])), Ok(None));
        assert!(fake.log.is_empty());
    }

    /// Sends through to a registry, then loses the reply.
    struct Lost<'a>(&'a RefCell<Fake>);

    impl Transport for Lost<'_> {
        fn send(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<u16, String> {
            self.0.borrow_mut().send(method, path, body)?;
            Err("no reply".into())
        }
    }

    // A first POST whose reply was lost may have registered the Node: the
    // next registry, sharing the first one's records, is asked with a
    // heartbeat, and the Node is never deleted.
    #[test]
    fn a_lost_first_reply_never_deletes_the_node_at_the_next_registry() {
        let fake = RefCell::new(Fake::default());
        let mut r = Registration::default();
        let all = resources("1:0", &["s"]);
        let first = r.step(&mut [Lost(&fake)], &all, None);
        assert!(matches!(first, Err(Error::Unreachable(_))));
        let mut next = [Via {
            fake: &fake,
            down: false,
        }];
        assert!(r.step(&mut next, &all, None).unwrap().is_some());
        let log = fake.borrow().log.clone();
        assert_eq!(log[1], "POST health/nodes/n");
        assert!(!log.iter().any(|l| l.starts_with("DELETE")), "{log:?}");
    }

    // A change heartbeats first, so a diff is sent only to a registry
    // that still holds the Node.
    #[test]
    fn a_change_heartbeats_before_its_diff() {
        let mut fake = Fake::default();
        let mut r = Registration::default();
        r.step(&mut [&mut fake], &resources("1:0", &["s"]), None)
            .unwrap();
        fake.log.clear();
        let changed = resources("2:0", &["s"]);
        assert!(r.step(&mut [&mut fake], &changed, None).unwrap().is_some());
        assert_eq!(fake.log[0], "POST health/nodes/n");
        // A removal alone is a change too.
        let fewer = resources("2:0", &[]);
        assert!(r.step(&mut [&mut fake], &fewer, None).unwrap().is_some());
    }

    #[test]
    fn registry_urls_are_plain_http_in_priority_order() {
        let two = Http::parse("http://reg-a:8010, http://10.0.0.9:80/x-nmos").unwrap();
        assert_eq!(
            two,
            [
                Http::new("reg-a:8010".into()),
                Http::new("10.0.0.9:80".into())
            ]
        );
        for (url, addr) in [
            ("http://reg-a", "reg-a:80"),
            ("http://reg-a/x-nmos", "reg-a:80"),
            ("http://reg-a:", "reg-a:80"),
            ("http://[fd00::7]", "[fd00::7]:80"),
            ("http://[fd00::7]:8010", "[fd00::7]:8010"),
        ] {
            assert_eq!(Http::parse(url).unwrap()[0].addr, addr);
        }
        assert_eq!(Http::parse("http://"), None);
        assert_eq!(Http::parse(""), Some(vec![]));
        assert_eq!(Http::parse("https://reg:443"), None);
    }

    /// A URL of a registry whose records another URL serves too.
    struct Shared<'a> {
        db: &'a RefCell<Fake>,
        down: bool,
        /// The records are lost right after the next heartbeat.
        loses: bool,
    }

    impl Transport for Shared<'_> {
        fn send(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<u16, String> {
            if self.down {
                return Err("down".into());
            }
            let sent = self.db.borrow_mut().send(method, path, body);
            if path.contains("health") && std::mem::take(&mut self.loses) {
                self.db.borrow_mut().held.clear();
            }
            sent
        }
    }

    // Two URLs share their records, which are lost between a heartbeat and
    // the Node's POST. Its 201 tells, so what the first URL took no longer
    // counts when a later failure leads back there.
    #[test]
    fn a_node_answered_201_forgets_what_the_other_url_took() {
        let db = RefCell::new(Fake::default());
        let mut r = Registration::default();
        let all = resources("1:0", &["s"]);
        let mut urls = [(); 2].map(|()| Shared {
            db: &db,
            down: false,
            loses: false,
        });
        r.step(&mut urls, &all, None).unwrap();
        urls[0].down = true;
        assert!(r.step(&mut urls, &all, None).is_err());
        urls[0].down = false;
        urls[1].loses = true;
        db.borrow_mut().room = Some((1, 503));
        assert!(r.step(&mut urls, &all, None).is_err());
        db.borrow_mut().room = None;
        r.step(&mut urls, &all, None).unwrap();
        assert_eq!(db.borrow().held.len(), 3);
    }
}
