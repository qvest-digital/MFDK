use super::*;
use crate::common::{
    MS, Set, formed,
    function::{Config, Counter, entry},
};
use crate::reducer::Reducer;
use crate::test_support::{Dir, libmxl};
use crate::verifier::tests::{def, video};
use mfdk_describe::describe::{Audio, Domain as Port, Fill, In, Video};
use mfdk_describe::tick::{Outcome, Read};
use mfdk_mxl::flow::{Essence, Format, Scan};
use mfdk_replica::entry::Body;
use mfdk_rt::lane::{InputSpec, Lane, Stop};
use mfdk_rt::schedule::{Profile, Timing};
use mfdk_rt::{fpenv, handoff, hard, params, ring};
use mfdk_time::Rate;
use std::sync::atomic::AtomicU64;

struct Time(AtomicU64);
impl Clock for Time {
    fn now(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
    fn sleep(&self, ns: u64) {
        self.0.fetch_add(ns, Ordering::Relaxed);
    }
}

#[test]
#[ignore = "needs a domain runtime in MFDK_DOMAIN_RUNTIME"]
fn replay_processes_the_same_committed_fills_as_the_live_lane() {
    let set = Set::new(1, false);
    let r = set.engine(0, [7; 32]).unwrap();
    formed(std::slice::from_ref(&r), &set.ids());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let lib = libmxl();
    let dir = Dir::new("verifier", "copy");
    let domain = Domain::open(&lib, &dir.0).unwrap();
    let own = Domain::open(&lib, &dir.0).unwrap();
    let upstream = Domain::open(&lib, &dir.0).unwrap();
    let math = Mxl::new(&lib);
    let rate = Rate::new(30000, 1001).unwrap();
    let hz = Rate::new(48000, 1).unwrap();
    let timing = Timing {
        margin: 10 * MS,
        hold: 10 * MS,
        window: 8 * MS,
        compute: 2 * MS,
        jitter: 0,
    };
    let schedule = Schedule::new(math, rate, 1, 1, false, Profile::Singleton, timing).unwrap();
    let now = math.now();
    let first = schedule.first_tick(now, 20 * MS).unwrap();
    let start = |k| schedule.times(k).unwrap().start;
    let video = video(rate, 0, 4, Scan::Progressive);
    let audio = def(1, hz, Essence::Audio { channels: 2 });
    let mut w = upstream.grain_writer(&video).unwrap();
    let _audio = upstream.sample_writer(&audio).unwrap();
    let picture = InputSpec {
        name: "picture".into(),
        flow: video.id,
        format: Format::Video,
        events: false,
        rate,
        offset: 0,
        floor: None,
        fill: Fill::Constant,
        constant: vec![99; 8],
        channels: 0,
        formats: vec![],
        frame: None,
    };
    let sound = InputSpec {
        name: "sound".into(),
        flow: audio.id,
        format: Format::Audio,
        channels: 2,
        fill: Fill::Silence,
        constant: vec![],
        ..picture.clone()
    };
    let specs = vec![picture, sound];
    let commit = |input, k, history_ns| {
        let e = entry(
            0,
            Body::InputHistory {
                input,
                history_ns,
                apply_ns: start(k),
            },
        );
        rt.block_on(r.raft.client_write(e.encode().unwrap()))
            .unwrap();
    };
    commit(1, first, 1);
    // The flow whose rate sizes the silence.
    let definition = domain.flow_def(&specs[1].flow).unwrap();
    let flow = Body::InputFlow {
        input: 1,
        digest: mfdk_mxl::flow::digest(&definition),
        definition: Some(definition),
        apply_ns: start(first),
    };
    rt.block_on(r.raft.client_write(entry(0, flow).encode().unwrap()))
        .unwrap();
    for i in 0..4 {
        let mut g = w.open(first + i).unwrap();
        g.payload().fill(i as u8 + 1);
        g.commit().unwrap();
        commit(0, first + i, if i % 2 == 0 { 1 } else { 1000 * MS });
    }
    let (feed, taker) = params::feed();
    let config = Config { level: 0 };
    let at = || (1 << 20, Port::new("tick"), rate, 1);
    let mut reducer = Reducer::<Counter>::new(
        &r.commands.get(),
        &config,
        at(),
        &math,
        (feed, ring::ring(8).0),
    )
    .unwrap();
    reducer.inputs = InputChanges::new(specs.clone(), (rate, 1));
    let fit = Fit::new(&schedule, timing.margin);
    for k in first..first + 4 {
        reducer
            .step(r.commands.timeline(), k, start(k), |_| false, None)
            .unwrap();
        reducer.inputs.at(
            r.commands.get().observed(),
            (k, start(k)),
            &[None, None],
            |_, _| Ok(()),
            fit,
        );
        assert!(reducer.push(k, start(k), now));
    }
    let (mut lane, _reports, _end) = Lane::new(
        &domain,
        schedule,
        1,
        first,
        taker,
        specs.clone(),
        vec![],
        None,
    )
    .unwrap();
    let mut replay = lane.replay();
    let stop = AtomicBool::new(false);
    let process = |state: &mut Vec<(Vec<u8>, Vec<u8>)>, tick: &mut Tick<'_>| {
        let (ins, _) = tick.split();
        let Read::Ready(v) = ins.get(In::<Video>::new("picture")) else {
            panic!("picture")
        };
        let Read::Ready(a) = ins.samples(In::<Audio>::new("sound")) else {
            panic!("sound")
        };
        state.push((v.to_vec(), a.channel(0).concat()));
        stop.store(state.len() == 4, Ordering::Release);
        Outcome::Write
    };
    let mut live = vec![];
    assert_eq!(
        hard::run(
            &mut lane,
            |_, t, _| process(&mut live, t),
            &Time(AtomicU64::new(now)),
            &stop
        ),
        Stop::Stopped
    );
    assert_eq!(
        live.iter().map(|(v, _)| v[0]).collect::<Vec<_>>(),
        [99, 2, 99, 4]
    );
    assert!(
        live.iter()
            .all(|(_, a)| !a.is_empty() && a.iter().all(|b| *b == 0))
    );
    assert!(live.iter().any(|(_, a)| a.len() != live[0].1.len()));
    for _ in 0..2 {
        stop.store(false, Ordering::Release);
        let mut reduction = Reduction::<Counter>::new(&config, at(), &math);
        let commands = Reducing::new(r.seed().unwrap().unwrap(), &mut reduction).unwrap();
        let mut log = Copy {
            replica: &r,
            commands,
            inputs: reducer.inputs.replay(),
            fit,
            kept: &Cell::new(false),
            budget: Budget {
                prepared: 0,
                lag: 0,
                history: 0,
            },
        };
        let mut history = replay.history(&own);
        log.prime((first, start(first)), &mut history).unwrap();
        assert_eq!(log.budget.history, u64::MAX);
        let mut attempt = Attempt {
            schedule: &schedule,
            inputs: &specs,
            log,
            history,
            started: now,
            armed: None,
        };
        let (mut giver, _taker) = handoff::slot();
        let mut got = vec![];
        let core = Offer {
            at: first,
            state: Box::new(Vec::new()),
        };
        assert!(fpenv::set());
        let end = replay::run(
            &mut attempt,
            core,
            |state, t, _| {
                let outcome = process(state, t);
                got = state.clone();
                outcome
            },
            |_| {},
            &mut giver,
            &Time(AtomicU64::new(now)),
            &stop,
        );
        assert!(matches!(end, End::Stopped { .. }), "{end:?}");
        assert_eq!(got.len(), live.len());
        for (i, (a, b)) in got.iter().zip(&live).enumerate() {
            assert!(a.0 == b.0, "picture {i}: {:?}", a.0.first());
            assert_eq!(a.1.len(), b.1.len(), "sound {i}");
            assert!(a.1 == b.1);
        }
    }
    r.stop();
}
