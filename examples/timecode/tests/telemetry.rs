//! What `process` publishes through the lane of a running singleton and of
//! a running replica set reaches the view streams. The function's own
//! binary declares no topic, so this one runs its engines itself.

mod process;

use std::net::TcpStream;
use std::process::Command;
use std::time::{Duration, Instant};
use std::{fs, thread};

use mfdk::__private::mfdk_describe::descriptor::{descriptor, lock, sha256};
use mfdk::__private::mfdk_describe::jcs;
use mfdk::__private::mfdk_describe::reduce::EntryPoints;
use mfdk::__private::mfdk_describe::tick::Entry;
use mfdk::{ApplyCtx, Component, Describe, Function, Outcome, Reject, Telemetry, Tick, Topic};
use mfdk_example_timecode::TcGen;
use process::{Booking, Engines, Set, free};
use serde_json::{Value, json};
use tungstenite::Message;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_mfdk-example-timecode")
}
const DIR: &str = env!("CARGO_MANIFEST_DIR");
const FLOW: &str = "3f2d1c6a-5b4e-4d7f-8a9b-0c1d2e3f4a5b";
const PORT: &str = "timecode";
const NAME: &str = "tc";

#[derive(Clone, Copy, Telemetry)]
struct Meters {
    tick: u64,
    level: [f32; 2],
}
const METERS: Topic<Meters> = Topic::new("meters");

/// The generator, which also publishes the index of each tick.
#[derive(Default)]
struct Metered(TcGen);

// Without `#[mfdk::function]`, whose test would hold this descriptor
// against the one the example commits.
impl Function for Metered {
    const NAME: &'static str = TcGen::NAME;
    const COMPUTE_VERSION: u32 = TcGen::COMPUTE_VERSION;
}

impl Entry for Metered {
    fn mfdk_process(&mut self, t: &mut Tick<'_>, p: &Self::Params) -> Outcome {
        self.process(t, p)
    }
}

impl EntryPoints for Metered {
    fn run_reduce(
        s: &mut Self::State,
        cmd: &Self::Command,
        ctx: &ApplyCtx<'_, Self::Config>,
    ) -> Result<(), Reject> {
        Self::reduce(s, cmd, ctx)
    }

    fn run_derive(s: &Self::State, config: &Self::Config) -> Self::Params {
        Self::derive(s, config)
    }
}

impl Component for Metered {
    type Config = <TcGen as Component>::Config;
    type Command = <TcGen as Component>::Command;
    type State = <TcGen as Component>::State;
    type Params = <TcGen as Component>::Params;

    fn describe(d: &mut Describe) {
        TcGen::describe(d);
        d.telemetry(METERS);
    }

    fn reduce(
        s: &mut Self::State,
        cmd: &Self::Command,
        ctx: &ApplyCtx<'_, Self::Config>,
    ) -> Result<(), Reject> {
        TcGen::reduce(s, cmd, ctx)
    }

    fn derive(s: &Self::State, config: &Self::Config) -> Self::Params {
        TcGen::derive(s, config)
    }

    fn process(&mut self, t: &mut Tick<'_>, p: &Self::Params) -> Outcome {
        let (tick, level) = (t.index(), [0.5, f32::NAN]);
        t.telemetry(METERS).publish(&Meters { tick, level });
        self.0.process(t, p)
    }
}

// The process of the test below, run by it alone.
#[test]
#[ignore = "a child process"]
fn metered() {
    if std::env::var_os("MFDK_DESCRIPTOR_DIGEST").is_some() {
        let _ = mfdk::run_pull::<Metered, _>(|pull, signal| {
            loop {
                let mut tick = pull.next_tick()?;
                tick.run(|t, p| signal.process(t, p))?;
                tick.commit();
            }
        });
    }
}

/// Starts [`metered`] on `b`, killed on drop; the address of its API.
fn start(b: &mut Booking) -> (Engines, String) {
    let descriptor = jcs::to_vec(&descriptor::<Metered>().unwrap()).unwrap();
    let pins = lock(&descriptor, &Default::default()).unwrap();
    fs::write(b.dir.join("lock.json"), pins.to_string()).unwrap();
    let api = free();
    b.set("MFDK_DESCRIPTOR_DIGEST", &sha256(&descriptor));
    b.set("MFDK_LOCK", &b.dir.join("lock.json").display().to_string());
    b.set("MFDK_API_LISTEN", &api);
    b.set("MFDK_AUTH_MODE", "off");
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .env_clear()
        .envs(b.env.iter().map(|(n, v)| (n, v)))
        .args(["metered", "--exact", "--ignored", "--nocapture"])
        .stdout(fs::File::create(b.dir.join("said")).unwrap());
    let (_, none) = std::sync::mpsc::channel();
    (Engines(vec![(child.spawn().unwrap(), none)]), api)
}

/// Two telemetry messages of the engine `b` runs in slot `slot`, at `api`,
/// each checked to name that slot and to hold the value of the tick its
/// time names on the 50/1 grid.
fn two(b: &Booking, api: &str, slot: usize) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(60);
    let topic = "telemetry:meters";
    loop {
        let said = || fs::read_to_string(b.dir.join("said")).unwrap();
        assert!(Instant::now() < deadline, "no telemetry, said:\n{}", said());
        thread::sleep(Duration::from_millis(100));
        let Ok(tcp) = TcpStream::connect(api) else {
            continue;
        };
        tcp.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let Ok((mut ws, _)) = tungstenite::client(format!("ws://{api}/api/v1/ws"), tcp) else {
            continue;
        };
        for m in [
            json!({"type": "hello", "v": 1, "topics": [topic]}),
            json!({"type": "credit", "topic": topic, "n": 2}),
        ] {
            ws.send(Message::text(m.to_string())).unwrap();
        }
        let mut got = Vec::new();
        while let Ok(m) = ws.read() {
            let Ok(m) = serde_json::from_str::<Value>(m.to_text().unwrap_or_default()) else {
                continue;
            };
            if m["type"] == "telemetry" {
                let (s, ns) = m["t"].as_str().unwrap().split_once(':').unwrap();
                let tick = s.parse::<u64>().unwrap() * 50 + ns.parse::<u64>().unwrap() / 20_000_000;
                assert_eq!(m["slot"], slot, "{m}");
                let value = json!({"tick": tick.to_string(), "level": [0.5, null]});
                assert_eq!(m["value"], value, "{m}");
                got.push(m);
            }
            if got.len() == 2 {
                return got;
            }
        }
    }
}

#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn a_running_singleton_streams_what_process_publishes() {
    let mut b = Booking::new("meters");
    let (_engine, api) = start(&mut b);
    let messages = two(&b, &api, 0);
    let get = |path| process::request("GET", &api, path, "").unwrap().1;
    let asyncapi: Value = serde_json::from_str(&get("/api/v1/asyncapi.json")).unwrap();
    let payload = &asyncapi["components"]["messages"]["replica.telemetry"]["payload"];
    let schema = jsonschema::draft202012::new(&payload["oneOf"][0]).unwrap();
    assert!(
        schema.is_valid(&messages[0]),
        "{} against {payload}",
        messages[0]
    );
}

#[test]
#[ignore = "needs the domain runtime at /opt/mxl"]
fn each_engine_of_a_running_set_streams_what_its_process_publishes() {
    let mut set = Set::new("meters", 3, false);
    let running: Vec<_> = set.engines.iter_mut().map(start).collect();
    for (slot, (b, (_, api))) in set.engines.iter().zip(&running).enumerate() {
        two(b, api, slot);
    }
}
