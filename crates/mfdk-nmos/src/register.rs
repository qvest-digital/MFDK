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
//! heartbeat; another 4xx: nothing more until the documents change
//! ```
//!
//! `held` is what the log records as registered, which a takeover
//! continues; a fresh log meeting a Node the registry holds deletes it
//! first, so nothing a predecessor left stays registered.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Http {
    pub addr: String,
}

impl Http {
    /// The registries of a comma-separated list of `http://host:port`
    /// URLs, in priority order. `None` for a URL of another scheme.
    pub fn parse(urls: &str) -> Option<Vec<Http>> {
        let urls = urls.split(',').map(str::trim).filter(|u| !u.is_empty());
        urls.map(|u| {
            let rest = u.strip_prefix("http://")?;
            let addr = rest.split('/').next()?;
            (!addr.is_empty()).then(|| Http { addr: addr.into() })
        })
        .collect()
    }
}

impl Transport for Http {
    fn send(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<u16, String> {
        let body = body.map(Value::to_string).unwrap_or_default();
        let to = self.addr.to_socket_addrs().map_err(|e| e.to_string())?;
        let to = to.into_iter().next().ok_or("no address")?;
        let mut s = TcpStream::connect_timeout(&to, TIMEOUT).map_err(|e| e.to_string())?;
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
    /// The registry refused the documents: a 4xx but those below. The
    /// same documents are not sent again.
    Refused(String),
    /// The registry denied access (401, 403): the next step asks again.
    Denied(String),
    /// The Node is registered under another API version (409): every
    /// step asks with a heartbeat until that is resolved.
    Conflict(String),
    /// No answer, or a server error: the next step heartbeats first at
    /// the next registry.
    Unreachable(String),
}

fn refusal(code: u16, what: String) -> Error {
    let why = format!("{what}: HTTP {code}");
    match code {
        401 | 403 => Error::Denied(why),
        409 => Error::Conflict(why),
        _ => Error::Refused(why),
    }
}

/// A resource registered: its type, id and version.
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
    /// Last known resources per URL, for removing stale children on return.
    previous: Vec<Vec<Held>>,
    /// A DNS withdrawal can be shorter than the life of a registered Node.
    withdrawn: std::collections::VecDeque<(Instant, Http, Vec<Held>)>,
    /// A takeover or registry switch requires a full repost after a heartbeat.
    repost: bool,
    /// The documents a registry refused, which are not sent again.
    refused: Option<Vec<Held>>,
    /// The Node is registered under another API version.
    conflict: bool,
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

    /// DNS may replace or reorder the endpoints between steps. Keep
    /// history and the pending attempt attached to their addresses.
    pub fn refresh(&mut self, old: &[Http], new: &[Http]) {
        self.refresh_at(old, new, Instant::now());
    }

    fn refresh_at(&mut self, old: &[Http], new: &[Http], now: Instant) {
        let active = old.get(self.current);
        self.previous.resize_with(old.len(), Vec::new);
        if active.is_some() && !self.repost {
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
            self.repost = self.registered.is_some();
            self.refused = None;
        }
    }

    /// One step at the registry in use of `registries`: registers
    /// `resources` in full, continues `held`, or heartbeats and updates
    /// what changed. `Ok(Some(..))` when what is registered changed. An
    /// unreachable registry moves on to the next registry, where the next
    /// step heartbeats first; as the registry may hold what was sent, no
    /// later step takes a Node it finds for a stale one. Refused documents
    /// are held until `resources` change; a conflict until a heartbeat
    /// answers otherwise.
    pub fn step<T: Transport>(
        &mut self,
        registries: &mut [T],
        resources: &[(Kind, Value)],
        held: Option<&[Held]>,
    ) -> Result<Option<Vec<Held>>, Error> {
        let want: Vec<Held> = resources.iter().map(|(k, d)| key(*k, d)).collect();
        // No Node to register: nothing is sent, nothing deleted.
        if want.first().is_none_or(|(k, _, _)| *k != Kind::Node)
            || registries.is_empty()
            || self.refused.as_ref() == Some(&want)
        {
            return Ok(None);
        }
        self.current %= registries.len();
        let t = &mut registries[self.current];
        // Until this process succeeds, the log is the only record of
        // children to remove, even if the first heartbeat fails.
        let takeover = self.registered.is_none() && held.is_some();
        let before = self.registered.as_deref().or(held).map(<[_]>::to_vec);
        let stepped = match self.conflict {
            true => beat(t, &want[0].1).map(|_| None),
            false => self.apply(t, resources, &want, held),
        };
        match &stepped {
            Err(Error::Conflict(_)) => (self.registered, self.conflict) = (before, true),
            Err(e) => {
                self.registered = Some(before.unwrap_or_default());
                match e {
                    Error::Unreachable(_) if registries.len() > 1 => {
                        if !self.repost {
                            self.previous.resize_with(registries.len(), Vec::new);
                            self.previous[self.current] =
                                self.registered.clone().unwrap_or_default();
                        }
                        self.current = (self.current + 1) % registries.len();
                        self.repost = true;
                    }
                    Error::Refused(_) => self.refused = Some(want),
                    _ => {}
                }
            }
            Ok(_) if self.conflict => self.conflict = false,
            Ok(_) => self.refused = None,
        }
        if takeover && stepped.is_err() {
            self.repost = true;
        }
        stepped
    }

    fn apply(
        &mut self,
        t: &mut impl Transport,
        resources: &[(Kind, Value)],
        want: &[Held],
        held: Option<&[Held]>,
    ) -> Result<Option<Vec<Held>>, Error> {
        let node = want
            .first()
            .map(|(_, id, _)| id.clone())
            .unwrap_or_default();
        // Every step but a fresh one heartbeats first, so a registry asked
        // after a failover is never sent a diff it may not hold.
        // A takeover posts every resource again, as a request in flight
        // when the registrar changed may have left one stale under a live
        // Node, which no heartbeat reports.
        let (had, all) = match (self.registered.take(), held) {
            (Some(had), _) => match beat(t, &node)? {
                true if self.repost => {
                    // The URLs may share a database or have independent histories.
                    let mut known = self.previous.get(self.current).cloned().unwrap_or_default();
                    for resource in had {
                        if !known.iter().any(|h| h.1 == resource.1) {
                            known.push(resource);
                        }
                    }
                    (known, true)
                }
                true if had == want => {
                    self.registered = Some(had);
                    return Ok(None);
                }
                true => (had, false),
                false => (Vec::new(), false),
            },
            (None, Some(held)) => match beat(t, &node)? {
                true => (held.to_vec(), true),
                false => (Vec::new(), true),
            },
            (None, None) => {
                let (kind, doc) = &resources[0];
                if post(t, *kind, doc)? == 200 {
                    delete(t, Kind::Node, &node)?;
                    (Vec::new(), false)
                } else {
                    (want[..1].to_vec(), false)
                }
            }
        };
        // Children go before their parents, so none is left orphaned.
        for (kind, id, _) in had
            .iter()
            .rev()
            .filter(|h| !want.iter().any(|w| w.1 == h.1))
        {
            delete(t, *kind, id)?;
        }
        for (kind, doc) in resources {
            if all || !had.contains(&key(*kind, doc)) {
                post(t, *kind, doc)?;
            }
        }
        self.repost = false;
        self.registered = Some(want.to_vec());
        Ok(Some(want.to_vec()))
    }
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
        code => Err(refusal(code, format!("{} {}", kind.name(), doc["id"]))),
    }
}

/// Whether the registry still holds the Node `node`: 200 it does, 404 it
/// does not; any other answer is a refusal.
fn beat(t: &mut impl Transport, node: &str) -> Result<bool, Error> {
    let path = format!("{}/health/nodes/{node}", base());
    match status(t.send("POST", &path, None))? {
        200 => Ok(true),
        404 => Ok(false),
        code => Err(refusal(code, "heartbeat".into())),
    }
}

/// Removes a resource; one the registry no longer holds is gone already.
pub fn delete(t: &mut impl Transport, kind: Kind, id: &str) -> Result<(), Error> {
    let path = format!("{}/resource/{}/{id}", base(), kind.plural());
    match status(t.send("DELETE", &path, None))? {
        204 | 404 => Ok(()),
        code => Err(refusal(code, format!("DELETE {}", kind.plural()))),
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
            let next = vec![Http {
                addr: format!("r{i}:80"),
            }];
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
        let now = Instant::now();
        r.refresh_at(&a, &b, now);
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
        fake.refuse = None;
        fake.log.clear();
        assert_eq!(r.step(&mut [&mut fake], &all, None), Ok(None));
        assert!(fake.log.is_empty(), "{:?}", fake.log);
        let changed = resources("2:0", &["s"]);
        assert!(r.step(&mut [&mut fake], &changed, None).unwrap().is_some());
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
    }

    #[test]
    fn registry_urls_are_plain_http_in_priority_order() {
        let two = Http::parse("http://reg-a:8010, http://10.0.0.9:80/x-nmos").unwrap();
        assert_eq!(
            two,
            [
                Http {
                    addr: "reg-a:8010".into()
                },
                Http {
                    addr: "10.0.0.9:80".into()
                }
            ]
        );
        assert_eq!(Http::parse(""), Some(vec![]));
        assert_eq!(Http::parse("https://reg:443"), None);
    }
}
