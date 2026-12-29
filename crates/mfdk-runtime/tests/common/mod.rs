//! A replica set in one process, over loopback TLS, for the tests of its
//! control plane and its fence.

#![allow(
    dead_code,
    reason = "each test binary that includes this module uses a part of it"
)]

pub mod function;
#[path = "../../../mfdk-obs/tests/common/logged.rs"]
pub mod logged;
#[path = "../../../mfdk-replica/tests/common/port.rs"]
mod port;

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use mfdk_nmos::connection::{Port, Role};
use mfdk_replica::contact::Timing;
use mfdk_replica::exchange::{Exchange, tai_now};
use mfdk_replica::kube::{Marker, Memory};
use mfdk_replica::observe::{Requirement, Timings};
use mfdk_replica::pki;
use mfdk_replica::report::UnitRecord;
use mfdk_replica::store::{Identity, Store, store_bound};
use mfdk_replica::witness::{self, Params, Witness};
use mfdk_replica::{NodeId, node_id};
use mfdk_rt::gate::rt;
use mfdk_rt::lane::{Content, Fence, Held, InputSpec};
use mfdk_rt::schedule::{Profile, Schedule, Times};
use mfdk_runtime::bounds::Checks;
use mfdk_runtime::nmos::{Ceiling, Connect};
use mfdk_runtime::replica;
use mfdk_runtime::replica::{
    ContactFence, Decider, InputFloor, Observer, Replica, Setup, input_floor,
};
use mfdk_runtime::start;
use mfdk_runtime::verifier::{Hashed, Shadow};
use mfdk_time::Harness;
pub use port::free;
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_rustls::rustls::crypto::ring;

pub const MS: u64 = 1_000_000;
pub const MAX_STATE: u64 = 1 << 20;
pub const CLUSTER: &str = "set";
/// The compatibility key every engine of a [`Set`] reports.
pub const KEY: [u8; 32] = [3; 32];
/// How long a test waits for a state before it fails as stuck: far past
/// any wait a runner under load takes at [`TIMING`].
pub const STUCK: Duration = Duration::from_secs(60);
/// The design's start timing times 100, so a stall of a runner without
/// real-time scheduling changes no outcome. The leader's lead holds the
/// time a commit takes unscaled, so M makes up for it: an engine that learns
/// a commit past its apply deadline, which others applied, diverges.
pub const TIMING: Timing = Timing {
    w: 2000 * MS,
    g: 1000 * MS,
    d: 1000 * MS,
    m: 100 * mfdk_replica::observe::COMMIT_NS,
    cap: 5000 * MS,
};
/// The tolerance of a merge in order at [`TIMING`], in ns.
pub const TOLERANCE: u64 = 4010 * MS;

pub fn descriptor(class: &str) -> Value {
    let digest = format!("sha256:{}", "09".repeat(32));
    let command = |arg: &str| {
        json!({
            "digest": digest,
            "args": {arg: {"u32": {}}},
            "keys": ["/value"],
            "effect": "set",
            "lock": "none",
            "role": "operator",
            "timing": {"late": "earliest", "maxAheadMs": 300000, "modes": ["immediate", "absolute", "relative"]},
        })
    };
    let commands = json!({
        "set": command("to"),
        "add": command("by"),
        "park": command("at"),
    });
    json!({
        "function": {"name": "test"},
        "parameters": {"level": {"u32": {}, "change": "key"}},
        "components": [{
            "name": "test",
            "state": {"class": class, "maxBytes": MAX_STATE, "type": state_type()},
            "commands": commands,
        }],
        "telemetry": {"meters": {"type": {"struct": {"peak": "f32[2]", "clips": "u32"}}, "maxHz": 60}},
    })
}

/// The test component's state type: a value, counts by name, and a
/// count left out of the view.
#[allow(dead_code)]
pub fn state_type() -> Value {
    json!({"struct": {
        "value": {"u32": {}, "default": 0},
        "names": {"map": {"key": {"string": {"maxLen": 4}}, "value": {"u32": {}}}, "default": {}},
        "hidden": {"u32": {}, "default": 0, "view": "skip"},
    }})
}

/// The voters of a set and what each needs to start.
pub struct Set {
    dir: TempDir,
    engines: u32,
    witness: bool,
    /// The state class of the function's component.
    class: &'static str,
    /// Each voter's node id, log address and contact address; the
    /// witness last.
    voters: Vec<(NodeId, String, String)>,
    /// The set's bootstrap marker.
    pub marker: Memory,
    /// The leader observer's raise allowance, its floor [`TIMING`]'s w
    /// and g, with input 0 a data input at [`rate`] whose committed
    /// flow's floor it raises M to, at a clock guard of 1 ms. `None`: the
    /// leader enters no raise over the timings the tests enter by hand,
    /// some below [`TIMING`].
    pub raise: Option<u64>,
    /// The timing slot 0's first read of the inputs gives at a first
    /// start, and the inputs it finds on the default floor.
    pub starting: Timing,
    pub default_floor: Vec<String>,
    /// The timing slot `k`'s inputs give it: what its contact core holds
    /// until the log gives one, and what a read of them gives a `Restart`
    /// it leads that finds no marker ([`Set::inputs`]).
    pub local: fn(u32) -> Timing,
    /// The compatibility key slot `k` computes under.
    pub key: fn(u32) -> [u8; 32],
    /// The `MFDK_CLUSTER_ID` its engines start with.
    pub cluster: &'static str,
    /// The IS-05 commands of its ports.
    pub is05: Vec<String>,
    /// The function serves IS-12, so its engines announce IS-12 writes.
    pub is12: bool,
    /// The clock guard slot `k`'s descriptor declares, in ms, if any.
    pub guard_ms: fn(u32) -> Option<u64>,
    /// The merge tolerance of slot `k`'s outputs, which its start checks read.
    pub tolerance: fn(u32) -> Option<u64>,
}

impl Set {
    pub fn new(engines: u32, witness: bool) -> Set {
        Set::of("stateless", engines, witness)
    }

    /// A set of three engines for a test that takes no leader's turn. An
    /// engine that learns the commit of the first timing entry past its
    /// apply deadline, as a loaded host can make it, holds the entry
    /// unresolved and withholds from its apply point on until the leader
    /// decides it. No turn decides it here, so the entry applies ten
    /// minutes ahead, past the end of any test.
    pub fn unled() -> Set {
        let mut set = Set::new(3, false);
        // Slot 0 stamps the entry from its first read of the inputs.
        set.starting.cap = 600_000 * MS;
        set.local = |_| Timing {
            cap: 600_000 * MS,
            ..TIMING
        };
        set
    }

    /// A set of a component of state class `class`.
    pub fn of(class: &'static str, engines: u32, witness: bool) -> Set {
        let dir = TempDir::new().unwrap();
        pki(dir.path());
        let voters = (0..engines + u32::from(witness))
            .map(|k| {
                let slot = if k < engines {
                    k.to_string()
                } else {
                    witness::SLOT.into()
                };
                let store = Store::open(&dir.path().join(&slot), store_bound(MAX_STATE)).unwrap();
                let n = u64::from(k) + 1;
                let identity = Identity {
                    incarnation: n,
                    seq: n,
                };
                let incarnation = store.identity(|| identity).unwrap().incarnation;
                (node_id(CLUSTER, &slot, incarnation), free(), free())
            })
            .collect();
        Set {
            dir,
            engines,
            witness,
            class,
            voters,
            marker: Memory::default(),
            raise: None,
            cluster: CLUSTER,
            is05: Vec::new(),
            starting: TIMING,
            default_floor: Vec::new(),
            local: |_| TIMING,
            is12: false,
            guard_ms: |_| None,
            tolerance: |_| Some(TOLERANCE),
            key: |_| KEY,
        }
    }

    /// What a read of slot `k`'s inputs gives, as the supervisor gives it
    /// to [`Replica::read_inputs`].
    pub fn inputs(&self, k: u32) -> mfdk_replica::kube::Starting {
        mfdk_replica::kube::Starting {
            timing: (self.local)(k),
            default_floor: self.default_floor.clone(),
        }
    }

    /// Voter `k`'s log address.
    pub fn log(&self, k: usize) -> &str {
        &self.voters[k].1
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Every voter, as the chart lists them in `MFDK_PEERS`: each engine
    /// skips its own slot.
    pub fn peers(&self) -> String {
        let slot = |i: usize| match i < self.engines as usize {
            true => i.to_string(),
            false => witness::SLOT.to_owned(),
        };
        let list: Vec<String> = (self.voters.iter().enumerate())
            .map(|(i, (_, log, contact))| format!("{}={log}/{contact}", slot(i)))
            .collect();
        list.join(",")
    }

    pub fn engine(
        &self,
        k: u32,
        config_hash: [u8; 32],
    ) -> Result<Replica, mfdk_runtime::exit::Exit> {
        self.engine_on(k, config_hash, tai_now)
    }

    /// As [`Set::engine`], its contact exchange on the TAI clock `tai`.
    pub fn engine_on(
        &self,
        k: u32,
        config_hash: [u8; 32],
        tai: fn() -> u64,
    ) -> Result<Replica, mfdk_runtime::exit::Exit> {
        self.engine_with(k, config_hash, tai, self.marker.clone(), |_| None)
    }

    /// As [`Set::engine_on`], reading `marker` as its bootstrap marker and
    /// the variables `more` gives, such as an API's from [`api`].
    pub fn engine_with(
        &self,
        k: u32,
        config_hash: [u8; 32],
        tai: fn() -> u64,
        marker: impl Marker + Send + Sync + 'static,
        more: impl Fn(&str) -> Option<String>,
    ) -> Result<Replica, mfdk_runtime::exit::Exit> {
        let replica = start::Replica {
            witness: self.witness,
            engines: self.engines,
            slot: k,
            config_hash,
            key: (self.key)(k),
            versions: Default::default(),
        };
        let (_, log, contact) = &self.voters[k as usize];
        let peers = self.peers();
        let var = |name: &str| {
            Some(match name {
                "MFDK_CLUSTER_ID" => self.cluster.into(),
                "MFDK_STORE" => self.path(&k.to_string()).display().to_string(),
                // Every address, as the chart's pods listen on.
                "MFDK_PEER_LISTEN" => {
                    more(name).unwrap_or_else(|| log.replace("127.0.0.1", "0.0.0.0"))
                }
                "MFDK_CONTACT_LISTEN" => more(name).unwrap_or_else(|| contact.clone()),
                "MFDK_PEERS" => peers.clone(),
                "MFDK_PEER_CA" => self.path("peer-ca").display().to_string(),
                "MFDK_PEER_HOST" => "127.0.0.1".into(),
                "MFDK_API_LISTEN" => "127.0.0.1:0".into(),
                _ => return more(name),
            })
        };
        let mut descriptor = descriptor(self.class);
        if self.is12 {
            descriptor["nmos"] = json!({"is04": true, "is05": false, "is12": true});
        }
        if let Some(ms) = (self.guard_ms)(k) {
            descriptor["clock"] = json!({ "guardMs": ms });
        }
        // The observer keeps the floor the tests set, whatever the set
        // started with.
        let (timings, floor): (Observer, InputFloor) = match self.raise {
            None => (
                Box::new(|_| Timings::new(Requirement::default(), 20 * MS, false, 1, 0)),
                Box::new(|_, _| Default::default()),
            ),
            Some(raise) => {
                let floor = Requirement {
                    w: TIMING.w,
                    g: TIMING.g,
                    m: 0,
                };
                let spec = data_input();
                let at = move |_, def: Option<&str>| input_floor(&spec, def, (rate(), 1), MS);
                // The hold of an audio domain: one of video, a tick less w,
                // is none at the w here.
                let observer = move |_| Timings::new(floor, 20 * MS, false, 1, raise);
                (Box::new(observer), Box::new(at))
            }
        };
        let setup = Setup {
            replica: &replica,
            descriptor: &descriptor,
            timing: (self.local)(k),
            first_read: Box::new(|| {
                Ok(mfdk_replica::kube::Starting {
                    timing: self.starting,
                    default_floor: self.default_floor.clone(),
                })
            }),
            checks: Checks {
                tolerance: (self.tolerance)(k),
            },
            ahead_ns: 0,
            followed: Vec::new(),
            ui: Some((
                mfdk_describe::describe::Ui::embedded(&[("index.html", b"the page")]),
                None,
            )),
            is05: self.is05.clone(),
            fixed: mfdk_runtime::replica::api::Fixed {
                config: serde_json::json!({"level": 3}),
                inputs: vec![("in".into(), serde_json::json!("silence"))],
                outputs: vec!["out".into()],
            },
            // Every request to the command API is the operator's, but one
            // carrying `x-role: viewer`, which is a viewer's.
            authenticate: std::sync::Arc::new(|h: &mfdk_api::HeaderMap| {
                let viewer = h.get("x-role").is_some_and(|r| r == "viewer");
                let role = if viewer { "viewer" } else { "operator" };
                Some(mfdk_replica::entry::Principal {
                    roles: vec![role.into()],
                    ..Default::default()
                })
            }),
            timings,
            floor,
        };
        Replica::start_on(tai, setup, var, marker)
    }

    pub fn tls(&self, slot: &str) -> (tokio_rustls::TlsAcceptor, tokio_rustls::TlsConnector) {
        #[expect(
            deprecated,
            reason = "deprecated for lacking post-quantum key exchange; ring builds with a C compiler alone"
        )]
        let provider = std::sync::Arc::new(ring::default_provider());
        let ca = self.path("peer-ca");
        let every = pki::Renew::default();
        pki::tls(
            provider,
            &ca,
            (self.cluster, slot),
            "127.0.0.1",
            every,
            Default::default(),
        )
        .unwrap()
    }

    /// Starts the witness on `runtime`.
    pub fn witness(&self, runtime: &tokio::runtime::Runtime) -> Witness {
        let (_, log, contact) = self.voters.last().unwrap();
        let (acceptor, connector) = self.tls(witness::SLOT);
        let peers = self.voters[..self.engines as usize]
            .iter()
            .enumerate()
            .map(|(k, (_, _, contact))| witness::Peer {
                slot: k.to_string(),
                contact: contact.clone(),
            })
            .collect();
        let params = Params {
            cluster: CLUSTER.into(),
            store: self.path(witness::SLOT),
            peers,
            listener: TcpListener::bind(log).unwrap(),
            contact: TcpListener::bind(contact).unwrap(),
            acceptor,
            connector,
            timing: TIMING,
            draw: || unreachable!("the store records its incarnation"),
        };
        runtime.block_on(Witness::start(params)).unwrap()
    }

    pub fn ids(&self) -> std::collections::BTreeSet<NodeId> {
        self.voters.iter().map(|(id, _, _)| *id).collect()
    }
}

/// An instance CA as the chart keeps it, `peer-ca/ca.crt` and
/// `peer-ca/ca.key` in `dir`, and a leaf of it for the API server, as PEM
/// files `ca.pem`, `cert.pem` and `key.pem`.
pub fn pki(dir: &Path) {
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(ca, KeyPair::generate().unwrap()).unwrap();
    let key = KeyPair::generate().unwrap();
    let mut leaf = CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
    leaf.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];
    let leaf = leaf.signed_by(&key, &ca).unwrap();
    fs::write(dir.join("ca.pem"), ca.pem()).unwrap();
    fs::write(dir.join("cert.pem"), leaf.pem()).unwrap();
    fs::write(dir.join("key.pem"), key.serialize_pem()).unwrap();
    let kept = dir.join("peer-ca");
    fs::create_dir_all(&kept).unwrap();
    fs::write(kept.join("ca.crt"), ca.pem()).unwrap();
    fs::write(kept.join("ca.key"), ca.key().serialize_pem()).unwrap();
}

/// Starts engine `k` of `set` again, once its last start closed its
/// listeners and let go of its store.
pub fn again(set: &Set, k: u32) -> Replica {
    let deadline = Instant::now() + STUCK;
    loop {
        match set.engine(k, [7; 32]) {
            Ok(r) => return r,
            Err(e) => assert!(Instant::now() < deadline, "{}", e.message),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Starts the engines of `set`, new, and waits until they formed it.
/// A vote lapses where a loaded host proposes again before it was heard:
/// its engine exits 75 and starts again under a new id, as its pod does.
pub fn start_set(set: &Set) -> Vec<Replica> {
    let mut replicas: Vec<Replica> = (0..set.engines)
        .map(|k| set.engine(k, [7; 32]).unwrap())
        .collect();
    let deadline = Instant::now() + STUCK;
    while !leads(&replicas, &replicas.iter().map(|r| r.id).collect()) {
        assert!(Instant::now() < deadline, "the set never formed");
        tend(set, &mut replicas, |k| again(set, k));
        std::thread::sleep(Duration::from_millis(50));
    }
    replicas
}

/// Gives each of `replicas`, slot `k` at index `k`, what a read of its
/// inputs gives where it asked, as the supervisor does, and starts again
/// with `start` each the restart rules stopped, as its pod restarts.
pub fn tend(set: &Set, replicas: &mut Vec<Replica>, start: impl Fn(u32) -> Replica) {
    for k in 0..replicas.len() {
        replicas[k].read_inputs(|| Some(set.inputs(k as u32)));
        if let Some(e) = replicas[k].stopped() {
            assert_eq!(e.code, 75, "{}", e.message);
            eprintln!("slot {k} starts again: {}", e.message);
            replicas.remove(k).stop();
            replicas.insert(k, start(k as u32));
        }
    }
}

/// Waits up to [`STUCK`] until one of `replicas` [`leads`] `voters`.
pub fn formed(replicas: &[Replica], voters: &std::collections::BTreeSet<NodeId>) {
    let deadline = Instant::now() + STUCK;
    while !leads(replicas, voters) {
        assert!(
            Instant::now() < deadline,
            "no leader with voters {voters:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Whether one of `replicas` leads and applied a configuration of
/// one half, `voters`. A joint configuration names both halves' voters
/// but still needs its old half's majority: one that grows a set from
/// its first voter leaves the others no quorum once that voter stops.
fn leads(replicas: &[Replica], voters: &std::collections::BTreeSet<NodeId>) -> bool {
    replicas.iter().any(|r| {
        let m = r.raft.metrics().borrow().clone();
        let config = &m.membership_config;
        let have: std::collections::BTreeSet<NodeId> = config.membership().voter_ids().collect();
        m.current_leader == Some(r.id)
            && config.membership().get_joint_config().len() == 1
            && config.log_id() <= &m.last_applied
            && &have == voters
    })
}

pub fn with_witness(
    set: &Set,
    runtime: &tokio::runtime::Runtime,
) -> (Vec<Replica>, mfdk_replica::witness::Witness) {
    with_witness_of(set, runtime, |k| set.engine(k, [7; 32]).unwrap())
}

/// [`with_witness`] with the engine `engine` starts in each slot.
pub fn with_witness_of(
    set: &Set,
    runtime: &tokio::runtime::Runtime,
    engine: impl Fn(u32) -> Replica,
) -> (Vec<Replica>, mfdk_replica::witness::Witness) {
    let mut witness = set.witness(runtime);
    let replicas: Vec<Replica> = (0..2).map(engine).collect();
    // The witness reports its group on the first turn after the log
    // arrives. The leader needs that report before promoting it.
    let deadline = Instant::now() + STUCK;
    while witness
        .raft
        .metrics()
        .borrow()
        .membership_config
        .log_id()
        .is_none()
    {
        assert!(
            Instant::now() < deadline,
            "the witness received no configuration"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    runtime.block_on(witness.turn(tai_now())).unwrap();
    formed(&replicas, &set.ids());
    (replicas, witness)
}

/// The lane schedule of the sets here: 50 ticks a second, one in flight,
/// at [`TIMING`].
fn schedule() -> Schedule<mfdk_time::Harness> {
    let timing = mfdk_rt::schedule::Timing {
        margin: TIMING.m,
        hold: TIMING.d,
        window: TIMING.w,
        compute: 0,
        jitter: 0,
    };
    let rate = mfdk_time::Rate::new(50, 1).unwrap();
    Schedule::new(
        mfdk_time::Harness,
        rate,
        1,
        1,
        false,
        Profile::Replicated,
        timing,
    )
    .unwrap()
}

/// Sets its flag when dropped.
pub struct Stop<'a>(pub &'a AtomicBool);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Runs `f` with each replica's leader thread taking its turns.
pub fn leading<R>(replicas: &[Replica], f: impl FnOnce() -> R) -> R {
    let rate = mfdk_time::Rate::new(50, 1).unwrap();
    let splices = [mfdk_replica::baseline::Splice::new(0, rate, 1, false)];
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        // Ends the leader threads also when a check fails, so the scope
        // can join them.
        let _stop = Stop(&stop);
        for r in replicas {
            let (splices, stop) = (&splices, &stop);
            s.spawn(move || {
                r.lead(
                    &schedule(),
                    splices,
                    (rate, TIMING.lead_min(), &[], &|_, _, _| true),
                    stop,
                )
            });
        }
        f()
    })
}

/// The fence and the decider of a replica's lane, with the exchange of
/// its contact core, where the replica records its hash of each grain.
pub type Lane = (ContactFence, Decider, Arc<Exchange>);

/// The lane of each replica, with one grain output hashed as [`shadow`]
/// says.
pub fn fences(replicas: &[Replica]) -> Vec<Lane> {
    fences_hashing(replicas, shadow)
}

/// The lane of each replica, with one grain output whose shadow ticks
/// `shadow` hashes.
pub fn fences_hashing(replicas: &[Replica], shadow: impl Fn() -> Shadow) -> Vec<Lane> {
    let rate = mfdk_time::Rate::new(50, 1).unwrap();
    let splice = mfdk_replica::baseline::Splice::new(0, rate, 1, false);
    replicas
        .iter()
        .map(|r| {
            let (fence, decider, _) = mfdk_runtime::replica::fence(
                r,
                vec![splice],
                vec![true],
                1,
                mfdk_rt::ring::ring(1).1,
                shadow(),
            );
            (fence, decider, r.exchange.clone())
        })
        .collect()
}

/// The data output the lanes here hash, up to its first [`DATA_BYTES`].
pub const DATA: Hashed = Hashed::Data {
    max_bytes: DATA_BYTES,
};
pub const DATA_BYTES: usize = 64;

/// The shadow hasher of a lane with one [`DATA`] output.
/// The domain rate of the outputs of [`shadow`].
/// A data input at [`rate`] with the default floor.
pub fn data_input() -> InputSpec {
    InputSpec {
        name: "in".into(),
        flow: "62f5ff9a-ea32-52b7-a860-675db9301c2d".into(),
        format: mfdk_mxl::flow::Format::Data,
        events: false,
        rate: rate(),
        offset: 0,
        floor: None,
        fill: mfdk_describe::describe::Fill::Repeat,
        constant: vec![],
        channels: 0,
        formats: vec![],
        frame: None,
    }
}

pub fn rate() -> mfdk_time::Rate {
    mfdk_time::Rate::new(50, 1).unwrap()
}

pub fn shadow() -> Shadow {
    Shadow::new(vec![Some(DATA)], 0, rate())
}

/// [`decide_hashed`] with each engine's hash of the grain equal to the
/// digest it computed the tick under: engines that compute alike hash
/// alike.
pub fn decide<const N: usize>(
    fences: &mut [Lane],
    tick: u64,
    digests: [u64; N],
) -> (Vec<bool>, u64) {
    decide_hashed(fences, tick, digests, digests)
}

/// Decides tick `tick`, due 40 ms from now, on every fence with the
/// digest each computed, each decider taking a turn between the fences'
/// polls, and returns whether each committed it and the allocations the
/// fences made on the calling thread, counted where the test binary's
/// allocator is [`mfdk_rt::gate::Counting`].
///
/// Each engine that committed the tick then records its hash of the
/// tick's grain, from `hashes`, as a whole unit, as its verifier records
/// each unit it committed. An engine withdrawn on a withheld tick resumes
/// on a unit equal to every peer's that committed it, and without the
/// records it would stay withdrawn until a naming puts it first.
pub fn decide_hashed<const N: usize>(
    fences: &mut [Lane],
    tick: u64,
    digests: [u64; N],
    hashes: [u64; N],
) -> (Vec<bool>, u64) {
    decide_from(fences, tick, tai_now() + 20 * MS, digests, hashes)
}

/// [`decide_hashed`] for a tick of 20 ms that starts at `start`.
pub fn decide_from<const N: usize>(
    fences: &mut [Lane],
    tick: u64,
    start: u64,
    digests: [u64; N],
    hashes: [u64; N],
) -> (Vec<bool>, u64) {
    let end = start + 20 * MS;
    let times = Times {
        start,
        end,
        due: end,
        earliest: end,
        bound: end + TIMING.d,
        withhold: end + TIMING.d + TIMING.w,
    };
    let (decided, allocations) = decide_at(fences, tick, times, digests);
    for (k, ((_, _, exchange), hash)) in fences.iter().zip(hashes).enumerate() {
        let record = UnitRecord {
            output: 0,
            unit: tick,
            hash,
            fingerprint: 1,
            whole: true,
        };
        exchange.with(|c, _| match decided[k] {
            true => c.record_unit(record),
            // Taken in shadow alone, as of a tick only shadow withheld.
            false if digests[k] == 0 => c.record_shadow_unit(record),
            false => {}
        });
    }
    (decided, allocations)
}

/// As [`decide`], for a tick of `times`.
pub fn decide_at<const N: usize>(
    fences: &mut [Lane],
    tick: u64,
    times: Times,
    digests: [u64; N],
) -> (Vec<bool>, u64) {
    decide_after(fences, tick, times, digests, [0; N])
}

/// As [`decide_at`], each engine's newest suspect tick ending at `suspects`.
pub fn decide_after<const N: usize>(
    fences: &mut [Lane],
    tick: u64,
    times: Times,
    digests: [u64; N],
    suspects: [u64; N],
) -> (Vec<bool>, u64) {
    let mut decided = vec![None; fences.len()];
    let mut allocations = 0;
    let deadline = Instant::now() + STUCK;
    while decided.contains(&None) {
        assert!(
            Instant::now() < deadline,
            "tick {tick} undecided: {decided:?}"
        );
        for (k, (fence, decider, _)) in fences.iter_mut().enumerate() {
            let held = Held {
                tick,
                times,
                allowance: 0,
                digest: digests[k],
                may_commit_through: true,
                suspect: suspects[k],
            };
            let now = tai_now();
            if decided[k].is_none() {
                let (d, n) = rt(|| fence.decide(&held, now));
                (decided[k], allocations) = (d, allocations + n);
            }
            decider.turn(&Harness);
            // A turn at the tick's last instant or past it answers the tick
            // or drops it, and the lane withholds one dropped.
            if decided[k].is_none() && now >= times.withhold {
                decided[k] = Some(fence.decide(&held, now).unwrap_or(false));
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    (
        decided.into_iter().map(Option::unwrap).collect(),
        allocations,
    )
}

/// The requests an API server took, each in full.
pub type Requests = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

/// An API server on `runtime`, on loopback under the set's CA in `dir`:
/// it answers each request with what `answer` returns for its method and
/// path. Returns the variables of pod `tc-0` of StatefulSet `tc`, whose
/// witness is `tc-w`, in namespace `ns`, and the requests.
pub fn api(
    dir: &Path,
    runtime: &tokio::runtime::Runtime,
    answer: impl Fn(&str) -> (u16, String) + Send + Sync + 'static,
) -> (impl Fn(&str) -> Option<String>, Requests) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::TlsAcceptor;
    use tokio_rustls::rustls::ServerConfig;
    use tokio_rustls::rustls::pki_types::pem::PemObject;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

    let sa = dir.join("sa");
    fs::create_dir_all(&sa).unwrap();
    fs::copy(dir.join("ca.pem"), sa.join("ca.crt")).unwrap();
    fs::write(sa.join("token"), "token").unwrap();
    let chain = CertificateDer::pem_file_iter(dir.join("cert.pem"))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key = PrivateKeyDer::from_pem_file(dir.join("key.pem")).unwrap();
    #[expect(
        deprecated,
        reason = "deprecated for lacking post-quantum key exchange; ring builds with a C compiler alone"
    )]
    let provider = std::sync::Arc::new(ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
    let acceptor = TlsAcceptor::from(std::sync::Arc::new(config));
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Requests::default();
    let took = requests.clone();
    runtime.spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let Ok(mut tls) = acceptor.accept(tcp).await else {
                continue;
            };
            let mut request = Vec::new();
            // The headers, then the body by its length.
            loop {
                let text = String::from_utf8_lossy(&request).to_lowercase();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .split("\r\n")
                        .find_map(|l| l.strip_prefix("content-length: "))
                        .map_or(0, |n| n.parse().unwrap());
                    if body.len() >= length {
                        break;
                    }
                }
                let mut buf = [0; 1024];
                match tls.read(&mut buf).await {
                    Ok(n) if n > 0 => request.extend_from_slice(&buf[..n]),
                    _ => break,
                }
            }
            let request = String::from_utf8(request).unwrap();
            let line = request.split(" HTTP/1.1").next().unwrap().to_owned();
            took.lock().unwrap().push(request);
            let (status, body) = answer(&line);
            let reply = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = tls.write_all(reply.as_bytes()).await;
            let _ = tls.shutdown().await;
        }
    });
    let sa = sa.display().to_string();
    let var = move |n: &str| {
        Some(match n {
            "KUBERNETES_SERVICE_HOST" => "127.0.0.1".to_owned(),
            "KUBERNETES_SERVICE_PORT" => port.to_string(),
            "MFDK_SERVICE_ACCOUNT" => sa.clone(),
            "MFDK_NAMESPACE" => "ns".into(),
            "MFDK_STATEFULSET" => "tc".into(),
            "MFDK_WITNESS_STATEFULSET" => "tc-w".into(),
            "MFDK_POD_NAME" => "tc-0".into(),
            "MFDK_REVISION" => "tc-1".into(),
            _ => return None,
        })
    };
    (var, requests)
}

/// Decides tick `tick`, due 40 ms from now, as each engine's lane does
/// with grain `grain` computed alike on all three under `digests`:
/// the verifier hashes a committed grain, and the lane shows a withheld
/// one to its fence before writing it INVALID. Returns whether each
/// committed it and the allocations the fences made on the calling
/// thread, as [`decide_at`] does.
pub fn decide_computed<const N: usize>(
    lanes: &mut [Lane],
    tick: u64,
    grain: &[u8],
    digests: [u64; N],
) -> (Vec<bool>, u64) {
    decide_apart(lanes, tick, [grain; 3], digests)
}

/// As [`decide_computed`], each engine with a grain of its own.
pub fn decide_apart<const N: usize>(
    lanes: &mut [Lane],
    tick: u64,
    grains: [&[u8]; 3],
    digests: [u64; N],
) -> (Vec<bool>, u64) {
    let start = tai_now() + 20 * MS;
    let end = start + 20 * MS;
    let times = Times {
        start,
        end,
        due: end,
        earliest: end,
        bound: end + TIMING.d,
        withhold: end + TIMING.d + TIMING.w,
    };
    decide_apart_at(lanes, tick, times, grains, digests)
}

/// As [`decide_apart`], for a tick of `times`.
pub fn decide_apart_at<const N: usize>(
    lanes: &mut [Lane],
    tick: u64,
    times: Times,
    grains: [&[u8]; 3],
    digests: [u64; N],
) -> (Vec<bool>, u64) {
    let (committed, mut allocations) = decide_at(lanes, tick, times, digests);
    for (((fence, _, exchange), &c), grain) in lanes.iter_mut().zip(&committed).zip(grains) {
        if c {
            let (hash, whole) = DATA.grain(0, tick, false, grain).unwrap();
            let record = UnitRecord {
                output: 0,
                unit: tick,
                hash,
                fingerprint: 0,
                whole,
            };
            exchange.with(|x, _| x.record_unit(record));
        } else {
            allocations += rt(|| fence.withheld(tick, 0, Content::Grain(grain))).1;
        }
    }
    (committed, allocations)
}

/// Decides ticks from `tick` on until every engine commits one and none
/// is withdrawn, and returns the tick after it. A voter withdrawn when it
/// enters shadow could resume on a unit it awaited from before.
pub fn all_commit(lanes: &mut [Lane], mut tick: u64) -> u64 {
    let deadline = Instant::now() + STUCK;
    loop {
        assert!(
            Instant::now() < deadline,
            "the engines never all committed: {:?}",
            lanes.iter().map(|l| l.1.branch(0)).collect::<Vec<_>>()
        );
        let committed = decide(lanes, tick, [0; 3]).0;
        tick += 1;
        let withdrawn = lanes
            .iter()
            .any(|l| l.2.with(|c, _| c.withdrawn().is_some()));
        if !committed.contains(&false) && !withdrawn {
            return tick;
        }
    }
}

/// The IS-05 command of the sender `out`.
#[allow(dead_code)]
pub const SENDER: &str = "mfdk.is05.sender.out";

/// The IS-05 command of the receiver `in`.
#[allow(dead_code)]
pub const RECEIVER: &str = "mfdk.is05.receiver.in";

/// Checks an activation of `port` the reducer took out ahead of `at`: it
/// stays pending until then, so a PATCH that only stages is locked out,
/// and a cancel, which would come too late, is no success.
#[allow(dead_code)]
pub fn check_taken(c: &Connect, port: &Port, at: u64) {
    use mfdk_nmos::connection::Backend as _;
    let sent = |body: Value| {
        let mut wrote = false;
        let answer = mfdk_nmos::connection::patch(port, c, &body, tai_now(), &mut wrote);
        (answer.unwrap_err().0, wrote)
    };
    let pending = c.state(port).pending.map(|(_, at)| at);
    let staged = sent(json!({"receiver_id": null}));
    let cancelled = sent(json!({"activation": {"mode": null}}));
    let both = sent(json!({"receiver_id": null, "activation": {"mode": null}}));
    assert!(tai_now() < at, "checked after the apply point");
    assert_eq!(pending, Some(at));
    assert_eq!(staged, (423, false));
    assert_eq!([cancelled, both], [(500, false); 2]);
}

/// The Connection API's backend on the command path `path` for the sender
/// `out` and the video receiver `in` of a 50/1 domain, in the MXL domain
/// `domain`, which gets an id, and the sender's port.
#[allow(dead_code)]
pub fn connect(path: Option<replica::api::Path>, domain: &Path) -> (Connect, Port) {
    let def = r#"{"id": "5f0e6a4e-0c4e-4c3e-9a3b-0d5c7a1b2c3d"}"#;
    std::fs::write(domain.join("domain_def.json"), def).unwrap();
    let port = Port {
        role: Role::Sender,
        id: "db3dd688-81d2-5503-9247-ac8c75580665".into(),
        command: SENDER.into(),
        flow: Some("3f2d1c6a-5b4e-4d7f-8a9b-0c1d2e3f4a5b".into()),
    };
    let ceiling = Ceiling {
        base: TIMING,
        raise: 0,
        published: 0,
        // A flow with a `late` tag needs more than any margin.
        floor: Box::new(|_, def| {
            let late = def.is_some_and(|d| d.contains(r#""late""#));
            mfdk_replica::observe::Floor {
                m: u64::from(late) * (u64::MAX / 2),
                tagged: late,
            }
        }),
    };
    let ports = vec![port.clone()];
    let input =
        json!({"kind": "video", "formats": ["video/v210"], "caps": {"formats": ["video/v210"]}});
    let caps = mfdk_nmos::caps::Constraints::resolve(&input, None).unwrap();
    let caps = [(RECEIVER.to_owned(), caps)].into();
    let c = Connect::new(
        path.unwrap(),
        domain.into(),
        caps,
        vec![RECEIVER.into()],
        (mfdk_time::Rate::new(50, 1).unwrap(), 1),
        ceiling,
        ports,
    );
    (c, port)
}

/// One HTTP/1.1 request to `addr`: the status and the JSON body.
#[allow(dead_code)]
pub fn http(addr: std::net::SocketAddr, method: &str, path: &str, body: &str) -> (u16, Value) {
    keyed(addr, method, path, body, None)
}

/// [`http`] under the idempotency key `key`.
#[allow(dead_code)]
pub fn keyed(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    body: &str,
    key: Option<&str>,
) -> (u16, Value) {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(STUCK)).unwrap();
    let key = key.map_or(String::new(), |k| format!("idempotency-key: {k}\r\n"));
    let request = format!(
        "{method} {path} HTTP/1.1\r\nhost: api\r\nconnection: close\r\n{key}content-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let status = response[9..12].parse().unwrap();
    let (_, body) = response.split_once("\r\n\r\n").unwrap();
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}
