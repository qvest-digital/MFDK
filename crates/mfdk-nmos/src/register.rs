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
//! ```
//!
//! `held` is what the log records as registered, which a takeover
//! continues; a fresh log meeting a Node the registry holds deletes it
//! first, so nothing a predecessor left stays registered.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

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

/// Why a step stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The registry refused a resource (400): a set's registrar steps
    /// back, a singleton registers in full again.
    Refused(String),
    /// No answer, or a server error: try the next registry.
    Unreachable(String),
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

/// The registrar's view of what the registry holds.
#[derive(Debug, Default)]
pub struct Registration {
    /// What this process registered, `None` until it has.
    registered: Option<Vec<Held>>,
}

impl Registration {
    /// One step: registers `resources` in full, continues `held`, or
    /// heartbeats and updates what changed. `Ok(Some(..))` when what is
    /// registered changed, for the log to record. An unreachable registry
    /// leaves what this process registered, so the next step heartbeats
    /// first; a refusal forgets it, so the next registers in full.
    pub fn step(
        &mut self,
        t: &mut impl Transport,
        resources: &[(Kind, Value)],
        held: Option<&[Held]>,
    ) -> Result<Option<Vec<Held>>, Error> {
        let before = self.registered.clone();
        let stepped = self.apply(t, resources, held);
        if let Err(Error::Unreachable(_)) = stepped {
            self.registered = before;
        }
        stepped
    }

    fn apply(
        &mut self,
        t: &mut impl Transport,
        resources: &[(Kind, Value)],
        held: Option<&[Held]>,
    ) -> Result<Option<Vec<Held>>, Error> {
        let want: Vec<Held> = resources.iter().map(|(k, d)| key(*k, d)).collect();
        let node = want
            .first()
            .map(|(_, id, _)| id.clone())
            .unwrap_or_default();
        let had = match (self.registered.take(), held) {
            (Some(had), _) => {
                if had == want {
                    if beat(t, &node)? {
                        self.registered = Some(had);
                        return Ok(None);
                    }
                    Vec::new()
                } else {
                    had
                }
            }
            (None, Some(held)) => {
                if beat(t, &node)? {
                    held.to_vec()
                } else {
                    Vec::new()
                }
            }
            (None, None) => {
                let (kind, doc) = &resources[0];
                if post(t, *kind, doc)? == 200 {
                    delete(t, Kind::Node, &node)?;
                    Vec::new()
                } else {
                    want[..1].to_vec()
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
            if !had.contains(&key(*kind, doc)) {
                post(t, *kind, doc)?;
            }
        }
        self.registered = Some(want.clone());
        Ok(Some(want))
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
        code => Err(Error::Refused(format!(
            "{} {}: HTTP {code}",
            kind.name(),
            doc["id"]
        ))),
    }
}

/// Whether the registry still holds the Node `node`.
fn beat(t: &mut impl Transport, node: &str) -> Result<bool, Error> {
    let path = format!("{}/health/nodes/{node}", base());
    Ok(status(t.send("POST", &path, None))? == 200)
}

/// Removes a resource; one the registry no longer holds is gone already.
pub fn delete(t: &mut impl Transport, kind: Kind, id: &str) -> Result<(), Error> {
    let path = format!("{}/resource/{}/{id}", base(), kind.plural());
    match status(t.send("DELETE", &path, None))? {
        204 | 404 => Ok(()),
        code => Err(Error::Refused(format!(
            "DELETE {}: HTTP {code}",
            kind.plural()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A registry in memory, which records each request.
    #[derive(Default)]
    struct Fake {
        held: BTreeMap<String, Value>,
        log: Vec<String>,
        down: bool,
    }

    impl Transport for Fake {
        fn send(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<u16, String> {
            if self.down {
                return Err("refused".into());
            }
            let path = path.strip_prefix("/x-nmos/registration/v1.3/").unwrap();
            self.log.push(format!("{method} {path}"));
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
        let held = r.step(&mut fake, &all, None).unwrap().unwrap();
        assert_eq!(held.len(), 3);
        assert_eq!(fake.log, ["POST resource"; 3]);
        fake.log.clear();
        assert_eq!(r.step(&mut fake, &all, None), Ok(None));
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
        r.step(&mut fake, &all, None).unwrap();
        fake.down = true;
        assert!(matches!(
            r.step(&mut fake, &all, None),
            Err(Error::Unreachable(_))
        ));
        fake.down = false;
        fake.log.clear();
        assert_eq!(r.step(&mut fake, &all, None), Ok(None));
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
        r.step(&mut fake, &resources("1:0", &[]), None).unwrap();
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
    // posts what changed and deletes what the model lacks.
    #[test]
    fn a_takeover_continues_the_registration_the_log_holds() {
        let mut fake = Fake::default();
        let mut first = Registration::default();
        let held = first.step(&mut fake, &resources("1:0", &["a", "b"]), None);
        let held = held.unwrap().unwrap();
        fake.log.clear();
        let mut next = Registration::default();
        let now = resources("2:0", &["a"]);
        let recorded = next.step(&mut fake, &now, Some(&held)).unwrap().unwrap();
        assert_eq!(
            fake.log,
            [
                "POST health/nodes/n",
                "DELETE resource/senders/b",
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
        late.step(&mut fake, &now, Some(&recorded)).unwrap();
        assert_eq!(fake.log[0], "POST health/nodes/n");
        assert_eq!(fake.log.len(), 4);
    }

    #[test]
    fn a_registry_that_forgot_the_node_gets_everything_again() {
        let mut fake = Fake::default();
        let mut r = Registration::default();
        let all = resources("1:0", &["s"]);
        r.step(&mut fake, &all, None).unwrap();
        fake.held.clear();
        fake.log.clear();
        assert!(r.step(&mut fake, &all, None).unwrap().is_some());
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
        let err = r.step(&mut fake, &all, None).unwrap_err();
        assert!(matches!(err, Error::Unreachable(_)));
        fake.down = false;
        assert!(r.step(&mut fake, &all, None).unwrap().is_some());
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
