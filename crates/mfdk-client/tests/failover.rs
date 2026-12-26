#[path = "../../mfdk-api/tests/common/mod.rs"]
mod common;
use common::TestIssuer;
use mfdk_api::{Admission, Api, Backend, Cursor, Delta, Problem, Record, Status, issuer::Issuer};
use mfdk_client::Client;
use mfdk_replica::admission::{Admission as Table, Admitted};
use mfdk_replica::entry::{
    Body, CommandId, Decls, Entry, Envelope, Principal, Receipt, Request, Stamp,
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Notify, watch},
};

const FROM: &str = "00000000000000070000000000000064000000000000abcd";
const TO: &str = "00000000000000070000000000000065000000000000abce";

#[derive(Default)]
struct Log {
    committed: Notify,
    attempts: Mutex<Vec<Request>>,
    effects: Mutex<(Table, u64)>,
    changes: watch::Sender<u64>,
}
impl Log {
    fn apply(&self, r: &Request) {
        let mut state = self.effects.lock().unwrap();
        let (table, count) = &mut *state;
        let admit = |table: &mut Table, i: u64, req: Request| {
            let env = Envelope::receive(
                req,
                CommandId((i as u128).to_be_bytes()),
                Receipt { replica: 1, tai: 1 },
            )
            .unwrap();
            let stamp = Stamp {
                apply_at: 1_000_000_001,
                floor: 1,
                lead: 0,
                late_by: 0,
                term: 1,
            };
            let entry = Entry {
                e_ns: 2_000_000_000,
                floor_ns: 1,
                body: Body::Commands(vec![(env, stamp)]),
            };
            table.admit(i, &entry, &Decls::new()).unwrap()[0].1
        };
        if *count == 0 {
            table
                .admit(
                    1,
                    &Entry {
                        e_ns: 0,
                        floor_ns: 0,
                        body: Body::EnableCommands(vec![(r.name.clone(), r.digest)]),
                    },
                    &Decls::new(),
                )
                .unwrap();
            assert_eq!(admit(table, 2, r.clone()), Admitted::Yes);
            *count += 1;
            for i in 3..2003 {
                let mut other = r.clone();
                other.principal.sub = "other".into();
                other.key = Some(format!("{i:0256}"));
                assert_eq!(admit(table, i, other), Admitted::Yes);
            }
            assert!(table.record_of(CommandId(2u128.to_be_bytes())).is_none());
        } else if admit(table, 2003, r.clone()) == Admitted::Yes {
            *count += 1;
        }
    }
}
struct Engine(u64, Arc<Log>);
impl Backend for Engine {
    async fn submit(&self, r: Request, _: bool) -> Result<Record, Problem> {
        self.1.attempts.lock().unwrap().push(r.clone());
        self.1.apply(&r);
        if self.0 == 1 {
            self.1.committed.notify_one();
            return std::future::pending().await;
        }
        Ok(Record {
            id: CommandId([1; 16]),
            name: r.name,
            status: Status::Applied,
            requested: r.requested,
            apply_at: Some(101),
            late_by: 0,
            restamps: 0,
            reason: None,
            idem: r.key,
            revision: Some(1),
            cancellable_until: None,
        })
    }
    async fn observed(&self, _: Record) -> (Record, bool) {
        unreachable!()
    }
    async fn cancel(
        &self,
        _: CommandId,
        _: Principal,
        _: Option<String>,
    ) -> Result<Record, Problem> {
        unreachable!()
    }
    fn record(&self, _: CommandId) -> Option<Record> {
        None
    }
    fn records(&self, _: Option<&str>, _: Option<&str>) -> Vec<Record> {
        vec![]
    }
    async fn state(&self, _: Option<Cursor>) -> Result<Value, Problem> {
        Ok(json!({"cursor":if self.0==1{FROM}else{TO},"view":{}}))
    }
    fn since(&self, c: &Cursor) -> Option<Vec<Delta>> {
        if self.0 == 2 && *c == Cursor::parse(FROM).unwrap() {
            return Some(vec![Delta {
                cursor: Cursor::parse(TO).unwrap(),
                ops: vec![json!({"op":"add","path":"/count","value":1})],
                entries: vec![],
            }]);
        }
        Some(vec![])
    }
    fn steps(&self) -> watch::Receiver<u64> {
        self.1.changes.subscribe()
    }
    fn admitted(&self) -> watch::Receiver<u64> {
        self.steps()
    }
    fn welcome(&self) -> Value {
        json!({"replica":self.0.to_string()})
    }
    fn status(&self) -> Value {
        json!({"replica":self.0.to_string(),"leaving":false})
    }
    fn time(&self) -> Value {
        json!({})
    }
    fn replicas(&self) -> Value {
        json!({})
    }
    fn admission(&self, _: bool) -> Admission {
        Admission::default()
    }
}

async fn start(id: u64, log: Arc<Log>, ti: &TestIssuer) -> String {
    let mut settings = ti.settings();
    settings.aggregator_audience = Some("control".into());
    let auth = Issuer::new(settings, &ti.trust).unwrap();
    let descriptor = serde_json::from_str(include_str!(
        "../../../examples/timecode/mfdk.descriptor.json"
    ))
    .unwrap();
    let api = Api::new(&descriptor, "tcgen", "sha256:00", Arc::new(auth)).unwrap();
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    tokio::spawn(mfdk_api::serve(
        socket,
        Arc::new(api),
        Arc::new(Engine(id, log)),
    ));
    addr.to_string()
}

async fn expect(c: &mut Client, kind: &str) -> Value {
    let m = tokio::time::timeout(Duration::from_secs(6), c.next_event())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(m["type"], kind, "{m}");
    m
}

#[tokio::test]
async fn lost_reply_resumes_on_another_engine_under_one_identity() {
    let ti = TestIssuer::start().await;
    let log = Arc::new(Log::default());
    let first = start(1, log.clone(), &ti).await;
    let second = start(2, log.clone(), &ti).await;
    let service = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/api/v1", service.local_addr().unwrap());
    let shared = log.clone();
    let first_addr = first.clone();
    tokio::spawn(async move {
        for (i, addr) in [first_addr, second.clone(), second].into_iter().enumerate() {
            let (mut client, _) = service.accept().await.unwrap();
            let mut server = TcpStream::connect(addr).await.unwrap();
            tokio::select! {
                _=shared.committed.notified(),if i==0=>{},
                _=tokio::io::copy_bidirectional(&mut client,&mut server)=>{}
            }
        }
    });
    let token = |aud: &str| {
        ti.sign("k1",&json!({"iss":ti.url,"sub":"u1","azp":"fan-in","aud":aud,"roles":["fn-operator"],"exp":common::now()+300,"typ":"Bearer"}))
    };
    let good = token("control");
    let other = format!("http://{first}/api/v1");
    let bad = token("other");
    let mut wrong = Client::new(&other, move || Some(bad.clone())).unwrap();
    assert!(
        wrong
            .get("state")
            .await
            .unwrap_err()
            .to_string()
            .contains("401")
    );
    let refused = tokio::time::timeout(Duration::from_secs(5), wrong.next_event())
        .await
        .unwrap()
        .unwrap_err();
    assert!(refused.to_string().contains("4003"));
    let mut reader = Client::new(&other, {
        let good = good.clone();
        let stale = token("other");
        let calls = std::sync::atomic::AtomicUsize::new(0);
        move || match calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) {
            0 | 2 => Some(stale.clone()),
            _ => Some(good.clone()),
        }
    })
    .unwrap();
    assert_eq!(reader.get("state").await.unwrap()["cursor"], FROM);
    let refused = reader.get("commands?status=x").await.unwrap_err();
    assert!(refused.to_string().contains("\"code\""), "{refused}");
    let stale = token("other");
    let upgrades = std::sync::atomic::AtomicUsize::new(0);
    let mut c = Client::new(&base, move || {
        if upgrades.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 1 {
            Some(stale.clone())
        } else {
            Some(good.clone())
        }
    })
    .unwrap();
    for stream in [&mut reader, &mut c] {
        for kind in ["welcome", "status", "snapshot"] {
            expect(stream, kind).await;
        }
    }
    assert!(reader.standby().await.unwrap().is_none());
    let key = c
        .issue(json!({"type":"command","name":"jam","args":{"tc_frames":1},
        "activation":{"mode":"activate_scheduled_relative","requested_time":"1:0"}}))
        .unwrap();
    assert_eq!(expect(&mut c, "unknown").await["id"], key);
    assert_eq!(expect(&mut c, "welcome").await["replica"], "2");
    expect(&mut c, "status").await;
    assert_eq!(expect(&mut c, "resume").await["from"], FROM);
    expect(&mut c, "delta").await;
    // Keep reading past sync so a replay queued on resume reaches admission.
    assert!(
        tokio::time::timeout(Duration::from_millis(350), c.next_event())
            .await
            .is_err()
    );
    assert_eq!((reader.cursor(), c.cursor()), (Some(FROM), Some(TO)));
    assert_eq!(log.effects.lock().unwrap().1, 1);
    let attempts = log.attempts.lock().unwrap();
    assert_eq!(attempts.len(), 1);
    for r in attempts.iter() {
        assert_eq!(r.principal.sub, "u1");
        assert!(r.principal.roles.iter().any(|role| role == "operator"));
        assert_eq!(r.key.as_deref(), Some(key.as_str()));
    }
}
