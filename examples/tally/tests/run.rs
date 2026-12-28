//! A replicated map survives the loss of an engine's local store.
#[path = "../../timecode/tests/process/mod.rs"]
mod process;

use mfdk::{Envelope, EnvelopeWriter};
use mfdk_mxl::domain::Domain;
use mfdk_mxl::flow::{Essence, FlowDef, Format};
use mfdk_mxl::member_flow_id;
use mfdk_time::{IndexMath, Mxl, Rate};
use mxl_sys::{LIBMXL_PATH, Libmxl};
use process::{Restarting, Set, copied};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::Path;
use std::process::Stdio;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_mfdk-example-tally")
}
const DIR: &str = env!("CARGO_MANIFEST_DIR");
const FLOW: &str = "8e0f3c52-6a1d-4b7e-9c24-5d8a1f3e6b90";
const SOURCE: &str = "5c1e8a37-9d2f-4b60-a7c3-1e4f6b8d0a29";
const PORT: &str = "tally";
const NAME: &str = "tally";
const LIMIT: Duration = Duration::from_secs(30);

fn rate() -> Rate {
    Rate::new(50, 1).unwrap()
}

/// Fails unless the engine serves its UI at `/` under the declared policy.
fn page(addr: &str) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(LIMIT)).unwrap();
    write!(
        stream,
        "GET / HTTP/1.1\r\nhost: api\r\nconnection: close\r\n\r\n"
    )
    .unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
    assert!(
        reply.contains("content-security-policy: default-src 'none'; frame-"),
        "{reply}"
    );
    assert!(
        reply.ends_with(include_str!("../web/index.html")),
        "{reply}"
    );
}

/// Maps cue 7 to tally 3 and waits for the output flow consumers read:
/// whether that flow carries it, and the TAI instant it applied at. Each
/// call sends the same command under one key, so one that got no answer from
/// an engine that ended is sent again.
fn map_cue(addr: &str) -> (bool, u64) {
    let deadline = Instant::now() + LIMIT;
    let body = r#"{"args":{"cue":7,"tally":3}}"#;
    let send = || -> std::io::Result<String> {
        let mut stream = TcpStream::connect(addr)?;
        stream.set_read_timeout(Some(LIMIT))?;
        write!(
            stream,
            "POST /api/v1/commands/map_cue?wait=observed HTTP/1.1\r\n\
             host: api\r\nconnection: close\r\nidempotency-key: map7\r\n\
             content-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        )?;
        let mut reply = String::new();
        stream.read_to_string(&mut reply)?;
        Ok(reply)
    };
    loop {
        let reply = match send() {
            Ok(reply) if !reply.is_empty() => reply,
            gone => {
                assert!(Instant::now() < deadline, "no answer: {gone:?}");
                thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        match reply.split_whitespace().nth(1) {
            Some(status @ ("200" | "202")) => {
                let (_, record) = reply.split_once("\r\n\r\n").unwrap();
                let record: serde_json::Value = serde_json::from_str(record).unwrap();
                if record["status"] == "scheduled" && Instant::now() < deadline {
                    continue;
                }
                assert_eq!(record["status"], "applied", "{record}");
                assert_eq!(record["observed"], status == "200", "{record}");
                let at = record["activation"]["activation_time"].as_str().unwrap();
                let (s, ns) = at.split_once(':').unwrap();
                let at = s.parse::<u64>().unwrap() * 1_000_000_000 + ns.parse::<u64>().unwrap();
                return (status == "200", at);
            }
            Some("409" | "503") if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(50))
            }
            _ => panic!("{reply}"),
        }
    }
}

// Compare complete grains at a common index after the restart, so stale
// slots left by the previous writer cannot satisfy the check.
fn agree(dir: &Path, first: u64, mapped: bool) -> u64 {
    // SAFETY: the path holds the domain runtime's libmxl.
    let lib = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let domain = Domain::open(&lib, dir).unwrap();
    let readers = [0, 1, 2].map(|slot| {
        domain
            .reader(&member_flow_id(FLOW, slot), Format::Data, rate())
            .unwrap()
    });
    let deadline = Instant::now() + LIMIT;
    loop {
        let head = readers.iter().map(|r| r.head().unwrap()).min().unwrap();
        for index in first.max(head.saturating_sub(12))..=head {
            let Some(grains) = readers
                .iter()
                .map(|r| copied(r, index))
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            assert!(
                grains.windows(2).all(|pair| pair[0] == pair[1]),
                "tick {index}"
            );
            let changes = Envelope::read(&grains[0]).unwrap();
            if mapped && changes.is_empty() {
                continue;
            }
            if mapped {
                assert_eq!(changes.events().collect::<Vec<_>>(), [&[3, 1], &[3, 0]]);
            } else {
                assert!(changes.is_empty());
            }
            return index;
        }
        assert!(
            Instant::now() < deadline,
            "no common tally tick from {first}, head {head}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn flow(id: &str, label: &str) -> FlowDef {
    FlowDef {
        id: id.into(),
        label: label.into(),
        group_hint: format!("{label}:tally"),
        lateness: None,
        its_shift: Vec::new(),
        ordered_merge: false,
        rate: rate(),
        essence: Essence::Data { max_bytes: 4096 },
    }
}

/// Writes the cue source in the domain at `path` until `stop` closes, and
/// says when its flow exists.
fn source(path: &Path, ready: Sender<()>, stop: Receiver<()>) {
    // SAFETY: the path holds the domain runtime's libmxl.
    let lib = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let domain = Domain::open(&lib, path).unwrap();
    let mut writer = domain.grain_writer(&flow(SOURCE, "cues")).unwrap();
    let math = Mxl::new(&lib);
    let mut next = math.index_at(rate(), math.now());
    ready.send(()).unwrap();
    while matches!(
        stop.recv_timeout(Duration::from_millis(2)),
        Err(RecvTimeoutError::Timeout)
    ) {
        let ahead = math.index_at(rate(), math.now()) + 1;
        for i in next..ahead {
            let mut grain = writer.open(i).unwrap();
            let mut cues = EnvelopeWriter::start(grain.payload(), 2, 2);
            cues.push(&[7, 1]).unwrap();
            cues.push(&[7, 0]).unwrap();
            grain.commit().unwrap();
        }
        next = ahead;
    }
}

/// Writes the flow consumers read in the domain at `path` as a merge of
/// the set would, from engine 0's member flow, until `stop` closes. An
/// engine that starts again writes its flow anew, so it is opened each time.
fn merge(path: &Path, stop: Receiver<()>) {
    // SAFETY: the path holds the domain runtime's libmxl.
    let lib = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
    let domain = Domain::open(&lib, path).unwrap();
    let mut writer = domain.grain_writer(&flow(FLOW, "merged")).unwrap();
    let mut done = None;
    while let Err(RecvTimeoutError::Timeout) = stop.recv_timeout(Duration::from_millis(5)) {
        let Ok(member) = domain.reader(&member_flow_id(FLOW, 0), Format::Data, rate()) else {
            continue;
        };
        let Ok(head) = member.head() else {
            continue;
        };
        for index in done.map_or(head, |k| k + 1)..=head {
            let mut grain = writer.open(index).unwrap();
            match member.grain(index) {
                Ok(from) => {
                    grain.payload()[..from.payload.len()].copy_from_slice(from.payload);
                    grain.commit().unwrap();
                }
                Err(_) => grain.commit_invalid().unwrap(),
            }
            done = Some(index);
        }
    }
}

fn io() -> String {
    serde_json::json!([
        {"direction":"Input","port":"cues","type":"MxlFlow","id":SOURCE},
        {"direction":"Output","port":PORT,"type":"MxlFlow","id":FLOW}
    ])
    .to_string()
}

// A singleton starts on a path of its own, which serves the UI too, and
// answers a command that waits for the output once its flow holds the tick.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_singleton_serves_its_page() {
    let mut b = process::Booking::new("page");
    let addr = process::free();
    b.write("io.json", &io());
    b.set("MFDK_AUTH_MODE", "off");
    b.set("MFDK_API_LISTEN", &addr);
    let path = b.dir.join("mxl");
    thread::scope(|scope| {
        let (_stop, rx) = mpsc::channel();
        let (ready, started) = mpsc::channel();
        scope.spawn(move || source(&path, ready, rx));
        started.recv_timeout(LIMIT).unwrap();
        let mut child = b.command().stdout(Stdio::piped()).spawn().unwrap();
        let lines = process::lines(&mut child);
        // Ends the process with the test, a failed one too.
        let engine = process::Engines(vec![(child, lines)]);
        let deadline = Instant::now() + LIMIT;
        while TcpStream::connect(&addr).is_err() {
            assert!(
                Instant::now() < deadline,
                "no API at {addr}: {:?}",
                engine.0[0].1.try_iter().collect::<Vec<_>>()
            );
            thread::sleep(Duration::from_millis(20));
        }
        page(&addr);
        let (observed, at) = map_cue(&addr);
        assert!(observed);
        // SAFETY: the path holds the domain runtime's libmxl.
        let lib = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
        let domain = Domain::open(&lib, &b.dir.join("mxl")).unwrap();
        let out = domain.reader(FLOW, Format::Data, rate()).unwrap();
        assert!(out.head().unwrap() >= Mxl::new(&lib).index_at(rate(), at));
    });
}

// No budget exit makes two engines write different grains: beside one the
// test still fails at the first attempt, with the tick.
#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_wrong_grain_beside_a_budget_exit_fails_at_once() {
    let made = std::cell::Cell::new(0);
    let failed = catch_unwind(AssertUnwindSafe(|| {
        process::unstalled(|attempt| {
            made.set(attempt + 1);
            let set = Set::new(&format!("wrong-{attempt}"), 3, false);
            let _engines = process::Engines(vec![process::stand_in(&[process::BUDGET], "exit 1")]);
            let dir = set.dir.join("mxl");
            // SAFETY: the path holds the domain runtime's libmxl.
            let lib = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
            let domain = Domain::open(&lib, &dir).unwrap();
            let _writers = [0, 1, 2].map(|slot| {
                let id = member_flow_id(FLOW, slot);
                let mut writer = domain.grain_writer(&flow(&id, "member")).unwrap();
                let mut grain = writer.open(100).unwrap();
                let mut changes = EnvelopeWriter::start(grain.payload(), 2, 2);
                changes.push(&[3, u8::from(slot == 1)]).unwrap();
                grain.commit().unwrap();
                writer
            });
            agree(&dir, 100, true);
            Ok(())
        })
    }));
    let failed = failed.unwrap_err();
    assert_eq!(failed.downcast_ref::<String>().unwrap(), "tick 100");
    assert_eq!(made.get(), 1);
}

#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_fresh_engine_replays_the_map_and_writes_the_same_changes() {
    process::unstalled(|attempt| {
        let mut set = Set::new(&format!("remap-{attempt}"), 3, false);
        let addr = process::free();
        for engine in &mut set.engines {
            engine.write("io.json", &io());
            engine.set("MFDK_AUTH_MODE", "off");
            engine.set("MFDK_API_LISTEN", "127.0.0.1:0");
        }
        set.engines[0].set("MFDK_API_LISTEN", &addr);
        let dir = set.dir.join("mxl");
        thread::scope(|scope| {
            let (stop, rx) = mpsc::channel::<()>();
            let (ready, started) = mpsc::channel();
            let path = &dir;
            scope.spawn(move || source(path, ready, rx));
            started.recv_timeout(LIMIT).unwrap();
            let (engines, _) = set.start();
            let before = agree(&dir, 0, false);
            page(&addr);
            // A host that stalls longer than the command's lead brings it to
            // an engine past its apply point. Where another applied it in
            // time, that engine diverged: it leaves to resync and starts again.
            let mut run = Restarting::from_engines(&set, engines).resyncs();
            let map = |run: &mut Restarting| {
                let answer = scope.spawn(|| map_cue(&addr));
                while !answer.is_finished() {
                    run.tend();
                    thread::sleep(Duration::from_millis(10));
                }
                answer.join().unwrap_or_else(|e| resume_unwind(e)).0
            };
            // The engines read the merged flow, not their member flows, which
            // carry the command before the merged one is there.
            assert!(!map(&mut run), "answered from the engine's own commits");
            run.join_and_commit_alike(&[], 0);
            let (merging, rx) = mpsc::channel();
            scope.spawn(move || merge(path, rx));
            // Engines that start again keep the merged flow back for longer
            // than one request waits.
            let deadline = Instant::now() + LIMIT;
            while !map(&mut run) {
                assert!(Instant::now() < deadline, "the merged flow lacks it");
            }
            drop(merging);
            // An engine whose reduction differs diverges as well, but at every
            // attempt, so one with a resync proves nothing.
            if run.exits.iter().any(|(_, code)| *code == Some(75)) {
                return Err(format!("engines exited {:?}", run.exits));
            }
            agree(&dir, before + 1, true);
            // The replacement takes the map command from the log without a
            // resync. It can still exit past its catch-up budget, and where
            // another engine does, that one replays the map too. No command
            // is on its way now, so an engine that diverges fails the test.
            let mut run = Restarting::from_engines(&set, run.engines);
            run.restart_slot(2, true, false);
            if run.exits.iter().any(|(slot, _)| *slot != 2) {
                return Err(format!("engines exited {:?}", run.exits));
            }
            // SAFETY: the path holds the domain runtime's libmxl.
            let lib = unsafe { Libmxl::new(LIBMXL_PATH) }.unwrap();
            let domain = Domain::open(&lib, &dir).unwrap();
            let head = domain
                .reader(&member_flow_id(FLOW, 2), Format::Data, rate())
                .unwrap()
                .head()
                .unwrap();
            agree(&dir, head + 1, true);
            run.engines.end();
            drop(stop);
            Ok(())
        })
    });
}
