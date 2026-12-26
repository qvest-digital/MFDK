//! The recorder and the judgement through the domain runtime's
//! libmxl-monitoring, on a clock the tests set.

use mfdk_mxl::read::Failure;
use mfdk_rt::lane::Reason;
use mfdk_rt::schedule::{Profile, Timing};
use mfdk_time::Harness;
use mxl_sys::MXL_ERR_PERMISSION_DENIED;

use super::*;

const MS: u64 = 1_000_000;
/// The supervisor's poll.
const POLL: u64 = 10 * MS;
/// Off a second's boundary.
const START: u64 = 1_000_000_000 * SECOND + 300 * MS;
const IN: &str = "in";
const OUT: &str = "out";
const IN2: &str = "in2";
const OUT2: &str = "out2";

const FAILS: Found = Found::Failed(Failure::Late);

fn library() -> String {
    let runtime = std::env::var("MFDK_DOMAIN_RUNTIME").expect("MFDK_DOMAIN_RUNTIME");
    LIBMXL_MONITORING_PATH.replacen("/opt/mxl", &runtime, 1)
}

fn hz(numerator: i64, denominator: i64) -> Rate {
    Rate::new(numerator, denominator).unwrap()
}

/// A singleton's lane at `rate` of `block` indices a tick, its monitors and
/// the supervisor's loop over them. A second input and output report what
/// a test gives them, by default only the output its ticks.
struct Rig {
    monitors: Monitors,
    device: Device,
    registry: Registry,
    observed: Observed,
    schedule: Schedule<Harness>,
    domain: tempfile::TempDir,
    now: u64,
    tick: u64,
    clock: Option<bool>,
    filled: bool,
    /// In a set, with a `clock`: its id, the voting engines, what it told
    /// them last and what it heard.
    id: NodeId,
    engines: Vec<(NodeId, String)>,
    told: Vec<PortRecord>,
    heard: Vec<(NodeId, PortRecord)>,
}

/// The worst levels a run reported, of the input's and the output's monitor.
type Worst = [[u64; 5]; 2];
const ALL_HEALTHY: Worst = [[1, 1, 1, 0, 1]; 2];

impl Rig {
    fn new(rate: Rate, block: u64) -> Rig {
        Rig::of(rate, block, true, 0)
    }

    fn of(rate: Rate, block: u64, active: bool, ahead: u64) -> Rig {
        let timing = Timing {
            margin: 2 * MS,
            hold: 0,
            window: 0,
            compute: MS,
            jitter: 0,
        };
        let profile = Profile::Singleton;
        let mut schedule = Schedule::new(Harness, rate, block, 1, true, profile, timing).unwrap();
        schedule.write_ahead(ahead).unwrap();
        let registry = Registry::new();
        let port = |name: &str, sender, index| Monitored {
            name: name.into(),
            sender,
            index,
            samples: block > 1,
            flow: (active || sender).then(|| format!("{name}-0")),
            command: routes::command(if sender { "sender" } else { "receiver" }, name),
            series: series(&registry, name, sender),
        };
        let domain = tempfile::tempdir().unwrap();
        let ports = [
            port(IN, false, 0),
            port(IN2, false, 1),
            port(OUT, true, 0),
            port(OUT2, true, 1),
        ];
        let lib = open(&library()).unwrap();
        let monitors = Monitors::new(lib, ports.into(), domain.path().into(), true).unwrap();
        let ids = mfdk_nmos::Ids {
            seed: "s".into(),
            namespace: "n".into(),
            instance: "i".into(),
        };
        let ports = (
            &[IN, IN2].map(String::from)[..],
            &[OUT, OUT2].map(String::from)[..],
        );
        Rig {
            monitors,
            device: Device::new(&ids, "i n", ("f", "1"), ports, &[]),
            registry,
            observed: Observed::default(),
            schedule,
            domain,
            now: START,
            tick: schedule.tick_from(START),
            clock: None,
            filled: false,
            id: 1,
            engines: vec![(1, "0".into())],
            told: Vec::new(),
            heard: Vec::new(),
        }
    }

    /// Engine `id` of the set of `engines`, by slot from 0, at `now`.
    fn engine(id: NodeId, engines: &[NodeId], now: u64) -> Rig {
        let mut r = Rig::new(hz(50, 1), 1);
        (r.clock, r.monitors.singleton) = (Some(true), false);
        let slot = |(k, id): (usize, &NodeId)| (*id, k.to_string());
        (r.id, r.engines) = (id, engines.iter().enumerate().map(slot).collect());
        (r.now, r.tick) = (now, r.schedule.tick_from(now));
        r
    }

    /// What the lane reports of `tick`.
    fn reports(&self, tick: u64, found: Found, fate: Fate, digest: u64) -> Vec<Report> {
        let range = self.schedule.range(tick).unwrap();
        let read = Report::Read {
            input: 0,
            tick,
            from: range.start,
            to: range.end,
            rate: self.schedule.rate(),
            found,
        };
        let written = self.schedule.times(tick).unwrap().earliest;
        let tick = Report::Tick {
            tick,
            fate,
            digest,
            written,
        };
        vec![read, tick]
    }

    fn good(&self, tick: u64) -> Vec<Report> {
        self.reports(tick, Found::Good, Fate::Committed, 0)
    }

    /// Runs the supervisor's loop for `ns`, over what `lane` reports of
    /// each tick.
    fn run(&mut self, ns: u64, mut lane: impl FnMut(&Rig, u64) -> Vec<Report>) -> Worst {
        let mut worst = Worst::default();
        let end = self.now + ns;
        while self.now < end {
            self.now += POLL;
            self.monitors.follow(&self.observed);
            while self.schedule.times(self.tick).unwrap().earliest <= self.now {
                for r in lane(self, self.tick) {
                    let filled = || self.filled;
                    (self.monitors).report(&r, &self.schedule, filled, self.now, self.clock);
                }
                self.tick += 1;
            }
            let tick_ns = self.schedule.tick_ns();
            self.monitors.turn(tick_ns, self.now, self.clock);
            self.monitors.share(self.now, &self.engines, |own| {
                self.told = own;
                (self.id, self.heard.clone())
            });
            for (worst, name) in worst.iter_mut().zip([IN, OUT]) {
                let levels = self.levels(name);
                worst
                    .iter_mut()
                    .zip(levels)
                    .for_each(|(w, l)| *w = l.max(*w));
            }
        }
        worst
    }

    /// Runs well past the reporting delay after the start.
    fn healthy(&mut self) {
        let worst = self.run(6 * SECOND, |r, k| r.good(k));
        assert_eq!(worst[1], ALL_HEALTHY[1]);
    }

    /// `lane` for the first tick from here on, the rest good, until all of
    /// it was judged.
    fn once(&mut self, lane: impl Fn(&Rig, u64) -> Vec<Report>) {
        let first = self.tick;
        let merged = if self.clock.is_some() { 600 * MS } else { 0 };
        let judged = SECOND + 2 * self.schedule.tick_ns() + POLL + merged;
        self.run(judged, |r, k| match k == first {
            true => lane(r, k),
            false => r.good(k),
        });
    }

    /// Activates `flow` for a port from `at` on, or switches it off.
    fn activation(&mut self, name: &str, flow: Option<&str>, at: u64) {
        let role = if name == IN { "receiver" } else { "sender" };
        let args = json!({
            "params": {"master_enable": flow.is_some(), "transport_params": [{"mxl_flow_id": flow}]},
            "activation": {"mode": "activate_immediate"},
        });
        let command = routes::command(role, name);
        (self.observed).activate(&command, args.to_string().as_bytes(), at);
    }

    /// The library's target of a port's flow.
    fn target(&self, name: &str) -> String {
        let ports = self.monitors.ports();
        let p = ports.iter().find(|p| p.of.name == name).unwrap();
        let id = p.flow.snapshot().unwrap().target;
        // SAFETY: the library ends the id with a NUL.
        let id = unsafe { CStr::from_ptr(id.as_ptr().cast::<c_char>()) };
        id.to_string_lossy().into_owned()
    }

    fn path(name: &str) -> Vec<String> {
        let block = if [IN, IN2].contains(&name) {
            "receiver-monitors"
        } else {
            "sender-monitors"
        };
        ["root", block, name].map(String::from).into()
    }

    fn value(&self, name: &str, level: u16, index: u16) -> Value {
        let oid = self.device.oid(&Rig::path(name)).unwrap();
        let values = self.monitors.values(&self.device, &self.observed);
        self.device.get(oid, (level, index), &values).unwrap()
    }

    /// The overall, link, flow, clock and content status.
    fn levels(&self, name: &str) -> [u64; 5] {
        let ids = [(3, 1), (4, 1), (4, 4), (4, 7), (4, 11)];
        ids.map(|(level, index)| self.value(name, level, index).as_u64().unwrap())
    }

    /// The overall, link, flow, clock and content message.
    fn messages(&self, name: &str) -> [Option<String>; 5] {
        let ids = [(3, 2), (4, 2), (4, 5), (4, 8), (4, 12)];
        ids.map(|(level, index)| self.value(name, level, index).as_str().map(str::to_owned))
    }

    /// The transition counters of link, flow, clock and content.
    fn transitions(&self, name: &str) -> [u64; 4] {
        [3, 6, 9, 13].map(|index| self.value(name, 4, index).as_u64().unwrap())
    }

    /// The counters method `4m<method>` answers, by name.
    fn counters(&self, name: &str, method: u16) -> Vec<(String, u64)> {
        let all = (self.monitors).counters(&Rig::path(name), method, &self.observed);
        let of = |c: &Value| {
            (
                c["name"].as_str().unwrap().into(),
                c["value"].as_u64().unwrap(),
            )
        };
        all.iter().map(of).collect()
    }
}

/// A status and its text.
type Told = (u64, &'static str);

/// The value of counter `name`.
fn count(counters: &[(String, u64)], name: &str) -> u64 {
    counters.iter().find(|(n, _)| n == name).unwrap().1
}

// The exchange is asked for with the ports free: its holders wait for the
// commands, whose holders wait for the ports.
#[test]
fn the_exchange_is_never_asked_for_while_the_ports_are_held() {
    let monitors = Monitors::default();
    let mut free = false;
    monitors.share(STEP, &[], |_| {
        free = monitors.ports.try_lock().is_ok();
        (0, Vec::new())
    });
    assert!(free);
}

// Each thing a tick finds of an input, for one tick of a healthy flow,
// gives the connection and stream status and the texts the library has for
// it; the domain it does not concern stays healthy.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn each_outcome_of_a_read_has_its_status() {
    use Failure::*;
    let failed = Found::Failed;
    let cases: [(Found, Told, Told); 15] = [
        (Found::Good, (1, ""), (1, "")),
        (failed(Late), (3, "1 late read"), (1, "")),
        (failed(HeadBackwards), (3, "1 late read"), (1, "")),
        (failed(TooEarly), (3, "1 late read"), (1, "")),
        (failed(TooLate), (3, "1 grain lost"), (1, "")),
        (failed(Stale { found: 1 }), (3, "1 grain lost"), (1, "")),
        (failed(Invalid), (1, ""), (3, "1 grain invalid")),
        (
            failed(Partial { valid: 1, total: 2 }),
            (1, ""),
            (2, "1 grain incomplete"),
        ),
        (
            failed(Malformed { size: 1 }),
            (1, ""),
            (3, "1 grain wrong_size"),
        ),
        (Found::Refused, (1, ""), (3, "1 grain wrong_format")),
        (failed(FlowInvalid), (3, "flow went away 1 time"), (1, "")),
        (Found::NoFlow, (3, "flow went away 1 time"), (1, "")),
        (
            failed(BadRange { start: 1, end: 1 }),
            (3, "1 failed read"),
            (1, ""),
        ),
        (
            failed(Mxl(MXL_ERR_PERMISSION_DENIED)),
            (3, "1 failed read"),
            (1, ""),
        ),
        // The set's own decision, for one tick, takes nothing away.
        (Found::Unread, (1, ""), (1, "")),
    ];
    for (found, flow, content) in cases {
        let mut r = Rig::new(hz(50, 1), 1);
        r.healthy();
        r.once(|r, k| r.reports(k, found, Fate::Committed, 0));
        let worst = flow.0.max(content.0);
        assert_eq!(r.levels(IN), [worst, 1, flow.0, 0, content.0], "{found:?}");
        let told = |(level, text): Told| (level > 1).then(|| text.to_owned());
        let messages = r.messages(IN);
        assert_eq!(messages[2], told(flow), "{found:?}");
        assert_eq!(messages[4], told(content), "{found:?}");
        assert_eq!(messages[0], told(flow).or(told(content)), "{found:?}");
        assert_eq!(r.levels(OUT), ALL_HEALTHY[1], "{found:?}");
    }
}

// Each fate of a tick gives a sender its transmission and essence status:
// what was written without its input is no failed transmission, and what was
// not written is no essence.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn each_fate_of_a_tick_has_its_status() {
    let late = (2, "1 grain without input in time");
    let withheld = (3, "1 failed commit: 1 write_error");
    let fine = (1, "");
    let cases: [(Fate, u64, bool, Told, Told); 8] = [
        (Fate::Committed, 0, false, fine, fine),
        (Fate::Late, 0, false, fine, fine),
        (Fate::Committed, 7, false, fine, late),
        (Fate::Filled(Reason::Late), 0, false, fine, late),
        (
            Fate::Invalid,
            0,
            false,
            fine,
            (3, "1 grain of invalid input, invalid"),
        ),
        (Fate::Withheld(Reason::Fence), 0, false, withheld, fine),
        // Withheld for its input: one fault, not two.
        (Fate::Withheld(Reason::Degraded), 7, false, withheld, fine),
        (Fate::Committed, 0, true, fine, (2, "without input in time")),
    ];
    for (fate, digest, filled, flow, content) in cases {
        let mut r = Rig::new(hz(50, 1), 1);
        r.healthy();
        r.filled = filled;
        r.once(|r, k| r.reports(k, Found::Good, fate, digest));
        let worst = flow.0.max(content.0);
        assert_eq!(r.levels(OUT), [worst, 1, flow.0, 0, content.0], "{fate:?}");
        let messages = r.messages(OUT);
        for (message, (level, text)) in [(&messages[2], flow), (&messages[4], content)] {
            assert_eq!(message.is_some(), level > 1, "{fate:?} {message:?}");
            assert!(
                message.as_deref().unwrap_or("").ends_with(text),
                "{fate:?} {message:?}"
            );
        }
        assert_eq!(r.levels(IN), ALL_HEALTHY[0], "{fate:?}");
    }
}

// A failed write carries its status, and the commit its tick reports is not
// recorded on top of it, or the sender would read as transmitting. A write
// the lane reports late, after other ticks, takes nothing from those.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_failed_write_suppresses_its_ticks_commit() {
    let mut r = Rig::new(hz(50, 1), 1);
    r.healthy();
    let fails = |r: &Rig, k: u64| {
        let failed = Report::WriteFailed {
            output: 0,
            tick: k,
            status: MXL_ERR_PERMISSION_DENIED,
        };
        [vec![failed], r.good(k)].concat()
    };
    r.once(fails);
    assert_eq!(r.levels(OUT), [3, 1, 3, 0, 1]);
    let why = "1 failed commit: 1 permission_denied";
    assert_eq!(r.messages(OUT)[2].as_deref(), Some(why));
    assert_eq!(count(&r.counters(OUT, 1), "permission_denied"), 1);
    assert_eq!(count(&r.counters(OUT, 1), "write_error"), 0);
    assert_eq!(r.levels(IN), ALL_HEALTHY[0]);
    // Failing on, no commit is left to open the flow again.
    r.run(2 * SECOND, fails);
    let why = r.messages(OUT)[2].clone().unwrap();
    assert!(why.starts_with("flow permission_denied"), "{why}");
}

// A step away past the last instants of two ticks, whose writes both
// failed, reports the later one's failure ahead of both ticks: neither
// counts as a commit.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_failed_write_suppresses_the_commit_of_the_tick_before() {
    let mut r = Rig::new(hz(50, 1), 1);
    r.healthy();
    r.run(3 * SECOND, |r, k| {
        let mut reports = r.reports(k, Found::Good, Fate::Filled(Reason::Late), 0);
        if k % 2 == 0 {
            let status = MXL_ERR_PERMISSION_DENIED;
            let (output, tick) = (0, k + 1);
            reports.insert(
                0,
                Report::WriteFailed {
                    output,
                    tick,
                    status,
                },
            );
        }
        reports
    });
    let why = r.messages(OUT)[2].clone().unwrap();
    assert!(why.starts_with("flow permission_denied"), "{why}");
}

// What one port reports is no other port's of its kind.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_report_is_of_its_own_port() {
    let mut r = Rig::new(hz(50, 1), 1);
    // The second input reads well, whatever the first one reports.
    let beside = |r: &Rig, k: u64, mut reports: Vec<Report>| {
        let mut read = r.good(k)[0];
        if let Report::Read { input, .. } = &mut read {
            *input = 1;
        }
        reports.insert(0, read);
        reports
    };
    r.run(6 * SECOND, |r, k| beside(r, k, r.good(k)));
    r.once(|r, k| {
        let failed = Report::WriteFailed {
            output: 0,
            tick: k,
            status: MXL_ERR_PERMISSION_DENIED,
        };
        let late = r.reports(k, FAILS, Fate::Committed, 0);
        beside(r, k, [vec![failed], late].concat())
    });
    for (name, other) in [(IN, IN2), (OUT, OUT2)] {
        assert_eq!(r.levels(name)[2], 3, "{name}");
        assert_eq!(r.transitions(other), [0; 4], "{other}");
    }
}

// An input is judged at the rate of its own indices: one of 25 Hz in a
// lane of 50 is not there yet at a time the lane's rate puts long past.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_input_is_judged_at_its_own_rate() {
    let mut r = Rig::of(hz(50, 1), 1, true, 24 * MS);
    let at_25 = |r: &Rig, k: u64, found| {
        let mut reports = r.reports(k, found, Fate::Committed, 0);
        if let Report::Read { from, to, rate, .. } = &mut reports[0] {
            (*from, *to, *rate) = (k / 2, k / 2 + 1, hz(25, 1));
        }
        reports
    };
    r.run(6 * SECOND, |r, k| at_25(r, k, Found::Good));
    if r.tick % 2 == 1 {
        r.run(20 * MS, |r, k| at_25(r, k, Found::Good));
    }
    let first = r.tick;
    r.run(2 * SECOND, |r, k| {
        at_25(r, k, if k == first { FAILS } else { Found::Good })
    });
    assert_eq!(count(&r.counters(IN, 2), "too_early"), 0);
    assert_eq!(count(&r.counters(IN, 1), "skipped"), 1);
}

// Content that is wrong stays so while nothing more arrives: the library
// then has nothing new to say of it, which is no recovery.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn wrong_content_stays_until_other_content_arrives() {
    let mut r = Rig::new(hz(50, 1), 1);
    r.healthy();
    r.run(2 * SECOND, |r, k| {
        r.reports(k, Found::Refused, Fate::Committed, 0)
    });
    assert_eq!(r.levels(IN)[4], 3);
    r.run(6 * SECOND, |r, k| vec![r.good(k)[1]]);
    assert_eq!(r.levels(IN)[4], 3);
}

/// A domain that took `judged`, one a second from second 0, with a delay
/// of 3 s, and the level reported after each.
fn taken(d: &mut Domain, from: u64, judged: &[(u8, &str)]) -> Vec<u8> {
    let take = |(at, (level, cause)): (u64, &(u8, &str))| {
        let cause = (*level > HEALTHY).then(|| (*cause).to_owned());
        d.take(at * SECOND, 3 * SECOND, (*level, cause), false);
        d.level
    };
    (from..).zip(judged).map(take).collect()
}

// A recovery stops at each level that held for the delay, not only at the
// one judged now.
#[test]
fn a_recovery_goes_by_the_level_that_held() {
    let mut d = Domain {
        level: HEALTHY,
        ..Default::default()
    };
    let (bad, partial, good) = ((3, "bad"), (2, "partial"), (1, ""));
    let judged = [bad, partial, partial, good, good, good, good];
    assert_eq!(taken(&mut d, 0, &judged), [3, 3, 3, 3, 2, 2, 1]);
    assert_eq!(d.transitions, 1);
}

// The same fault, back before the recovery is over, is told again though
// a reset cleared its message.
#[test]
fn a_fault_that_returns_after_a_reset_is_told_again() {
    let mut d = Domain {
        level: HEALTHY,
        ..Default::default()
    };
    let (bad, partial, good) = ((3, "bad"), (2, "partial"), (1, ""));
    assert_eq!(
        taken(&mut d, 0, &[bad, partial, partial, good, good]),
        [3, 3, 3, 3, 2]
    );
    assert_eq!(d.message.as_deref(), Some("bad"));
    (d.transitions, d.message) = (0, None);
    assert_eq!(taken(&mut d, 5, &[bad]), [3]);
    assert_eq!((d.message.as_deref(), d.transitions), (Some("bad"), 1));
}

// Ticks that were never computed are lost to the receiver, each of them,
// and one failure of the sender.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_gap_is_lost_units_and_a_failed_commit() {
    for (rate, block, lost) in [(hz(50, 1), 1, 4), (hz(48000, 1), 480, 1920)] {
        let mut r = Rig::new(rate, block);
        r.healthy();
        r.once(|r, k| {
            let gap = Report::Gap { from: k - 4, to: k };
            [vec![gap], r.good(k)].concat()
        });
        assert_eq!(r.levels(IN)[2], 3);
        assert_eq!(count(&r.counters(IN, 1), "skipped"), lost);
        assert_eq!(count(&r.counters(OUT, 1), "write_error"), 1);
    }
}

// Healthy at every rate from 0.5 Hz to 120 Hz and for audio blocks, from the
// start on and without one transition; a flow that stops is unhealthy after
// a second and two of its own ticks, and one index lost or late at any of
// them is.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn thresholds_follow_the_rate() {
    let grains = [
        hz(1, 2),
        hz(1, 1),
        hz(24000, 1001),
        hz(25, 1),
        hz(30000, 1001),
        hz(50, 1),
        hz(60000, 1001),
        hz(60, 1),
        hz(100, 1),
        hz(120000, 1001),
        hz(120, 1),
    ];
    let blocks = [48, 480, 1024, 1920].map(|block| (hz(48000, 1), block));
    for (rate, block) in grains.map(|rate| (rate, 1)).into_iter().chain(blocks) {
        let at = format!("{rate:?} {block}");
        let mut r = Rig::new(rate, block);
        let tick_ns = r.schedule.tick_ns();
        let worst = r.run(20 * SECOND + 10 * tick_ns, |r, k| r.good(k));
        assert_eq!(worst, ALL_HEALTHY, "{at}");
        for name in [IN, OUT] {
            assert_eq!(r.transitions(name), [0; 4], "{at}");
        }
        r.once(|r, k| r.reports(k, FAILS, Fate::Withheld(Reason::Fence), 1));
        for name in [IN, OUT] {
            assert_eq!(r.levels(name)[2], 3, "{at} {name}");
            assert_eq!(r.transitions(name), [0, 1, 0, 0], "{at}");
        }
        // Judged healthy again, and for the delay past it.
        r.run(5 * SECOND + 4 * tick_ns, |r, k| r.good(k));
        for name in [IN, OUT] {
            assert_eq!(r.levels(name), ALL_HEALTHY[0], "{at} {name}");
        }
        // The second it stops in, a whole one, and the wait for a tick.
        r.run(2 * SECOND + 2 * tick_ns + POLL, |_, _| vec![]);
        let idle = ["read", "committed"].map(|v| format!("nothing {v} within the last second"));
        for (name, idle) in [IN, OUT].into_iter().zip(idle) {
            assert_eq!(r.levels(name)[2], 3, "{at} {name}");
            assert_eq!(r.messages(name)[2], Some(idle), "{at}");
        }
    }
}

// A lost index is late or lost to the counters by whether the tick was due
// past its media timestamp, in samples for audio.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_index_not_there_is_late_or_lost_by_its_due_time() {
    for (rate, block) in [(hz(50, 1), 1), (hz(60000, 1001), 1), (hz(48000, 1), 480)] {
        let tick_ns = Rig::new(rate, block).schedule.tick_ns();
        // Read within the tick, a grain's timestamp has passed and that of
        // the tick's last sample has not.
        let (late, lost) = if block == 1 { (1, 0) } else { (0, block) };
        for (ahead, late, lost) in [
            (0, 1, 0),
            (tick_ns / 2, late, lost),
            (tick_ns + 4 * MS, 0, block),
        ] {
            let mut r = Rig::of(rate, block, true, ahead);
            r.healthy();
            r.once(|r, k| r.reports(k, FAILS, Fate::Committed, 0));
            assert_eq!(r.levels(IN)[2], 3, "{rate:?} {ahead}");
            let got = (
                count(&r.counters(IN, 2), "too_early"),
                count(&r.counters(IN, 1), "skipped"),
            );
            assert_eq!(got, (late, lost), "{rate:?} {ahead}");
        }
    }
}

// In the reporting delay after the start the statuses are healthy whatever
// is judged, and then say so; a worse one is told at once, a better one
// once it held for the delay a controller set.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_reporting_delay_holds_the_start_and_a_recovery() {
    for delay in [None, Some(6)] {
        let mut r = Rig::new(hz(50, 1), 1);
        if let Some(d) = delay {
            (r.observed.properties).insert((Rig::path(IN), 3, 3), d.to_string());
        }
        let delay = delay.unwrap_or(3) * SECOND;
        let lost = |r: &Rig, k| r.reports(k, Found::NoFlow, Fate::Committed, 0);
        assert_eq!(r.run(delay - 2 * POLL, lost)[0], ALL_HEALTHY[0]);
        assert_eq!(r.transitions(IN), [0; 4]);
        r.run(SECOND + 100 * MS, lost);
        assert_eq!(r.levels(IN), [3, 1, 3, 0, 1]);
        assert_eq!(r.transitions(IN), [0, 1, 0, 0]);
        // Judged healthy at the latest two seconds from here, at the
        // earliest one: its first judgement still has the flow gone.
        r.run(delay, |r, k| r.good(k));
        assert_eq!(r.levels(IN)[2], 3);
        r.run(3 * SECOND, |r, k| r.good(k));
        assert_eq!(r.levels(IN), ALL_HEALTHY[0]);
        let message = r.messages(IN)[2].clone().unwrap();
        assert!(message.starts_with("Previously: "), "{message}");
        assert_eq!(r.transitions(IN), [0, 1, 0, 0]);
    }
}

// A reset leaves no count and no message from its entry on, before the
// supervisor took it over and after, and counts anew; the statuses stay.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_reset_counts_anew() {
    let mut r = Rig::new(hz(50, 1), 1);
    r.healthy();
    let aged = |r: &Rig, k| {
        let found = Found::Failed(Failure::TooLate);
        r.reports(k, found, Fate::Withheld(Reason::Fence), 1)
    };
    r.once(aged);
    let counted = |r: &Rig| {
        let lost = count(&r.counters(IN, 1), "skipped");
        let failed = count(&r.counters(OUT, 1), "write_error");
        (lost, failed, r.transitions(IN)[1], r.transitions(OUT)[1])
    };
    assert_eq!(counted(&r), (1, 1, 1, 1));
    for name in [IN, OUT] {
        r.observed.resets.insert(Rig::path(name), 5);
    }
    for _ in 0..2 {
        assert_eq!(counted(&r), (0, 0, 0, 0));
        assert_eq!(r.messages(IN), [const { None }; 5]);
        assert_eq!(r.levels(IN)[2], 3);
        r.run(POLL, |r, k| r.good(k));
    }
    r.run(6 * SECOND, |r, k| r.good(k));
    r.once(aged);
    assert_eq!(counted(&r), (1, 1, 1, 1));
    assert_eq!(r.messages(IN)[2].as_deref(), Some("1 grain lost"));
}

// A replica whose clock is not verified is unhealthy in that domain alone;
// a singleton uses no external synchronisation.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_clock_is_a_replicas_synchronization_status() {
    let mut r = Rig::new(hz(50, 1), 1);
    for name in [IN, OUT] {
        assert_eq!(r.value(name, 4, 10), "internal");
    }
    r.clock = Some(true);
    r.monitors.singleton = false;
    // The source of a set is not known, before the first judgement too.
    assert_eq!(r.value(IN, 4, 10), Value::Null);
    r.run(6 * SECOND, |r, k| r.good(k));
    assert_eq!(r.levels(IN), [1, 1, 1, 1, 1]);
    assert_eq!(r.value(IN, 4, 10), Value::Null);
    r.clock = Some(false);
    r.run(SECOND + 600 * MS, |r, k| r.good(k));
    for name in [IN, OUT] {
        assert_eq!(r.levels(name), [3, 1, 1, 3, 1]);
        assert_eq!(r.transitions(name), [0, 0, 1, 0]);
        let messages = r.messages(name);
        assert_eq!(
            messages[3].as_deref(),
            Some("engine 0: clock not verified in the set")
        );
        assert_eq!(messages[0], messages[3]);
    }
}

// The link is the MXL domain's directory: gone it is down, though mapped
// flows still read, and back it is up, though none reads yet.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_link_is_the_domain() {
    let mut r = Rig::new(hz(50, 1), 1);
    r.healthy();
    std::fs::remove_dir(r.domain.path()).unwrap();
    r.run(2 * SECOND, |r, k| r.good(k));
    for name in [IN, OUT] {
        assert_eq!(r.levels(name)[..2], [3, 3]);
        assert_eq!(
            r.messages(name)[1].as_deref(),
            Some("MXL domain unavailable")
        );
    }
    r.run(2 * SECOND, |r, k| {
        r.reports(k, Found::Unread, Fate::Committed, 1)
    });
    std::fs::create_dir(r.domain.path()).unwrap();
    r.run(5 * SECOND, |r, k| {
        r.reports(k, Found::Unread, Fate::Committed, 1)
    });
    assert_eq!(r.levels(IN)[..3], [3, 1, 3]);
    assert_eq!(r.levels(OUT)[..3], [2, 1, 1]);
}

// An inactive port has a link all the same: down while the domain is gone,
// whether it was switched off then or never had a flow, and up again once
// the domain is back. Its other statuses stay inactive.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_inactive_port_reports_its_link() {
    let mut r = Rig::of(hz(50, 1), 1, false, 0);
    r.healthy();
    std::fs::remove_dir(r.domain.path()).unwrap();
    r.run(3 * SECOND, |r, k| r.good(k));
    r.activation(OUT, None, r.now);
    r.run(6 * SECOND, |r, k| r.good(k));
    for name in [IN, OUT] {
        assert_eq!(r.levels(name), [0, 3, 0, 0, 0], "{name}");
        let why = r.messages(name)[1].clone();
        assert_eq!(why.as_deref(), Some("MXL domain unavailable"), "{name}");
    }
    std::fs::create_dir(r.domain.path()).unwrap();
    r.run(5 * SECOND, |r, k| r.good(k));
    for name in [IN, OUT] {
        assert_eq!(r.levels(name), [0, 1, 0, 0, 0], "{name}");
    }
}

// An input with no flow configured is inactive, whatever its ticks report.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_port_without_a_flow_is_inactive() {
    let mut r = Rig::of(hz(50, 1), 1, false, 0);
    let none = |r: &Rig, k| r.reports(k, Found::NoFlow, Fate::Committed, 0);
    let worst = r.run(6 * SECOND, none);
    assert_eq!(worst, [[0, 1, 0, 0, 0], ALL_HEALTHY[1]]);
    assert_eq!(r.messages(IN), [const { None }; 5]);
}

// A port switched off is inactive from its apply point on and not before,
// whatever its ticks go on reporting, and none of that counts; its link
// stays as it is.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_port_switched_off_is_inactive_at_once() {
    let mut r = Rig::new(hz(50, 1), 1);
    r.healthy();
    let at = r.now + SECOND / 2;
    for name in [IN, OUT] {
        r.activation(name, None, at);
    }
    r.run(at - r.now - POLL, |r, k| r.good(k));
    assert_eq!([r.levels(IN), r.levels(OUT)], ALL_HEALTHY);
    // The tick that starts there is reported once it is due.
    r.run(60 * MS, |r, k| r.good(k));
    let bad = |r: &Rig, k| r.reports(k, FAILS, Fate::Withheld(Reason::Fence), 1);
    for _ in 0..2 {
        for name in [IN, OUT] {
            assert_eq!(r.levels(name), [0, 1, 0, 0, 0]);
            assert_eq!(r.target(name), "");
            assert_eq!(r.transitions(name), [0; 4]);
        }
        assert_eq!(count(&r.counters(IN, 1), "skipped"), 0);
        assert_eq!(count(&r.counters(OUT, 1), "write_error"), 0);
        r.run(5 * SECOND, bad);
    }
}

// An activation connects the port to its flow, healthy at once and for the
// reporting delay, and counts anew unless a controller turned that off.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_activation_starts_the_port_over() {
    for auto_reset in [true, false] {
        for off in [true, false] {
            let mut r = Rig::new(hz(50, 1), 1);
            if !auto_reset {
                let id = (Rig::path(IN), 4, 14);
                r.observed.properties.insert(id, "false".into());
            }
            let aged =
                |r: &Rig, k| r.reports(k, Found::Failed(Failure::TooLate), Fate::Committed, 0);
            r.healthy();
            r.once(aged);
            let counted = |r: &Rig| (count(&r.counters(IN, 1), "skipped"), r.transitions(IN)[1]);
            assert_eq!(counted(&r), (1, 1));
            if off {
                r.activation(IN, None, r.now);
                r.run(SECOND, |r, k| r.good(k));
                assert_eq!(r.levels(IN), [0, 1, 0, 0, 0]);
                // Switching off resets nothing.
                assert_eq!(counted(&r), (1, 1));
            }
            assert_ne!(r.levels(IN)[2], 1);
            r.activation(IN, Some("in-1"), r.now);
            r.run(60 * MS, |r, k| {
                r.reports(k, Found::NoFlow, Fate::Committed, 0)
            });
            assert_eq!(r.target(IN), "in-1");
            assert_eq!(r.levels(IN), ALL_HEALTHY[0]);
            let kept = if auto_reset { (0, 0) } else { (1, 1) };
            assert_eq!(r.transitions(IN)[1], kept.1);
            assert_eq!(r.messages(IN)[2].is_none(), auto_reset);
            // The flow is not there: told only past the delay.
            let gone = |r: &Rig, k| r.reports(k, Found::NoFlow, Fate::Committed, 0);
            assert_eq!(r.run(3 * SECOND - 80 * MS, gone)[0], ALL_HEALTHY[0]);
            r.run(SECOND + 100 * MS, gone);
            assert_eq!(r.levels(IN), [3, 1, 3, 0, 1]);
            r.run(6 * SECOND, |r, k| r.good(k));
            assert_eq!(r.levels(IN), ALL_HEALTHY[0]);
            assert_eq!(r.transitions(IN)[1], kept.1 + 1);
            assert_eq!(r.levels(OUT), ALL_HEALTHY[1]);
        }
    }
}

// What the flow left behind lost in the second of the activation is not
// the new one's, also where no reporting delay hides it, and what the new
// one loses is told in its own unit.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_activation_is_not_judged_by_the_flow_before() {
    let mut r = Rig::new(hz(48000, 1), 480);
    (r.observed.properties).insert((Rig::path(IN), 3, 3), "0".into());
    r.healthy();
    let aged = |r: &Rig, k| r.reports(k, Found::Failed(Failure::TooLate), Fate::Committed, 0);
    r.run(100 * MS, aged);
    r.activation(IN, Some("in-1"), r.now);
    let worst = r.run(3 * SECOND, |r, k| r.good(k));
    assert_eq!(worst[0], ALL_HEALTHY[0]);
    r.once(aged);
    assert_eq!(r.messages(IN)[2].as_deref(), Some("480 samples lost"));
}

// An input without a configured flow is monitored once one is activated.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_activation_monitors_a_port_configured_without_a_flow() {
    let mut r = Rig::of(hz(50, 1), 1, false, 0);
    r.activation(IN, Some("in-1"), r.now);
    r.run(6 * SECOND, |r, k| r.reports(k, FAILS, Fate::Committed, 0));
    assert_eq!(r.levels(IN)[2], 3);
}

// A restarted engine finds its activation in the log, of long before its
// first tick, and monitors by it, not by the configuration.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_restart_keeps_the_activation() {
    let mut r = Rig::new(hz(50, 1), 1);
    r.activation(IN, Some("in-1"), START - 3600 * SECOND);
    r.activation(OUT, None, START - 3600 * SECOND);
    let gone = |r: &Rig, k| r.reports(k, Found::NoFlow, Fate::Committed, 0);
    r.run(POLL, gone);
    assert_eq!(r.target(IN), "in-1");
    assert_eq!(
        [r.levels(IN), r.levels(OUT)],
        [ALL_HEALTHY[0], [0, 1, 0, 0, 0]]
    );
    // The delay runs from the start of the process.
    assert_eq!(r.run(3 * SECOND - 2 * POLL, gone)[0], ALL_HEALTHY[0]);
    r.run(SECOND + 100 * MS, gone);
    assert_eq!(r.levels(IN)[2], 3);
}

// Without a tick to report, as while the lane is halted, an activation
// applies all the same, and a tick from before it changes nothing after.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_activation_applies_without_a_tick() {
    let mut r = Rig::new(hz(50, 1), 1);
    r.healthy();
    let last = r.tick - 1;
    r.activation(IN, None, r.now);
    r.run(100 * MS, |_, _| Vec::new());
    assert_eq!(r.levels(IN), [0, 1, 0, 0, 0]);
    for report in r.good(last) {
        (r.monitors).report(&report, &r.schedule, || false, r.now, None);
    }
    assert_eq!(r.target(IN), "");
    assert_eq!(r.levels(IN), [0, 1, 0, 0, 0]);
}

// The clock set back by an hour delays no judgement by one.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_clock_step_back_leaves_the_judgement_running() {
    let mut r = Rig::new(hz(50, 1), 1);
    r.healthy();
    r.now -= 3600 * SECOND;
    r.tick = r.schedule.tick_from(r.now);
    r.run(2 * SECOND, |r, k| r.good(k));
    r.once(|r, k| r.reports(k, Found::Refused, Fate::Committed, 0));
    assert_eq!(r.levels(IN), [3, 1, 1, 0, 3]);
    r.run(6 * SECOND, |r, k| r.good(k));
    assert_eq!(r.levels(IN), ALL_HEALTHY[0]);
}

// The series of a port are the statuses a controller reads of it, from the
// start on, after a judgement and after an activation, each under the name
// its specification has for it.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_series_follow_the_statuses() {
    let mut r = Rig::engine(1, &[1], START);
    let exported = |r: &Rig, monitor: &str, port: &str, domains: [&str; 5]| {
        let text = r.registry.render();
        assert_eq!(text.lines().filter(|l| !l.starts_with('#')).count(), 4 * 5);
        domains.map(|domain| {
            let labels = format!("port=\"{monitor}.{port}\",domain=\"{domain}\"");
            let series = format!("mfdk_nmos_monitor_status{{{labels}}} ");
            let line = text.lines().find_map(|l| l.strip_prefix(&series));
            line.unwrap_or_else(|| panic!("{series}: {text}"))
                .parse::<u64>()
                .unwrap()
        })
    };
    let check = |r: &Rig, input: [u64; 5], output: [u64; 5]| {
        assert_eq!([r.levels(IN), r.levels(OUT)], [input, output]);
        let sync = "external_synchronization";
        let of = ["overall", "link", "connection", sync, "stream"];
        assert_eq!(exported(r, "receiver", IN, of), input);
        let of = ["overall", "link", "transmission", sync, "essence"];
        assert_eq!(exported(r, "sender", OUT, of), output);
    };
    check(&r, ALL_HEALTHY[0], ALL_HEALTHY[1]);
    r.run(6 * SECOND, |r, k| r.good(k));
    r.once(|r, k| r.reports(k, Found::Refused, Fate::Withheld(Reason::Fence), 0));
    check(&r, [3, 1, 1, 1, 3], [3, 1, 3, 1, 1]);
    r.activation(IN, None, r.now);
    r.run(100 * MS, |r, k| r.good(k));
    check(&r, [0, 1, 0, 1, 0], [3, 1, 3, 1, 1]);
}

/// Runs the engines of a set side by side for `ns`, each hearing what the
/// others told last, over what `lane` reports of an engine's tick.
fn together(set: &mut [Rig], ns: u64, lane: impl Fn(&Rig, u64) -> Vec<Report>) {
    for _ in 0..ns / POLL {
        for k in 0..set.len() {
            let others = set.iter().filter(|r| r.id != set[k].id);
            let told = others.flat_map(|r| r.told.iter().map(|p| (r.id, p.clone())));
            set[k].heard = told.collect();
            set[k].run(POLL, &lane);
        }
    }
}

fn good(r: &Rig, k: u64) -> Vec<Report> {
    r.good(k)
}

/// A set past its reporting delay, the engine that counts not the first.
fn set() -> Vec<Rig> {
    let ids = [3, 1, 2];
    let mut set: Vec<_> = ids.iter().map(|id| Rig::engine(*id, &ids, START)).collect();
    together(&mut set, 6 * SECOND, good);
    for r in &set {
        assert_eq!([r.levels(IN), r.levels(OUT)], [[1; 5]; 2]);
        assert_eq!(r.transitions(IN), [0; 4]);
    }
    set
}

// One engine that covers for the others leaves the set partially healthy,
// whatever is wrong with them; without one it is as its best engine.
#[test]
fn an_engine_covers_for_the_others() {
    let cases: [(&[u8], u8); 9] = [
        (&[1, 1, 1], 1),
        (&[1, 3, 3], 2),
        (&[1, 2, 1], 2),
        (&[2, 3], 2),
        (&[2, 2], 2),
        (&[3, 3], 3),
        (&[3], 3),
        (&[0, 0], 0),
        (&[], 0),
    ];
    for (levels, status) in cases {
        let told: Vec<_> = levels.iter().map(|l| ("", *l, None)).collect();
        assert_eq!(merge(&told).0, status, "{levels:?}");
    }
    let told = [("0", 1, None), ("1", 3, Some("a")), ("2", 2, Some("b"))];
    let why = Some("engine 1: a, engine 2: b".to_owned());
    assert_eq!(merge(&told), (2, why));
}

// Whichever engine a controller reads, it reads the set: one engine without
// input is covered, all of them are not, and each fault is one transition.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn every_engine_reports_the_set() {
    let without = |ids: &'static [NodeId]| {
        move |r: &Rig, k| match ids.contains(&r.id) {
            true => r.reports(k, Found::NoFlow, Fate::Withheld(Reason::Fence), 1),
            false => r.good(k),
        }
    };
    let mut set = set();
    together(&mut set, 3 * SECOND, without(&[2]));
    for r in &set {
        assert_eq!([r.levels(IN), r.levels(OUT)], [[2, 1, 2, 1, 1]; 2]);
        assert_eq!([r.transitions(IN), r.transitions(OUT)], [[0, 1, 0, 0]; 2]);
        let why = r.messages(IN)[2].clone().unwrap();
        assert!(why.starts_with("engine 2: "), "{why}");
        assert!(
            !why.contains("engine 0") && !why.contains("engine 1"),
            "{why}"
        );
    }
    together(&mut set, 6 * SECOND, good);
    together(&mut set, 3 * SECOND, without(&[1, 2, 3]));
    for r in &set {
        assert_eq!([r.levels(IN), r.levels(OUT)], [[3, 1, 3, 1, 1]; 2]);
        assert_eq!([r.transitions(IN), r.transitions(OUT)], [[0, 2, 0, 0]; 2]);
    }
}

// Engines that merge at different instants, as one whose host stalls does,
// count a fault and a lost unit once all the same.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_fault_counts_once_over_engines_out_of_step() {
    let mut set = set();
    for (k, r) in set.iter_mut().enumerate() {
        r.run(k as u64 * 200 * MS, good);
    }
    let first = set[2].tick;
    together(&mut set, 4 * SECOND, |r, k| match (r.id, k == first) {
        (2, true) => r.reports(k, Found::Failed(Failure::TooLate), Fate::Committed, 1),
        _ => r.good(k),
    });
    for r in &set {
        assert_eq!(r.transitions(IN), [0, 1, 0, 0], "engine {}", r.id);
        assert_eq!(count(&r.counters(IN, 1), "skipped"), 1, "engine {}", r.id);
    }
}

// Two engines that lose different units in one second read unhealthy while
// neither has all of them, though the set does; a third that has them covers.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn losses_are_merged_by_the_second_not_by_the_unit() {
    for (losing, status) in [(2, 2), (3, 3)] {
        let mut set = set();
        let first = set[0].tick;
        together(&mut set, 3 * SECOND, |r, k| {
            match k == first + r.id && r.id <= losing {
                true => r.reports(k, Found::Failed(Failure::TooLate), Fate::Committed, 1),
                false => r.good(k),
            }
        });
        for r in &set {
            assert_eq!(r.levels(IN)[2], status);
            assert_eq!(count(&r.counters(IN, 1), "skipped"), losing);
        }
    }
}

// An engine that is gone is a link down and nothing else, until another
// takes its slot or it leaves the configuration.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_engine_gone_is_a_link_down() {
    let mut set = set();
    set.pop();
    together(&mut set, 3 * SECOND, good);
    for r in &set {
        assert_eq!(r.levels(IN), [2, 2, 1, 1, 1]);
        assert_eq!(r.transitions(IN), [1, 0, 0, 0]);
        let why = Some("engine 2: does not report".to_owned());
        assert_eq!([&r.messages(IN)[0], &r.messages(IN)[1]], [&why; 2]);
    }
    let now = set[0].now;
    set.push(Rig::engine(4, &[3, 1, 4], now));
    for r in &mut set {
        r.engines = vec![(3, "0".into()), (1, "1".into()), (4, "2".into())];
    }
    together(&mut set, 5 * SECOND, good);
    for r in &set {
        assert_eq!(r.levels(IN), [1; 5]);
        assert_eq!(r.transitions(IN), [1, 0, 0, 0], "engine {}", r.id);
    }
}

// The counters and transitions of a set go on when the engine that counts
// is lost, and an engine started again, whose own begin at 0, answers with
// the set's: also as the one that counts, under a setting changed since the
// activation, and once every engine was replaced.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn the_counters_outlive_their_engines() {
    let late = |r: &Rig, k: u64| match k.is_multiple_of(50) {
        true => {
            let found = Found::Failed(Failure::TooLate);
            r.reports(k, found, Fate::Withheld(Reason::Fence), 1)
        }
        false => r.good(k),
    };
    let read = |r: &Rig| {
        let lost = count(&r.counters(IN, 1), "skipped");
        let failed = count(&r.counters(OUT, 1), "write_error");
        [lost, failed, r.transitions(IN)[1], r.transitions(OUT)[1]]
    };
    for auto_reset in [true, false] {
        let mut set = set();
        let activated = set[0].now;
        let id = (Rig::path(IN), 4, 14);
        for r in &mut set {
            if !auto_reset {
                r.observed.properties.insert(id.clone(), "false".into());
            }
            r.activation(IN, Some("in-1"), activated);
        }
        together(&mut set, 5 * SECOND, late);
        together(&mut set, 6 * SECOND, good);
        for r in &mut set {
            r.observed.properties.remove(&id);
        }
        let mut before = read(&set[0]);
        assert_eq!([before[0], before[2]], [3 * 5, 1]);
        for id in [1, 3, 2] {
            let k = set.iter().position(|r| r.id == id).unwrap();
            set.remove(k);
            together(&mut set, 300 * MS, good);
            for r in &set {
                assert_eq!(read(r), before, "engine {} without {id}", r.id);
            }
            let mut again = Rig::engine(id, &[3, 1, 2], set[0].now);
            again.activation(IN, Some("in-1"), activated);
            set.insert(k, again);
            together(&mut set, 2 * SECOND, late);
            together(&mut set, 6 * SECOND, good);
            let after = read(&set[k]);
            let grown = [6, 6, 1, 1].iter().zip(before).map(|(more, n)| more + n);
            assert_eq!(after.to_vec(), grown.collect::<Vec<_>>());
            for r in &set {
                assert_eq!(read(r), after, "engine {} after {id}", r.id);
            }
            before = after;
        }
    }
}

// A reset and an activation start the set's counters over on every engine,
// whichever of them learns of it first, and nothing from before comes back.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_reset_reaches_the_sets_counters() {
    let late = |r: &Rig, k| r.reports(k, Found::Failed(Failure::TooLate), Fate::Committed, 1);
    for first in 0..3 {
        for reset in [true, false] {
            let mut set = set();
            together(&mut set, 2 * SECOND, late);
            assert!(count(&set[0].counters(IN, 1), "skipped") > 0);
            let at = set[0].now;
            let apply = |r: &mut Rig| match reset {
                true => {
                    r.observed.resets.insert(Rig::path(IN), at);
                }
                false => r.activation(IN, Some("in-1"), at),
            };
            apply(&mut set[first]);
            together(&mut set, 250 * MS, good);
            set.iter_mut().for_each(apply);
            together(&mut set, 5 * SECOND, good);
            for r in &set {
                let counted = (count(&r.counters(IN, 1), "skipped"), r.transitions(IN));
                assert_eq!(counted, (0, [0; 4]), "{first} {reset}, engine {}", r.id);
            }
        }
    }
}

// An engine started again on a store behind the set's log hears the set's
// total before it reads the reset that total counts from, or an earlier one.
// The reset is no new one: no engine's counters start over.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn a_reset_read_late_keeps_the_sets_counters() {
    let late = |r: &Rig, k| r.reports(k, Found::Failed(Failure::TooLate), Fate::Committed, 1);
    for activated in [false, true] {
        let mut set = set();
        let at = set[0].now;
        for r in &mut set {
            r.observed.resets.insert(Rig::path(IN), at);
        }
        together(&mut set, SECOND, good);
        let activation = set[0].now;
        if activated {
            for r in &mut set {
                r.activation(IN, Some("in-1"), activation);
            }
        }
        together(&mut set, 5 * SECOND, late);
        together(&mut set, 5 * SECOND, good);
        let before = count(&set[0].counters(IN, 1), "skipped");
        assert!(before > 0);
        set.remove(0);
        together(&mut set, 3 * SECOND, good);
        set.insert(0, Rig::engine(3, &[3, 1, 2], set[0].now));
        together(&mut set, 300 * MS, good);
        set[0].observed.resets.insert(Rig::path(IN), at);
        if activated {
            set[0].activation(IN, Some("in-1"), activation);
        }
        together(&mut set, 5 * SECOND, good);
        for r in &set {
            let counted = count(&r.counters(IN, 1), "skipped");
            assert_eq!(counted, before, "{activated}, engine {}", r.id);
        }
    }
}

// An engine that brought an activation into force reports the new flow: what
// the others still judge of the one before is not its fault.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn records_from_before_an_activation_do_not_count() {
    let dead = |r: &Rig, k| r.reports(k, Found::NoFlow, Fate::Committed, 1);
    let mut set = set();
    together(&mut set, 3 * SECOND, dead);
    assert!(set.iter().all(|r| r.levels(IN)[2] == 3));
    let at = set[0].now;
    set[0].activation(IN, Some("in-1"), at);
    together(&mut set, 2 * SECOND, |r, k| match r.id {
        3 => r.good(k),
        _ => dead(r, k),
    });
    assert_eq!(set[0].levels(IN), [1; 5]);
    assert_eq!(set[0].transitions(IN), [0; 4]);
}

// An engine just started reports no link down for one it has not heard yet.
#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn an_engine_just_started_waits_for_the_others() {
    let mut set = set();
    let quiet = set.pop().unwrap();
    set[0] = Rig::engine(3, &[3, 1, 2], set[0].now);
    together(&mut set, 2 * SECOND, good);
    assert_eq!(set[0].levels(IN), [1; 5]);
    // The one that was running all along misses it.
    assert_eq!(set[1].levels(IN)[1], 2);
    drop(quiet);
    together(&mut set, 3 * SECOND, good);
    assert_eq!(set[0].levels(IN)[1], 2);
}

// Without the library a process that serves IS-12 does not start, and one
// that does not never looks for it.
#[test]
fn a_process_that_serves_is12_needs_the_library() {
    let start = |is04, is12, instance: &str| {
        let descriptor = json!({"nmos": {"is04": is04, "is12": is12}});
        let var = |name: &str| (name == "MFDK_NMOS_INSTANCE").then(|| instance.to_owned());
        needed(&descriptor, var, "/nonexistent/libmxl-monitoring.so")
    };
    let refused = start(true, true, "mixer").err().unwrap();
    assert_eq!(refused.code, crate::exit::REFUSED);
    let why = "libmxl-monitoring at /nonexistent/libmxl-monitoring.so: ";
    assert!(refused.message.starts_with(why), "{}", refused.message);
    for (is04, is12, instance) in [
        (true, false, "mixer"),
        (false, true, "mixer"),
        (true, true, ""),
    ] {
        assert!(start(is04, is12, instance).unwrap().is_none());
    }
}

/// The library alone, without what this module adds to it.
mod gaps {
    use super::*;

    /// A flow at `rate` and the library's status of its connection and
    /// stream between two calls of `judged`.
    struct Raw(Flow, Snapshot);

    impl Raw {
        fn new(sender: bool, rate: Rate) -> Raw {
            let mut f = Flow::new(&Arc::new(open(&library()).unwrap()), "flow", sender).unwrap();
            f.format(false, rate);
            let start = f.snapshot().unwrap();
            Raw(f, start)
        }

        fn at(&mut self, now: u64) -> &mut Flow {
            self.0.clock.store(now, Ordering::Relaxed);
            &mut self.0
        }

        fn judged(&mut self) -> [Level; 2] {
            let now = self.0.snapshot().unwrap();
            let s = self.0.judge(&self.1, &now).unwrap();
            self.1 = now;
            [&s.connection, &s.stream].map(|d| level(d).unwrap_or((0, None)))
        }
    }

    // Gap 1: no outcome says that a tick was withheld. Left out it is not
    // seen at all, so it is recorded as a failed write of an unknown error.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn a_withheld_tick_has_no_outcome() {
        let mut raw = Raw::new(true, hz(50, 1));
        for k in (0..50).filter(|k| *k != 20) {
            raw.at(START + k * 20 * MS).write(MXL_STATUS_OK, k, 1);
        }
        assert_eq!(raw.judged()[0], (HEALTHY, None));
        raw.at(START + SECOND).write(MXL_ERR_UNKNOWN, 50, 1);
        raw.at(START + SECOND).write(MXL_STATUS_OK, 51, 1);
        let why = Some("1 failed commit: 1 write_error".into());
        assert_eq!(raw.judged()[0], (UNHEALTHY, why));
        // ok, input late, invalid input, permission, space, error.
        assert_eq!(MXL_MONITORING_WRITE_COUNT, 6, "an outcome was added");
    }

    // Gap 2: an index read ahead of its media timestamp cannot be late.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn an_index_ahead_of_its_timestamp_is_never_late() {
        let rate = hz(50, 1);
        let k = Harness.index_at(rate, START);
        let media = Harness.time_of(rate, k);
        for (now, want) in [
            (media - MS, HEALTHY),
            (media, HEALTHY),
            (media + 1, UNHEALTHY),
        ] {
            let mut raw = Raw::new(false, rate);
            raw.at(media - 20 * MS).read(MXL_STATUS_OK, k - 1, 1);
            raw.at(now).read(MXL_ERR_OUT_OF_RANGE_TOO_EARLY, k, 1);
            assert_eq!(raw.judged()[0].0, want, "{}", now as i64 - media as i64);
        }
    }

    // Gap 3: a tick committed without its input is either no commit, or
    // with the commit recorded no worse than partially healthy, though no
    // tick had an input.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn a_sender_that_only_fills_is_partially_healthy_at_worst() {
        let mut raw = Raw::new(true, hz(50, 1));
        raw.at(START).write(MXL_STATUS_OK, 0, 1);
        raw.judged();
        (1..=60).for_each(|k| raw.at(START + k * 20 * MS).input_late(k, 1));
        let [transmission, essence] = raw.judged();
        let why = "nothing committed within the last second";
        assert_eq!(transmission, (UNHEALTHY, Some(why.into())));
        assert_eq!(essence.0, UNHEALTHY);
        for k in 61..=120 {
            raw.at(START + k * 20 * MS).write(MXL_STATUS_OK, k, 1);
            raw.0.input_late(k, 1);
        }
        let why = "60 grains without input in time";
        assert_eq!(raw.judged(), [(HEALTHY, None), (2, Some(why.into()))]);
    }

    // Gap 4: a flow is dead a second after its last index, whatever its
    // rate.
    #[test]
    #[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
    fn a_flow_slower_than_1_hz_reads_dead_between_two_grains() {
        let mut raw = Raw::new(false, hz(1, 2));
        raw.at(START).read(MXL_STATUS_OK, 1, 1);
        raw.at(START + SECOND - 1);
        assert_eq!(raw.judged()[0], (HEALTHY, None));
        raw.at(START + SECOND);
        let why = "nothing read within the last second";
        assert_eq!(raw.judged()[0], (UNHEALTHY, Some(why.into())));
    }
}
