//! NMOS IS-04: the Node API every engine serves and the registration the
//! registrar keeps, the singleton or the engine that leads within its
//! lease. The witness has no NMOS role.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use mfdk_nmos::register::{self, Error, Held, Http, Registration};
use mfdk_nmos::{Ids, Instance, Kind, Receiver, Sender};
use mfdk_obs::log::{events, log};
use mfdk_replica::entry::Body;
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
/// The Node API's port when `MFDK_NMOS_LISTEN` names none.
pub const PORT: u16 = 8081;

/// The resources the Node API answers with.
pub type Served = Mutex<Vec<(Kind, Value)>>;

/// What the instance's documents and registration need from the booking.
pub struct Nmos {
    pub ids: Ids,
    pub label: String,
    pub pod_ip: String,
    pub port: u16,
    pub registries: Vec<Http>,
    pub senders: Vec<Sender>,
    pub receivers: Vec<Receiver>,
    /// When the process started, TAI ns: the version of a singleton's
    /// documents, which no log entry changes.
    pub started: u64,
    /// Set by [`Nmos::delete`]; held over each step of [`Nmos::run`], so
    /// no step runs after the Node is deleted.
    deleted: Mutex<bool>,
}

impl Nmos {
    /// The configuration from the environment, `None` with IS-04 off. A
    /// missing seed or claim, or a registry URL of another scheme than
    /// http, refuses the start.
    pub fn from_env(
        descriptor: &Value,
        var: impl Fn(&str) -> Option<String>,
        started: u64,
    ) -> Result<Option<Nmos>, Exit> {
        if descriptor["nmos"]["is04"] != true {
            return Ok(None);
        }
        let need = |name: &str| {
            var(name)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| Exit::refused(format!("NMOS is on and {name} is empty")))
        };
        let ids = Ids {
            seed: need("MFDK_NMOS_SEED")?,
            namespace: need("MFDK_NAMESPACE")?,
            claim: need("MFDK_NMOS_CLAIM")?,
        };
        let urls = var("MFDK_NMOS_REGISTRY").unwrap_or_default();
        let registries = Http::parse(&urls)
            .ok_or_else(|| Exit::refused(format!("MFDK_NMOS_REGISTRY {urls:?}: http only")))?;
        let port = match var("MFDK_NMOS_LISTEN") {
            Some(listen) => listen
                .rsplit(':')
                .next()
                .and_then(|p| p.parse().ok())
                .ok_or_else(|| Exit::refused(format!("MFDK_NMOS_LISTEN {listen:?}")))?,
            None => PORT,
        };
        Ok(Some(Nmos {
            label: var("MFDK_NMOS_NODE_LABEL")
                .unwrap_or_else(|| format!("{} {}", ids.claim, ids.namespace)),
            ids,
            pod_ip: need("MFDK_POD_IP")?,
            port,
            registries,
            senders: Vec::new(),
            receivers: Vec::new(),
            started,
            deleted: Mutex::new(false),
        }))
    }

    /// The resources with the registrar `host` named at `registrar_at`.
    pub fn instance(&self, host: &str, registrar_at: u64) -> Instance {
        Instance {
            ids: self.ids.clone(),
            label: self.label.clone(),
            host: host.into(),
            port: self.port,
            senders: self.senders.clone(),
            receivers: self.receivers.clone(),
            ports_at: registrar_at,
            registrar_at,
        }
    }

    /// The resources in force: a set's as its log names the registrar, a
    /// singleton's as its own.
    pub fn resources(&self, replica: Option<&Replica>) -> Vec<(Kind, Value)> {
        let named = replica.and_then(|r| r.commands.get().observed().registrar.clone());
        match named {
            Some((_, host, at)) => self.instance(&host, at).resources(),
            None => self.instance(&self.pod_ip, self.started).resources(),
        }
    }

    /// Keeps `served`, what the Node API answers, at the resources in
    /// force, and the registration while this process is the registrar,
    /// until `stop` is set.
    pub fn run(&self, replica: Option<&Replica>, served: &Served, stop: &AtomicBool) {
        let mut reg = Registration::default();
        let (mut current, mut backoff, mut due) = (0, MIN_BACKOFF, Instant::now());
        // Since a failover, until a registry answers: what the log holds
        // was registered at another registry, so it is not continued.
        let mut moved = false;
        // When this leader last asked the log to name it registrar.
        let mut asked: Option<Instant> = None;
        while !stop.load(Ordering::Acquire) {
            thread::sleep(TURN);
            let deleted = self.deleted.lock().unwrap_or_else(PoisonError::into_inner);
            if *deleted {
                return;
            }
            let resources = self.resources(replica);
            *served.lock().unwrap_or_else(PoisonError::into_inner) = resources.clone();
            let held = match replica {
                None => None,
                Some(r) if !r.leads() => {
                    (reg, asked) = (Registration::default(), None);
                    continue;
                }
                Some(r) => {
                    // Copied out, as the commit applies under the same lock.
                    let (named, registered) = {
                        let commands = r.commands.get();
                        let o = commands.observed();
                        (o.registrar.clone(), o.registered.clone())
                    };
                    if named.map(|(k, ip, _)| (k, ip)) != Some((r.slot, self.pod_ip.clone())) {
                        // Once per heartbeat at most, as a commit can take
                        // longer than a turn to apply.
                        if asked.is_none_or(|at| at.elapsed() >= HEARTBEAT) {
                            let pod_ip = self.pod_ip.clone();
                            r.commit(Body::Registrar {
                                ordinal: r.slot,
                                pod_ip,
                            });
                            asked = Some(Instant::now());
                        }
                        reg = Registration::default();
                        continue;
                    }
                    Some(registered.iter().filter_map(held).collect::<Vec<_>>())
                }
            };
            if self.registries.is_empty() || Instant::now() < due {
                continue;
            }
            let registry = &mut self.registries[current].clone();
            let held = held.filter(|_| !moved);
            match reg.step(registry, &resources, held.as_deref()) {
                Ok(changed) => {
                    if let Some(all) = changed {
                        let msg =
                            format!("registered {} resources at {}", all.len(), registry.addr);
                        log(
                            events::NMOS_REGISTERED,
                            &msg,
                            json!({"registry": registry.addr}),
                        );
                        let recorded = all
                            .iter()
                            .map(|(k, id, v)| (k.name().into(), id.clone(), v.clone()));
                        if let Some(r) = replica {
                            r.commit(Body::Registered(recorded.collect()));
                        }
                    }
                    (backoff, due, moved) = (MIN_BACKOFF, Instant::now() + HEARTBEAT, false);
                }
                Err(e) => {
                    let (why, failover) = match &e {
                        Error::Unreachable(why) => (why, true),
                        Error::Refused(why) => (why, false),
                    };
                    let msg = format!("NMOS registry {}: {why}", registry.addr);
                    log(
                        events::NMOS_REGISTRY_FAILED,
                        &msg,
                        json!({"registry": registry.addr}),
                    );
                    // A refusal registers in full again; an unreachable
                    // registry heartbeats first at the next, unless that
                    // is another one.
                    if failover && self.registries.len() > 1 {
                        current = (current + 1) % self.registries.len();
                        moved = true;
                        reg = Registration::default();
                    }
                    if !failover {
                        reg = Registration::default();
                    }
                    due = Instant::now() + backoff;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
            }
        }
    }

    /// Removes the Node, and with it every resource of the instance, from
    /// the first registry that answers.
    pub fn delete(&self) {
        let mut deleted = self.deleted.lock().unwrap_or_else(PoisonError::into_inner);
        *deleted = true;
        let node = self.ids.id(&["node"]);
        for registry in &self.registries {
            if register::delete(&mut registry.clone(), Kind::Node, &node).is_ok() {
                return;
            }
        }
    }
}

fn held((kind, id, version): &(String, String, String)) -> Option<Held> {
    Some((Kind::parse(kind)?, id.clone(), version.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(unset: &str) -> impl Fn(&str) -> Option<String> {
        let unset = unset.to_owned();
        move |name: &str| {
            let v = match name {
                "MFDK_NMOS_SEED" => "example-cluster",
                "MFDK_NAMESPACE" => "production-demo",
                "MFDK_NMOS_CLAIM" => "mixer",
                "MFDK_POD_IP" => "10.0.0.7",
                "MFDK_NMOS_REGISTRY" => "http://reg-a:8010,http://reg-b:8010",
                _ => return None,
            };
            (name != unset).then(|| v.to_owned())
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
            s.spawn(|| n.run(None, &served, &stop));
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

    #[test]
    fn the_configuration_comes_from_the_environment() {
        let on = json!({"nmos": {"is04": true}});
        let n = Nmos::from_env(&on, env(""), 7).unwrap().unwrap();
        assert_eq!(n.ids.id(&["node"]), "308b51d0-2615-5300-9bb5-e1b360915e9e");
        assert_eq!(n.label, "mixer production-demo");
        assert_eq!(n.port, PORT);
        assert_eq!(n.registries.len(), 2);
        let off = json!({"nmos": {"is04": false}});
        assert!(Nmos::from_env(&off, env(""), 7).unwrap().is_none());
    }

    // Ids derived from a part left empty would collide across instances.
    #[test]
    fn a_missing_seed_claim_or_address_refuses_the_start() {
        let on = json!({"nmos": {"is04": true}});
        for unset in [
            "MFDK_NMOS_SEED",
            "MFDK_NMOS_CLAIM",
            "MFDK_NAMESPACE",
            "MFDK_POD_IP",
        ] {
            let err = Nmos::from_env(&on, env(unset), 7).err().unwrap();
            assert_eq!(err.code, crate::exit::REFUSED, "{unset}");
        }
        let tls = |n: &str| match n {
            "MFDK_NMOS_REGISTRY" => Some("https://reg:443".into()),
            n => env("")(n),
        };
        assert!(Nmos::from_env(&on, tls, 7).is_err());
    }
}
