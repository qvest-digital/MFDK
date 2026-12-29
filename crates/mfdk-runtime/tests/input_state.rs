//! The state `/status` and `mfdk_input_state` give an input. In a process
//! of its own, as its inputs report to the process-wide [`obs`].

use mfdk_describe::describe::Fill;
use mfdk_mxl::flow::Format;
use mfdk_replica::observe::Observed;
use mfdk_rt::lane::{Fate, InputSpec, Report};
use mfdk_runtime::inputs::{Fit, InputChanges};
use mfdk_runtime::obs;
use mfdk_time::Rate;
use serde_json::{Value, json};

// An input whose receiver is switched off reads its fill on purpose: its
// state is `disabled`, and never one that `MfdkInputLost` fires
// on. Switched on again it is live.
#[test]
fn an_input_switched_off_is_disabled_and_not_filled() {
    let descriptor = json!({"function": {"name": "f", "computeVersion": 1}});
    let instance = obs::Booking {
        descriptor: &descriptor,
        profile: "singleton",
        slot: 0,
        key: String::new(),
        config_hash: None,
        peers: vec![],
        inputs: vec!["in"],
        outputs: vec![],
        input_histogram: false,
        tick_ns: 20_000_000,
    };
    let o = obs::start(&instance, Some("127.0.0.1:0")).unwrap();
    o.health.start(0);
    let rate = Rate::new(50, 1).unwrap();
    let spec = InputSpec {
        name: "in".into(),
        flow: "flow".into(),
        format: Format::Video,
        events: false,
        rate,
        offset: 0,
        floor: None,
        fill: Fill::Black,
        constant: vec![],
        channels: 0,
        formats: vec![],
        frame: None,
    };
    let mut observed = Observed::default();
    for (on, at) in [(false, 100), (true, 200)] {
        let params = json!({"master_enable": on, "transport_params": [{"mxl_flow_id": "flow"}]});
        let activation = json!({"mode": "activate_immediate"});
        let args = json!({"params": params, "activation": activation, "input": 0});
        observed.activate("mfdk.is05.receiver.in", args.to_string().as_bytes(), at);
    }
    let mut inputs = InputChanges::new(vec![spec], (rate, 1));
    for (tick, want) in [(1, "disabled"), (2, "live")] {
        inputs.at(
            &observed,
            (tick, tick * 100),
            &[None],
            |_, _| Ok(()),
            Fit::default(),
        );
        o.report(&Report::Tick {
            tick,
            fate: Fate::Committed,
            digest: 0,
            written: 0,
        });
        o.publish_status(true, None, 0, (false, true));
        let routes = o.health.clone().routes(o.registry.clone());
        let status: Value = serde_json::from_slice(&routes("/status").unwrap().body).unwrap();
        assert_eq!(status["inputs"][0]["state"], want);
        let metrics = String::from_utf8(routes("/metrics").unwrap().body).unwrap();
        for state in ["live", "filled", "disabled"] {
            let series = format!(
                "mfdk_input_state{{input=\"in\",state=\"{state}\"}} {}",
                u8::from(state == want)
            );
            assert!(metrics.contains(&series), "{series} in {metrics}");
        }
    }
}
