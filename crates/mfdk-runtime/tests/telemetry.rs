//! A value `process` publishes reaches a view stream of either host. The
//! process's one [`obs`] is started here, so this is a test binary of its
//! own.

mod common;

use common::function::Counter;
use common::{STUCK, Set, TIMING, descriptor, rate};
use futures_util::{SinkExt, StreamExt};
use mfdk_describe::describe::Component;
use mfdk_describe::envelope::{Envelope, EnvelopeWriter};
use mfdk_describe::tick::{
    InputState, Inputs, Outcome, Outputs, Read, Samples, SamplesMut, Source, Tick,
};
use mfdk_runtime::obs::{self, Booking, Sample};
use mfdk_runtime::replica::api::Fixed;
use mfdk_runtime::single::{Single, Start};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

/// The ports of a tick that touches none.
struct NoPorts;

impl Inputs for NoPorts {
    fn grain(&self, _: &str) -> Read<&[u8]> {
        Read::Missing
    }
    fn samples(&self, _: &str) -> Read<&dyn Samples> {
        Read::Missing
    }
    fn events(&self, _: &str) -> Read<Envelope<'_>> {
        Read::Missing
    }
    fn state(&self, _: &str) -> InputState {
        InputState::Live
    }
    fn source(&self, _: &str) -> Option<Source<'_>> {
        None
    }
}

impl Outputs for NoPorts {
    fn grain(&mut self, _: &str) -> &mut [u8] {
        unreachable!()
    }
    fn samples(&mut self, _: &str) -> &mut dyn SamplesMut {
        unreachable!()
    }
    fn events(&mut self, _: &str) -> EnvelopeWriter<'_> {
        unreachable!()
    }
    fn grains<'s>(&'s mut self, _: &[&str], _: &mut [&'s mut [u8]]) {
        unreachable!()
    }
}

/// The first telemetry message of a stream on `api` that asks for the
/// topic `meters`.
async fn first(api: std::net::SocketAddr) -> Value {
    let tcp = tokio::net::TcpStream::connect(api).await.unwrap();
    let url = format!("ws://{api}/api/v1/ws");
    let mut ws = tokio_tungstenite::client_async(url, tcp).await.unwrap().0;
    let topic = "telemetry:meters";
    for message in [
        json!({"type": "hello", "v": 1, "topics": [topic]}),
        json!({"type": "credit", "topic": topic, "n": 1}),
    ] {
        ws.send(Message::text(message.to_string())).await.unwrap();
    }
    while let Some(message) = ws.next().await {
        if let Message::Text(text) = message.unwrap() {
            let message: Value = serde_json::from_str(&text).unwrap();
            if message["type"] == "telemetry" {
                return message;
            }
        }
    }
    panic!("the stream ended");
}

// What `process` publishes in a tick is what a stream of the singleton
// and one of a replica then send.
#[test]
fn a_value_process_publishes_reaches_a_stream_of_each_host() {
    let descriptor = descriptor("stateless");
    let instance = Booking {
        descriptor: &descriptor,
        profile: "singleton",
        slot: 0,
        key: String::new(),
        config_hash: None,
        peers: vec![],
        inputs: vec![],
        outputs: vec!["out"],
        input_histogram: false,
        tick_ns: 20_000_000,
    };
    let obs = obs::start(&instance, Some("127.0.0.1:0")).unwrap();
    let records = obs.records(&descriptor).unwrap();
    let mut out = NoPorts;
    let mut tick = Tick::new(3..4, 7, &NoPorts, &mut out).with_records(&*records);
    assert_eq!(Counter::default().process(&mut tick, &0), Outcome::Write);
    obs.sample(Sample::default());

    let set = Set::new(2, false);
    let replica = set.engine(1, [7; 32]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let start = Start {
        descriptor: &descriptor,
        timing: TIMING,
        tick_rate: rate(),
        tau: 20_000_000,
        config_hash: [1; 32],
        followed: vec![],
        is05: vec![],
        authenticate: std::sync::Arc::new(|_: &mfdk_api::HeaderMap| {
            Some(mfdk_replica::entry::Principal {
                roles: vec!["viewer".into()],
                ..Default::default()
            })
        }),
        ui: None,
        fixed: Fixed {
            config: json!({"level": 0}),
            inputs: vec![],
            outputs: vec!["out".into()],
        },
    };
    let single = Single::start(start, |name| match name {
        "MFDK_STORE" => Some(dir.path().display().to_string()),
        "MFDK_API_LISTEN" => Some("127.0.0.1:0".into()),
        _ => None,
    });
    let single = single.unwrap_or_else(|e| panic!("{}", e.message));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for (host, api, slot) in [("singleton", single.api, 0), ("replica", replica.api, 1)] {
        let first = async { tokio::time::timeout(STUCK, first(api.unwrap())).await };
        let message = runtime
            .block_on(first)
            .unwrap_or_else(|_| panic!("{host}: no value"));
        let got = (
            &message["topic"],
            &message["slot"],
            &message["t"],
            &message["value"],
        );
        let want = (
            &json!("telemetry:meters"),
            &json!(slot),
            &json!("0:7"),
            &json!({"peak": [0.5, 0.25], "clips": 3}),
        );
        assert_eq!(got, want, "{host}");
    }
    replica.stop();
}
