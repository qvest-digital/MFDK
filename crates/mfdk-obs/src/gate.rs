//! The roll gate: `<binary> --mfdk-gate --name=value ...`, run by the
//! chart's pre-upgrade hook Job from the live set's image. It reads each
//! voter's `/replicas` on its ops port and exits 0 once the upgrade may
//! roll, 1 when it still may not after [`T_HOOK`], and 78 for an argument
//! it cannot read. A refusal is written as the termination message.
//!
//! Arguments, version 1: every one is a `--name=value` token, an empty
//! value written `--name=`; a name it does not know is skipped.
//!
//! ```text
//! --rolling=engines,witness  the sets the upgrade rolls
//! --engines=<host:port>,...  each engine voter's ops address
//! --witness=<host:port>      the witness's ops address, at 2 + W
//! --voters=<n>               the live voter count, empty without a live set
//! --min-ready=<s>            the engines' minReadySeconds, 0 without it
//! --wire=<min>-<max>         the wire versions the new pods speak
//! --snapshot=<n>             the snapshot format the new pods read
//! ```

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::log::{self, events};

/// The subcommand's first token.
pub const GATE: &str = "--mfdk-gate";
/// How long it polls before it refuses.
pub const T_HOOK: Duration = Duration::from_secs(120);
/// How often it polls.
pub const POLL: Duration = Duration::from_secs(2);

/// What a build shares with its peers: the wire versions it speaks, from the
/// first to the second, and the snapshot format it reads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Formats {
    pub wire: (u16, u16),
    pub snapshot: u16,
}

/// The gate's arguments.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Args {
    pub engines_roll: bool,
    pub witness_roll: bool,
    pub engines: Vec<String>,
    pub witness: Option<String>,
    pub voters: Option<usize>,
    pub min_ready: Duration,
    pub wire: Option<(u16, u16)>,
    pub snapshot: Option<u16>,
}

impl Args {
    /// Reads `--name=value` tokens, skipping a name it does not know.
    pub fn parse<S: AsRef<str>>(tokens: &[S]) -> Result<Args, String> {
        let mut a = Args::default();
        for token in tokens {
            let token = token.as_ref();
            let Some((name, value)) = token.strip_prefix("--").and_then(|t| t.split_once('='))
            else {
                return Err(format!("{token:?} is not a --name=value token"));
            };
            let list = || value.split(',').filter(|v| !v.is_empty());
            match name {
                "rolling" => {
                    for set in list() {
                        match set {
                            "engines" => a.engines_roll = true,
                            "witness" => a.witness_roll = true,
                            _ => return Err(format!("--rolling: {set:?} is no set")),
                        }
                    }
                }
                "engines" => a.engines = list().map(String::from).collect(),
                "witness" => a.witness = list().next().map(String::from),
                "voters" if value.is_empty() => a.voters = None,
                "voters" => {
                    a.voters = Some(value.parse().map_err(|_| format!("--voters={value}"))?);
                }
                "min-ready" => {
                    let s = value.parse().map_err(|_| format!("--min-ready={value}"))?;
                    a.min_ready = Duration::from_secs(s);
                }
                "wire" => {
                    let range = value.split_once('-');
                    let range = range.and_then(|(l, h)| Some((l.parse().ok()?, h.parse().ok()?)));
                    a.wire = Some(range.ok_or_else(|| format!("--wire={value}"))?);
                }
                "snapshot" => {
                    a.snapshot = Some(value.parse().map_err(|_| format!("--snapshot={value}"))?);
                }
                _ => {}
            }
        }
        Ok(a)
    }
}

/// A voter's `/replicas` page.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub ready: bool,
    pub measuring: bool,
    /// Its own id.
    pub id: String,
    pub voters: Vec<Voter>,
}

/// A voter of a page's configuration, as the page's voter sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct Voter {
    pub id: String,
    /// It is heard directly.
    pub direct: bool,
    /// Its clock is verified.
    pub clock_within: bool,
}

impl Page {
    /// Reads a page; a missing field is an error, which fails the gate.
    /// The page of a replica that is no voter of its own configuration, a
    /// learner, an engine not yet added or one waiting for a restart
    /// empty, is `None`: taking it down costs the voters nothing.
    pub fn read(v: &Value, witness: bool) -> Result<Option<Page>, String> {
        let field = |o: &Value, name: &str| -> Result<Value, String> {
            o.get(name).cloned().ok_or(format!("no {name}"))
        };
        let flag = |o: &Value, name: &str| {
            field(o, name)?
                .as_bool()
                .ok_or(format!("{name} is no bool"))
        };
        let mut id = None;
        let mut voters = Vec::new();
        for voter in field(v, "voters")?.as_array().ok_or("voters")? {
            let voter_id = field(voter, "id")?.as_str().ok_or("id")?.to_owned();
            if flag(voter, "self")? {
                id = Some(voter_id.clone());
            }
            voters.push(Voter {
                id: voter_id,
                direct: flag(voter, "direct")?,
                clock_within: flag(voter, "clockWithin")?,
            });
        }
        let (ready, measuring) = (flag(v, "ready")?, witness && flag(v, "measuring")?);
        Ok(id.map(|id| Page {
            ready,
            measuring,
            id,
            voters,
        }))
    }

    fn hears(&self, id: &str) -> bool {
        self.voters.iter().any(|v| v.id == id && v.direct)
    }

    fn verifies(&self, id: &str) -> bool {
        self.voters.iter().any(|v| v.id == id && v.clock_within)
    }
}

/// Whether the upgrade may roll, given each engine's page and the
/// witness's, `None` where a voter gave no answer.
pub fn decide(a: &Args, engines: &[Option<Page>], witness: Option<&Page>) -> Result<(), String> {
    // Each voter's address, whether its set rolls, its page, and whether
    // it is up: an engine that answers, a witness ready and not measuring.
    let mut voters: Vec<(&str, bool, Option<&Page>, bool)> = a
        .engines
        .iter()
        .zip(engines)
        .map(|(addr, p)| (addr.as_str(), a.engines_roll, p.as_ref(), p.is_some()))
        .collect();
    if let Some(addr) = &a.witness {
        let up = witness.is_some_and(|w| w.ready && !w.measuring);
        voters.push((addr, a.witness_roll, witness, up));
    }
    if let Some(n) = a.voters {
        for (addr, _, page, _) in &voters {
            if let Some(p) = page.filter(|p| p.voters.len() < n) {
                let has = p.voters.len();
                return Err(format!(
                    "{addr} names {has} voters, fewer than the {n} live"
                ));
            }
        }
    }
    for (k, (_, rolls, _, _)) in voters.iter().enumerate() {
        if !rolls {
            continue;
        }
        let others: Vec<_> = voters
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != k)
            .filter_map(|(_, (addr, _, p, _))| Some((*addr, (*p)?)))
            .collect();
        for (i, (x, px)) in others.iter().enumerate() {
            for (y, py) in &others[i + 1..] {
                if !(px.hears(&py.id) && py.hears(&px.id)) {
                    return Err(format!("{x} and {y} do not hear each other directly"));
                }
                if !(px.verifies(&py.id) && py.verifies(&px.id)) {
                    return Err(format!("{x} and {y} do not verify each other's clocks"));
                }
            }
        }
    }
    // Taking a rolling voter that is up must leave a majority of the
    // voters up. A voter that is not up counts as down, and taking it
    // costs nothing. The voters are the larger of the address count and
    // the most an answering page names, which covers a page naming more
    // voters than there are addresses, such as across a change of N.
    let named = voters.iter().filter_map(|v| v.2).map(|p| p.voters.len());
    let n = named.max().unwrap_or(0).max(voters.len());
    for (k, (addr, rolls, _, up)) in voters.iter().enumerate() {
        let left = voters
            .iter()
            .enumerate()
            .filter(|(j, v)| *j != k && v.3)
            .count();
        if *rolls && *up && left <= n / 2 {
            // A witness that answers and still counts as down.
            let why = match witness {
                Some(w) if w.measuring => ": the witness is still measuring",
                Some(w) if !w.ready => ": the witness is not ready",
                _ => "",
            };
            return Err(format!(
                "taking {addr} leaves {left} of {n} voters up, no majority{why}"
            ));
        }
    }
    Ok(())
}

/// Whether the rolling engines that are not available may go at once:
/// with Parallel pod management the controller deletes every
/// old-revision pod that is not available before it rolls one at a
/// time, with no budget. `available` says, per engine, whether it has
/// been ready for `--min-ready`. The up voters those leave must be a
/// majority; a rolling witness, one replica with no minReadySeconds,
/// goes with them.
pub fn settled(
    a: &Args,
    engines: &[Option<Page>],
    available: &[bool],
    witness: Option<&Page>,
) -> Result<(), String> {
    let at_once = engines.iter().zip(available);
    let taken = at_once.filter(|(p, ok)| p.is_some() && !**ok).count();
    if !a.engines_roll || taken == 0 {
        return Ok(());
    }
    let witness_up = !a.witness_roll && witness.is_some_and(|w| w.ready && !w.measuring);
    let up = engines.iter().flatten().count() + usize::from(witness_up);
    let named = engines
        .iter()
        .flatten()
        .chain(witness)
        .map(|p| p.voters.len());
    let addrs = a.engines.len() + usize::from(a.witness.is_some());
    let n = named.max().unwrap_or(0).max(addrs);
    let left = up - taken;
    if left <= n / 2 {
        return Err(format!(
            "{taken} engines not yet ready for {} s go at once, leaving {left} of {n} \
             voters up, no majority",
            a.min_ready.as_secs()
        ));
    }
    Ok(())
}

/// Whether the new pods can join the set whose image runs the gate, a build
/// of `own`, and read its state: without a common wire version they exit 78,
/// with another snapshot format once they are sent a snapshot. At 2 + W the
/// new witness does too: an engine told to stop waits for it only so long, and
/// the last engine alone writes nothing. With no engine up there is no set to
/// join.
pub fn joinable(a: &Args, engines: &[Option<Page>], own: Formats) -> Result<(), String> {
    if engines.iter().all(Option::is_none) {
        return Ok(());
    }
    if let Some((min, max)) = a.wire
        && (max < own.wire.0 || own.wire.1 < min)
    {
        return Err(format!(
            "the new version speaks wire versions {min} to {max}, the running set {} to {}: \
             it needs a new installation",
            own.wire.0, own.wire.1
        ));
    }
    match a.snapshot {
        Some(new) if new != own.snapshot => Err(format!(
            "the new version reads snapshot format {new}, the running set writes {}: \
             it needs a new installation",
            own.snapshot
        )),
        _ => Ok(()),
    }
}

/// Whether the engines may roll while none of them is up. One that gives
/// no answer may be starting again in its pod, on a store that holds the
/// state, which the roll would delete: it counts as down for good only
/// once it is in `gone`, silent at every poll for half the limit. One that
/// answers as no voter holds nothing the set needs.
pub fn stateless(
    a: &Args,
    engines: &[Option<Page>],
    silent: &[bool],
    gone: &[bool],
) -> Result<(), String> {
    if !a.engines_roll || engines.iter().any(Option::is_some) {
        return Ok(());
    }
    let mut waits = (a.engines.iter().zip(silent).zip(gone)).filter(|((_, s), g)| **s && !**g);
    match waits.next() {
        None => Ok(()),
        Some(((addr, _), _)) => Err(format!(
            "no engine is up, and {addr} may be starting again on the set's state"
        )),
    }
}

/// The voter's `/replicas` page: `None` when it gives no answer,
/// `Some(None)` when it is no voter.
fn fetch(addr: &str, witness: bool) -> Result<Option<Option<Page>>, String> {
    let get = || -> Option<String> {
        let to = addr.to_socket_addrs().ok()?.next()?;
        let mut s = TcpStream::connect_timeout(&to, Duration::from_secs(1)).ok()?;
        s.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
        s.set_write_timeout(Some(Duration::from_secs(1))).ok()?;
        let request =
            format!("GET /replicas HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        s.write_all(request.as_bytes()).ok()?;
        let mut out = String::new();
        s.read_to_string(&mut out).ok()?;
        let (head, body) = out.split_once("\r\n\r\n")?;
        head.starts_with("HTTP/1.1 200").then(|| body.to_owned())
    };
    let Some(body) = get() else {
        return Ok(None);
    };
    let page: Value = serde_json::from_str(&body).map_err(|e| format!("{addr}: {e}"))?;
    let page = Page::read(&page, witness).map_err(|e| format!("{addr}: /replicas: {e}"))?;
    Ok(Some(page))
}

/// When an engine's answers have been the same from, at every poll.
#[derive(Clone, Copy, Default)]
struct Since {
    ready: Option<Instant>,
    silent: Option<Instant>,
}

/// One poll of every voter, `every` after the last; an engine silent for
/// `gone` is down for good.
fn poll(
    a: &Args,
    own: Formats,
    every: Duration,
    gone: Duration,
    since: &mut [Since],
) -> Result<(), String> {
    let answers = a
        .engines
        .iter()
        .map(|addr| fetch(addr, false))
        .collect::<Result<Vec<_>, _>>()?;
    let witness = a.witness.as_deref().map(|w| fetch(w, true)).transpose()?;
    let witness = witness.flatten().flatten();
    let now = Instant::now();
    let silent: Vec<bool> = answers.iter().map(Option::is_none).collect();
    let gone: Vec<bool> = (silent.iter().zip(since.iter_mut()))
        .map(|(silent, s)| {
            s.silent = silent.then(|| s.silent.unwrap_or(now));
            s.silent.is_some_and(|s| now - s >= gone)
        })
        .collect();
    let engines: Vec<_> = answers.into_iter().map(Option::flatten).collect();
    // Ready for `--min-ready` and one poll more: the readiness probe, every
    // 1 s with a 1 s timeout, marks a ready process Ready within a poll.
    let available: Vec<bool> = (engines.iter().zip(since.iter_mut()))
        .map(|(p, s)| {
            let ready = p.as_ref().is_some_and(|p| p.ready);
            s.ready = ready.then(|| s.ready.unwrap_or(now));
            s.ready.is_some_and(|s| now - s >= a.min_ready + every)
        })
        .collect();
    joinable(a, &engines, own)?;
    decide(a, &engines, witness.as_ref())?;
    stateless(a, &engines, &silent, &gone)?;
    settled(a, &engines, &available, witness.as_ref())
}

/// Polls every `every` until the upgrade may roll or `limit` passed:
/// `Ok` to roll, else the last reason it may not. The polls run on a thread
/// of their own, left behind at the limit: a name lookup has no timeout, and
/// an answer that trickles in never ends.
pub fn wait(a: &Args, own: Formats, every: Duration, limit: Duration) -> Result<(), String> {
    let end = Instant::now() + limit;
    let (tx, polls) = mpsc::channel();
    let args = a.clone();
    std::thread::spawn(move || {
        let mut since = vec![Since::default(); args.engines.len()];
        while tx
            .send(poll(&args, own, every, limit / 2, &mut since))
            .is_ok()
        {
            std::thread::sleep(every);
        }
    });
    let mut why = format!("the voters did not answer in full within {limit:?}");
    while let Ok(polled) = polls.recv_timeout(end.saturating_duration_since(Instant::now())) {
        match polled {
            Ok(()) => return Ok(()),
            Err(e) => why = e,
        }
    }
    Err(why)
}

/// Runs the gate of a build of `own` on the tokens after [`GATE`] and
/// returns its exit code.
pub fn main<S: AsRef<str>>(tokens: &[S], own: Formats) -> u8 {
    let (code, why) = match Args::parse(tokens) {
        Err(e) => (78, e),
        Ok(a) => match wait(&a, own, POLL, T_HOOK) {
            Ok(()) => {
                log::log(
                    events::GATE_PASSED,
                    "roll gate: the upgrade may roll",
                    Value::Null,
                );
                return 0;
            }
            Err(why) => (1, why),
        },
    };
    let msg = format!("roll gate: {why}");
    log::log(events::GATE_REFUSED, &msg, json!({"code": code}));
    log::terminated(&msg);
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: Formats = Formats {
        wire: (3, 4),
        snapshot: 14,
    };

    /// The page of voter `id` whose configuration is the voters `config`,
    /// hearing `hears` directly.
    fn page(id: char, config: &str, hears: &str) -> Option<Page> {
        let voters = config.chars().map(|v| Voter {
            id: v.to_string(),
            direct: v == id || hears.contains(v),
            clock_within: true,
        });
        Some(Page {
            ready: true,
            measuring: false,
            id: id.to_string(),
            voters: voters.collect(),
        })
    }

    fn n3(rolling: &str) -> Args {
        Args::parse(&[
            format!("--rolling={rolling}"),
            "--engines=a:1,b:1,c:1".into(),
            "--voters=3".into(),
        ])
        .unwrap()
    }

    fn w2(rolling: &str) -> Args {
        Args::parse(&[
            format!("--rolling={rolling}"),
            "--engines=a:1,b:1".into(),
            "--witness=w:1".into(),
            "--voters=3".into(),
        ])
        .unwrap()
    }

    #[test]
    fn the_gate_decides_by_its_rule_table() {
        let abc = |id, hears| page(id, "ABC", hears);
        let all = [abc('A', "BC"), abc('B', "AC"), abc('C', "AB")];
        assert_eq!(decide(&n3("engines"), &all, None), Ok(()), "a whole set");
        // The A-B cut at N = 3 refuses: rolling C would leave A and B
        // with no link.
        let cut = [abc('A', "C"), abc('B', "C"), abc('C', "AB")];
        assert!(decide(&n3("engines"), &cut, None).is_err(), "A-B cut");
        // An absent voter counts as down: rolling A would leave B alone.
        let down = [abc('A', "B"), abc('B', "A"), None];
        assert!(decide(&n3("engines"), &down, None).is_err(), "C absent");
        // Nothing is up, so taking any of them costs nothing.
        assert_eq!(
            decide(&n3("engines"), &[None, None, None], None),
            Ok(()),
            "no answer"
        );
        // A configuration with fewer voters than the live count refuses,
        // as while slots added by a change of N still join.
        let five = Args {
            voters: Some(5),
            ..n3("engines")
        };
        assert!(decide(&five, &all, None).is_err(), "3 -> 5 still joining");
        let two = Args {
            voters: Some(2),
            ..n3("engines")
        };
        assert_eq!(decide(&two, &all, None), Ok(()), "a smaller live count");
        // A page that names five voters sets the majority: of the three
        // addressed, taking one leaves two of five.
        let wide = |id| page(id, "ABCDE", "ABCDE");
        let err = decide(&n3("engines"), &[wide('A'), wide('B'), wide('C')], None).unwrap_err();
        assert!(err.contains("2 of 5"), "five named: {err}");
        // N = 5: with one down, taking another leaves three; with two
        // down, it leaves two.
        let n5 = Args::parse(&[
            "--rolling=engines",
            "--engines=a:1,b:1,c:1,d:1,e:1",
            "--voters=5",
        ])
        .unwrap();
        let one_down = [wide('A'), wide('B'), wide('C'), wide('D'), None];
        assert_eq!(decide(&n5, &one_down, None), Ok(()), "N = 5, one down");
        let two_down = [wide('A'), wide('B'), wide('C'), None, None];
        assert!(decide(&n5, &two_down, None).is_err(), "N = 5, two down");
        // N = 7: with two down, taking another leaves four; with three
        // down, it leaves three.
        let n7 = Args::parse(&[
            "--rolling=engines",
            "--engines=a:1,b:1,c:1,d:1,e:1,f:1,g:1",
            "--voters=7",
        ])
        .unwrap();
        let up = |n: usize| -> Vec<_> {
            let ids = "ABCDEFG".chars().enumerate();
            ids.map(|(k, id)| page(id, "ABCDEFG", "ABCDEFG").filter(|_| k < n))
                .collect()
        };
        assert_eq!(decide(&n7, &up(5), None), Ok(()), "N = 7, two down");
        assert!(decide(&n7, &up(4), None).is_err(), "N = 7, three down");
        // 2 + W.
        let abw = |id, hears| page(id, "ABW", hears);
        let engines = [abw('A', "BW"), abw('B', "AW")];
        let w = abw('W', "AB").unwrap();
        assert_eq!(
            decide(&w2("engines"), &engines, Some(&w)),
            Ok(()),
            "function release"
        );
        assert_eq!(
            decide(&w2("engines,witness"), &engines, Some(&w)),
            Ok(()),
            "bump"
        );
        assert!(
            decide(&w2("engines"), &engines, None).is_err(),
            "witness absent"
        );
        let measuring = Page {
            measuring: true,
            ..w.clone()
        };
        let err = decide(&w2("engines"), &engines, Some(&measuring));
        assert!(
            err.unwrap_err().ends_with("the witness is still measuring"),
            "witness measuring"
        );
        let unready = Page {
            ready: false,
            ..w.clone()
        };
        let err = decide(&w2("engines"), &engines, Some(&unready));
        assert!(
            err.unwrap_err().ends_with("the witness is not ready"),
            "witness unready"
        );
        assert_eq!(
            decide(&w2("witness"), &engines, None),
            Ok(()),
            "only the absent's set rolls"
        );
        let one = [abw('A', "W"), None];
        assert!(
            decide(&w2("witness"), &one, Some(&w)).is_err(),
            "engine absent"
        );
        // A witness that is down costs nothing to roll, though an engine
        // is absent as well.
        for down in [None, Some(&unready)] {
            assert_eq!(
                decide(&w2("witness"), &one, down),
                Ok(()),
                "engine absent, witness down"
            );
        }
        // An unready engine that answers is present.
        let slow = [
            Some(Page {
                ready: false,
                ..abw('A', "BW").unwrap()
            }),
            abw('B', "AW"),
        ];
        assert_eq!(
            decide(&w2("witness"), &slow, Some(&w)),
            Ok(()),
            "engine unready"
        );
        // A witness-only roll passes while the engines hear each other.
        let apart = [abw('A', "W"), abw('B', "W")];
        assert!(
            decide(&w2("witness"), &apart, Some(&w)).is_err(),
            "engines apart"
        );
    }

    // A replica that answers but is no voter of its own configuration
    // counts as down: taking it costs nothing, and it does not count
    // towards the majority another voter's going must leave.
    #[test]
    fn a_replica_that_is_no_voter_counts_as_absent() {
        let page = |id: &str, config: &[&str], witness: bool| {
            let voters: Vec<Value> = config
                .iter()
                .map(|v| json!({"id": v, "self": *v == id, "direct": true, "clockWithin": true}))
                .collect();
            let page = json!({"ready": true, "measuring": false, "voters": voters});
            Page::read(&page, witness).unwrap()
        };
        // A learner joining at N = 3 in place of C's old incarnation is
        // down: rolling A or B would leave one voter of three.
        let joining = [
            page("A", &["A", "B", "C0"], false),
            page("B", &["A", "B", "C0"], false),
            page("C1", &["A", "B", "C0"], false),
        ];
        assert!(joining[2].is_none());
        let err = decide(&n3("engines"), &joining, None).unwrap_err();
        assert!(err.contains("1 of 3"), "learner: {err}");
        // An engine not yet added at 2 + W, while the engines roll.
        let fresh = [
            page("A", &["A", "B0", "W"], false),
            page("B1", &["A", "B0", "W"], false),
        ];
        let w = page("W", &["A", "B0", "W"], true);
        assert!(
            decide(&w2("engines"), &fresh, w.as_ref()).is_err(),
            "fresh engine"
        );
        // Only the witness rolls, and taking it leaves A and the learner.
        let w3 = page("W", &["A", "B", "W"], true);
        let one = [page("A", &["A", "B", "W"], false), fresh[1].clone()];
        assert!(decide(&w2("witness"), &one, w3.as_ref()).is_err());
        // Every replica waiting for a restart empty: the roll is the remedy.
        let none = |id| page(id, &["A0", "B0", "W0"], false);
        let waiting = [none("A"), none("B")];
        let w = page("W", &["A0", "B0", "W0"], true);
        assert_eq!(
            decide(&w2("engines,witness"), &waiting, w.as_ref()),
            Ok(()),
            "restart_wait"
        );
        assert_eq!(
            decide(&n3("engines"), &[none("A"), none("B"), none("C")], None),
            Ok(())
        );
    }

    // Version 1 of the token form: an unknown --name=value token is
    // skipped, so a newer chart's Job runs on an older binary.
    #[test]
    fn an_unknown_token_is_skipped_and_a_bare_one_refused() {
        let a = Args::parse(&[
            "--rolling=engines",
            "--engines=a:1",
            "--later=x",
            "--voters=",
        ]);
        let a = a.unwrap();
        assert!(a.engines_roll && !a.witness_roll);
        assert_eq!((a.engines, a.voters), (vec!["a:1".to_string()], None));
        assert!(Args::parse(&["engines"]).is_err());
        assert!(Args::parse(&["--rolling"]).is_err());
        assert!(Args::parse(&["--rolling=all"]).is_err());
    }

    // A page without a field the gate reads fails the gate.
    #[test]
    fn a_page_without_a_field_fails() {
        let v = json!({"ready": true, "voters": [{"id": "1", "self": true, "direct": true, "clockWithin": true}]});
        assert!(Page::read(&v, false).unwrap().is_some());
        assert!(Page::read(&v, true).is_err(), "a witness's measuring");
        // A learner, an engine not yet added, or one in restart_wait:
        // no voter is itself.
        let mut learner = v.clone();
        learner["voters"][0]["self"] = json!(false);
        assert_eq!(Page::read(&learner, false), Ok(None));
        let mut no_direct = v.clone();
        no_direct["voters"][0]
            .as_object_mut()
            .unwrap()
            .remove("direct");
        assert!(Page::read(&no_direct, false).is_err());
    }

    // Every rolling engine not yet available goes at once: a set that has
    // not been ready for --min-ready is refused, one fresh engine is not.
    #[test]
    fn engines_not_yet_available_go_at_once() {
        let all = [
            page('A', "ABC", "BC"),
            page('B', "ABC", "AC"),
            page('C', "ABC", "AB"),
        ];
        let a = n3("engines");
        let fresh = settled(&a, &all, &[false; 3], None).unwrap_err();
        assert!(fresh.contains("leaving 0 of 3 voters up"), "{fresh}");
        assert!(settled(&a, &all, &[true, false, false], None).is_err());
        assert_eq!(settled(&a, &all, &[true, true, false], None), Ok(()));
        assert_eq!(settled(&a, &all, &[true; 3], None), Ok(()));
        // An engine that gives no answer is down already.
        let down = [all[0].clone(), all[1].clone(), None];
        assert_eq!(settled(&a, &down, &[true, true, false], None), Ok(()));
        // Engines that do not roll stay.
        let w = page('W', "ABW", "AB");
        let two = [page('A', "ABW", "BW"), page('B', "ABW", "AW")];
        assert_eq!(
            settled(&w2("witness"), &two, &[false; 2], w.as_ref()),
            Ok(())
        );
        assert!(settled(&w2("engines"), &two, &[false, true], w.as_ref()).is_ok());
        assert!(settled(&w2("engines"), &two, &[false; 2], w.as_ref()).is_err());
        // A rolling witness goes with the engines not yet available.
        let both = w2("engines,witness");
        assert!(settled(&both, &two, &[true, false], w.as_ref()).is_err());
        assert_eq!(settled(&both, &two, &[true; 2], w.as_ref()), Ok(()));
    }

    // A set ready for less than --min-ready is refused, and the gate
    // passes once it has been ready that long.
    #[test]
    fn it_waits_until_the_engines_are_available() {
        use crate::ops::{Response, Routes, bind, serve};
        use std::sync::Arc;
        let serve_page = |id: &'static str| {
            let routes: Arc<Routes> = Arc::new(move |path| {
                let voters: Vec<Value> = ["A", "B", "C"]
                    .iter()
                    .map(
                        |v| json!({"id": v, "self": *v == id, "direct": true, "clockWithin": true}),
                    )
                    .collect();
                let page = json!({"ready": true, "voters": voters});
                (path == "/replicas").then(|| Response::json(200, &page))
            });
            serve(bind(Some("127.0.0.1:0")).unwrap(), routes)
                .unwrap()
                .to_string()
        };
        let addrs = ["A", "B", "C"].map(serve_page).join(",");
        let a = Args::parse(&[
            "--rolling=engines".to_string(),
            format!("--engines={addrs}"),
            "--voters=3".to_string(),
            "--min-ready=1".to_string(),
        ])
        .unwrap();
        assert_eq!(a.min_ready, Duration::from_secs(1));
        let ms = Duration::from_millis;
        let err = wait(&a, OWN, ms(20), ms(500)).unwrap_err();
        assert!(err.contains("not yet ready for 1 s"), "{err}");
        let started = Instant::now();
        assert_eq!(wait(&a, OWN, ms(20), ms(3000)), Ok(()));
        assert!(started.elapsed() >= ms(1020), "{:?}", started.elapsed());
    }

    // Pods that cannot join are refused while an engine is up, at N as at
    // 2 + W, and a gate asked nothing refuses nothing. With no engine up the
    // new pods form a set of their own.
    #[test]
    fn pods_that_could_not_join_the_set_replace_none_of_it() {
        let up = [page('A', "AB", "B"), None];
        let new = |tokens: &[&str]| Args::parse(tokens).unwrap();
        for (tokens, passes) in [
            (&["--wire=3-4", "--snapshot=14"][..], true),
            (&["--wire=4-5", "--snapshot=14"], true),
            (&["--wire=1-3"], true),
            (&[], true),
            (&["--wire=5-6", "--snapshot=14"], false),
            (&["--wire=1-2", "--snapshot=14"], false),
            (&["--wire=3-4", "--snapshot=15"], false),
            (&["--wire=3-4", "--snapshot=13"], false),
        ] {
            let a = new(tokens);
            assert_eq!(joinable(&a, &up, OWN).is_ok(), passes, "{tokens:?}");
            assert_eq!(joinable(&a, &[None, None], OWN), Ok(()), "{tokens:?}");
        }
        for bad in ["--wire=3", "--wire=a-b", "--snapshot=x"] {
            assert!(Args::parse(&[bad]).is_err(), "{bad}");
        }
    }

    // Engines that all give no answer may be starting again in their pods,
    // on the stores that hold the state: the roll that would delete them
    // waits until they were silent for half the limit. One that answers as
    // no voter, or whose set does not roll, holds nothing up.
    #[test]
    fn engines_silent_for_a_moment_are_not_down_for_good() {
        let a = w2("engines");
        let none = [None, None];
        let err = stateless(&a, &none, &[true; 2], &[true, false]).unwrap_err();
        assert!(err.contains("b:1"), "{err}");
        assert_eq!(stateless(&a, &none, &[true; 2], &[true; 2]), Ok(()));
        assert_eq!(stateless(&a, &none, &[false; 2], &[false; 2]), Ok(()));
        let witness = w2("witness");
        assert_eq!(stateless(&witness, &none, &[true; 2], &[false; 2]), Ok(()));
        // An answer, here of no voter, ends the silence: the next one is new.
        use crate::ops::{Response, bind, serve};
        let page = json!({"ready": false, "voters": []});
        let routes = move |path: &str| (path == "/replicas").then(|| Response::json(200, &page));
        let addr = serve(
            bind(Some("127.0.0.1:0")).unwrap(),
            std::sync::Arc::new(routes),
        )
        .unwrap();
        let back = Args::parse(&["--rolling=engines".into(), format!("--engines={addr}")]).unwrap();
        let mut since = [Since {
            silent: Some(Instant::now()),
            ..Since::default()
        }];
        assert_eq!(poll(&back, OWN, POLL, T_HOOK, &mut since), Ok(()));
        assert!(since[0].silent.is_none());
        let ms = Duration::from_millis;
        let down = Args::parse(&["--rolling=engines", "--engines=127.0.0.1:1,127.0.0.1:1"]);
        let started = Instant::now();
        assert_eq!(wait(&down.unwrap(), OWN, ms(20), ms(1000)), Ok(()));
        assert!(started.elapsed() >= ms(500), "{:?}", started.elapsed());
    }

    // A voter that never ends its answer holds a poll up without end: the
    // gate still refuses at its limit, before the Job's deadline deletes
    // the pod and the termination message with it.
    #[test]
    fn a_poll_that_does_not_end_is_refused_at_the_limit() {
        let slow = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = slow.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut s = slow.accept().unwrap().0;
            while s.write_all(b"x").is_ok() {
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let a = Args::parse(&["--rolling=engines".into(), format!("--engines={addr}")]);
            let ms = Duration::from_millis;
            done.send(wait(&a.unwrap(), OWN, ms(20), ms(500))).unwrap();
        });
        let err = result.recv_timeout(Duration::from_secs(10));
        let err = err.expect("the gate outlived its limit").unwrap_err();
        assert!(err.contains("did not answer in full"), "{err}");
    }

    // The gate reads live pages: it waits for a cut to heal, and refuses
    // with the last reason once its limit passes.
    #[test]
    fn it_polls_live_pages() {
        use crate::ops::{Response, Routes, bind, serve};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let healed = Arc::new(AtomicBool::new(false));
        // Voter `id` of A, B and C, or a learner of them with `id` "L".
        let serve_page = |id: &'static str, healed: Arc<AtomicBool>| {
            let routes: Arc<Routes> = Arc::new(move |path| {
                let direct = healed.load(Ordering::Relaxed);
                let voters: Vec<Value> = ["A", "B", "C"]
                    .iter()
                    .map(|v| json!({"id": v, "self": *v == id, "direct": *v == id || direct, "clockWithin": true}))
                    .collect();
                let page = json!({"ready": true, "voters": voters});
                (path == "/replicas").then(|| Response::json(200, &page))
            });
            serve(bind(Some("127.0.0.1:0")).unwrap(), routes)
                .unwrap()
                .to_string()
        };
        let [a, b, c, l] = ["A", "B", "C", "L"].map(|id| serve_page(id, healed.clone()));
        let args = |engines: [&str; 3]| {
            Args::parse(&[
                "--rolling=engines".to_string(),
                format!("--engines={}", engines.join(",")),
                "--voters=3".to_string(),
            ])
            .unwrap()
        };
        let ms = Duration::from_millis;
        let all = args([&a, &b, &c]);
        assert!(
            wait(&all, OWN, ms(20), ms(100))
                .unwrap_err()
                .contains("do not hear")
        );
        healed.store(true, Ordering::Relaxed);
        assert_eq!(wait(&all, OWN, ms(20), ms(100)), Ok(()));
        let foreign = Args {
            snapshot: Some(15),
            ..all.clone()
        };
        let err = wait(&foreign, OWN, ms(20), ms(100)).unwrap_err();
        assert!(err.contains("needs a new installation"), "{err}");
        // C's slot answers as a learner, or not at all.
        for third in [l.as_str(), "127.0.0.1:1"] {
            let err = wait(&args([&a, &b, third]), OWN, ms(20), ms(100)).unwrap_err();
            assert!(err.contains("no majority"), "{third}: {err}");
        }
    }

    // Voters that stay and lie more than the guard apart each lose their
    // majority as the one between them goes, so taking that one is refused,
    // of three voters and as strictly of five, where either side sees it.
    // One of the pair itself may go.
    #[test]
    fn staying_voters_that_do_not_verify_each_other_refuse_the_roll() {
        for config in ["ABC", "ABCDE"] {
            let n = config.len();
            let addrs: Vec<_> = config.chars().map(|v| format!("{v}:1")).collect();
            let args = Args::parse(&[
                "--rolling=engines".into(),
                format!("--engines={}", addrs.join(",")),
                format!("--voters={n}"),
            ])
            .unwrap();
            let mut pages: Vec<_> = config.chars().map(|v| page(v, config, config)).collect();
            assert_eq!(decide(&args, &pages, None), Ok(()));
            pages[0].as_mut().unwrap().voters[2].clock_within = false;
            let refused = decide(&args, &pages, None).unwrap_err();
            assert_eq!(refused, "A:1 and C:1 do not verify each other's clocks");
        }
        let args = Args::parse(&[
            "--rolling=witness",
            "--engines=A:1,B:1",
            "--witness=W:1",
            "--voters=3",
        ])
        .unwrap();
        let mut engines = [page('A', "ABW", "ABW"), page('B', "ABW", "ABW")];
        let witness = page('W', "ABW", "ABW");
        engines[0].as_mut().unwrap().voters[2].clock_within = false;
        assert_eq!(decide(&args, &engines, witness.as_ref()), Ok(()));
        engines[0].as_mut().unwrap().voters[1].clock_within = false;
        assert!(decide(&args, &engines, witness.as_ref()).is_err());
    }
}
