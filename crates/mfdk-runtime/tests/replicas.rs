//! A replica set's control plane in one process, over loopback TLS: three
//! lockstep engines, and two engines with a witness.

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mfdk_replica::contact::Timing;
use mfdk_replica::exchange::tai_now;
use mfdk_replica::store::{Store, store_bound};
use mfdk_replica::witness::{self, Params, Witness};
use mfdk_replica::{NodeId, node_id};
use mfdk_rt::lane::{Fence, Held};
use mfdk_rt::schedule::Times;
use mfdk_runtime::exit::REFUSED;
use mfdk_runtime::replica::{ContactFence, Replica, Setup};
use mfdk_runtime::start;
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_rustls::rustls::crypto::ring;

const MS: u64 = 1_000_000;
const MAX_STATE: u64 = 1 << 20;
const CLUSTER: &str = "set";
/// The design's start timing times 100, so a stall of a runner without
/// real-time scheduling changes no outcome.
const TIMING: Timing = Timing {
    w: 2000 * MS,
    g: 1000 * MS,
    d: 1000 * MS,
    m: 0,
    cap: 5000 * MS,
};

fn descriptor() -> Value {
    json!({"components": [{"state": {"class": "stateless", "maxBytes": MAX_STATE}}]})
}

/// An address on loopback that nothing listens on.
fn free() -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().to_string()
}

/// The voters of a set and what each needs to start.
struct Set {
    dir: TempDir,
    engines: u32,
    witness: bool,
    /// Each voter's node id, log address and contact address; the
    /// witness last.
    voters: Vec<(NodeId, String, String)>,
}

impl Set {
    fn new(engines: u32, witness: bool) -> Set {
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
                let incarnation = store.incarnation(|| u64::from(k) + 1).unwrap();
                (node_id(CLUSTER, &slot, incarnation), free(), free())
            })
            .collect();
        Set {
            dir,
            engines,
            witness,
            voters,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Every voter but `k`, as `MFDK_PEERS` lists them.
    fn peers(&self, k: usize) -> String {
        let others = self.voters.iter().enumerate().filter(|(i, _)| *i != k);
        let list: Vec<String> = others
            .map(|(_, (id, log, contact))| format!("{id}={log}/{contact}"))
            .collect();
        list.join(",")
    }

    fn engine(&self, k: u32, config_hash: [u8; 32]) -> Result<Replica, mfdk_runtime::exit::Exit> {
        let replica = start::Replica {
            witness: self.witness,
            engines: self.engines,
            slot: k,
            config_hash,
        };
        let (_, log, contact) = &self.voters[k as usize];
        let peers = self.peers(k as usize);
        let var = |name: &str| {
            Some(match name {
                "MFDK_CLUSTER_ID" => CLUSTER.into(),
                "MFDK_STORE" => self.path(&k.to_string()).display().to_string(),
                "MFDK_PEER_LISTEN" => log.clone(),
                "MFDK_CONTACT_LISTEN" => contact.clone(),
                "MFDK_PEERS" => peers.clone(),
                "MFDK_TLS_CERT" => self.path("cert.pem").display().to_string(),
                "MFDK_TLS_KEY" => self.path("key.pem").display().to_string(),
                "MFDK_TLS_CA" => self.path("ca.pem").display().to_string(),
                _ => return None,
            })
        };
        let descriptor = descriptor();
        let setup = Setup {
            replica: &replica,
            descriptor: &descriptor,
            timing: TIMING,
        };
        Replica::start(setup, var)
    }

    /// Starts the witness on `runtime`.
    fn witness(&self, runtime: &tokio::runtime::Runtime) -> Witness {
        let (_, log, contact) = self.voters.last().unwrap();
        #[allow(deprecated)]
        let provider = std::sync::Arc::new(ring::default_provider());
        let file = |n: &str| self.path(n).display().to_string();
        let (acceptor, connector) = mfdk_replica::net::tls(
            provider,
            &file("cert.pem"),
            &file("key.pem"),
            &file("ca.pem"),
        )
        .unwrap();
        let peers = self.voters[..self.engines as usize]
            .iter()
            .map(|(id, _, contact)| witness::Peer {
                id: *id,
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

    fn ids(&self) -> std::collections::BTreeSet<NodeId> {
        self.voters.iter().map(|(id, _, _)| *id).collect()
    }
}

/// An instance CA and one leaf for every voter, as PEM files in `dir`.
fn pki(dir: &Path) {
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
}

/// Waits up to 20 s for `leader`'s log to hold `voters` as its voters.
fn formed(replicas: &[Replica], voters: &std::collections::BTreeSet<NodeId>) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let found = replicas.iter().any(|r| {
            let m = r.raft.metrics().borrow().clone();
            let have: std::collections::BTreeSet<NodeId> =
                m.membership_config.membership().voter_ids().collect();
            m.current_leader == Some(r.id) && &have == voters
        });
        if found {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "no leader with voters {voters:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Decides tick `tick`, due 100 ms from now, on every fence with the
/// digest each computed, and returns whether each committed it.
fn decide(fences: &mut [ContactFence], tick: u64, digests: [u64; 3]) -> Vec<bool> {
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
    let mut decided = vec![None; fences.len()];
    let deadline = Instant::now() + Duration::from_secs(10);
    while decided.contains(&None) {
        assert!(
            Instant::now() < deadline,
            "tick {tick} undecided: {decided:?}"
        );
        for (k, fence) in fences.iter_mut().enumerate() {
            let held = Held {
                tick,
                times,
                allowance: 0,
                digest: digests[k],
                may_commit_through: true,
            };
            if decided[k].is_none() {
                decided[k] = fence.decide(&held, tai_now());
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    decided.into_iter().map(Option::unwrap).collect()
}

// Slot 0 initialises the set alone; its leader enters the first timing
// entry, adds every other engine and promotes each as it catches up,
// until the three are voters. An engine restarted on its store with
// another config hash is refused with exit 78.
#[test]
fn three_lockstep_engines_form_a_set() {
    let set = Set::new(3, false);
    let replicas: Vec<Replica> = (0..3).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    formed(&replicas, &set.ids());
    for r in &replicas {
        assert_eq!(r.exchange.with(|c, now| c.timing(now)), TIMING);
    }
    // Once the set is in contact, a tick every engine computed alike
    // commits on each. Ticks before that are withheld: a peer that held
    // this voter silent within g voids its echoes. With no rank order
    // committed every engine holds rank 0, so a digest one engine alone
    // differs in leaves each without evidence, and every engine withholds.
    let mut fences: Vec<ContactFence> = replicas
        .iter()
        .map(|r| ContactFence::new(r.exchange.clone(), r.commands.clone(), vec![true]))
        .collect();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut tick = 0;
    while decide(&mut fences, tick, [5, 5, 5]) != [true, true, true] {
        assert!(Instant::now() < deadline, "no tick committed");
        tick += 1;
    }
    assert_eq!(decide(&mut fences, tick + 1, [5, 5, 6]), [false; 3]);
    let mut replicas = replicas;
    replicas.pop().unwrap().stop();
    let e = set.engine(2, [8; 32]).err().expect("another config hash");
    assert_eq!(e.code, REFUSED, "{}", e.message);
    for r in replicas {
        r.stop();
    }
}

// Two engines and the witness form a set of three voters.
#[test]
fn two_engines_and_a_witness_form_a_set() {
    let set = Set::new(2, true);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let witness = set.witness(&runtime);
    let replicas: Vec<Replica> = (0..2).map(|k| set.engine(k, [7; 32]).unwrap()).collect();
    formed(&replicas, &set.ids());
    for r in replicas {
        r.stop();
    }
    drop(witness);
}
