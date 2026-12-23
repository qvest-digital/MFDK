use mfdk_describe::describe::{Audio, Caps, In, Plan};
use mfdk_mxl::flow::{Essence, FlowDef, Scan};
use mfdk_nmos::caps::Constraints;
use mfdk_time::Rate;
use serde_json::{Value, json};

fn flow(essence: Essence) -> Value {
    let (kind, hz) = match essence {
        Essence::Video { .. } => ("video", 50),
        Essence::Audio { .. } => ("audio", 48000),
        Essence::Data { .. } => ("data", 50),
    };
    let def = FlowDef {
        id: "62f5ff9a-ea32-52b7-a860-675db9301c2d".into(),
        label: "mix".into(),
        group_hint: mfdk_nmos::caps::hint(&json!({"kind":kind,"group":"mix"}), "out").unwrap(),
        lateness: None,
        its_shift: vec![],
        ordered_merge: false,
        rate: Rate::new(hz, 1).unwrap(),
        essence,
    };
    serde_json::from_str(&def.to_json()).unwrap()
}
#[test]
fn receiver_kind_limits_both_projection_and_flow_checks() {
    use mfdk_runtime::nmos::receiver;
    for bad in [
        "video/v210",
        "audio/",
        "audio/float 32",
        "audio/a/b",
        "audio",
    ] {
        let mut input =
            json!({"kind":"audio","formats":[bad],"nmos":"receiver","caps":{"formats":[bad]}});
        assert!(receiver("mic", &input, None).is_none(), "{bad}");
        let planned = input["caps"].take();
        input["caps"] = json!("plan");
        assert!(receiver("mic", &input, Some(&planned)).is_none());
    }
    let input = json!({"kind":"audio","formats":["audio/float32"],"nmos":"receiver","caps":{"formats":["audio/float32"]}});
    let audio = receiver("mic", &input, None).unwrap();
    let mut def = flow(Essence::Audio { channels: 2 });
    assert!(audio.caps.accepts(&def));
    def["format"] = json!("urn:x-nmos:format:video");
    assert!(!audio.caps.accepts(&def));
    let data = json!({"kind":"data","formats":["video/smpte291"],"nmos":"receiver","caps":{"formats":["video/smpte291"]}});
    assert!(
        receiver("anc", &data, None)
            .unwrap()
            .caps
            .accepts(&flow(Essence::Data { max_bytes: 128 }))
    );
}

#[test]
fn planned_audio() {
    const MICS: In<Audio> = In::new("mics");
    let input = json!({"kind":"audio","formats":["audio/float32"],"caps":"plan"});
    assert!(Constraints::resolve(&input, None).is_none());
    for n in [2, 8] {
        let plan = Plan::default().caps(MICS, Caps::audio(["audio/float32"]).channels(n));
        let caps = Constraints::resolve(&input, plan.entry("mics").as_ref()).unwrap();
        assert_eq!(
            caps.document()["constraint_sets"][0]["urn:x-nmos:cap:format:channel_count"]["enum"],
            json!([n])
        );
        assert!(caps.accepts(&flow(Essence::Audio { channels: n })));
        assert!(!caps.accepts(&flow(Essence::Audio { channels: n + 1 })));
    }
}
#[test]
fn frame_bounds() {
    let input = json!({"kind":"video","formats":["video/v210"],"caps":{"formats":["video/v210"],"frame":{"width":1920,"height":1080}}});
    let caps = Constraints::resolve(&input, None).unwrap();
    let doc = caps.document();
    let set = &doc["constraint_sets"][0];
    assert_eq!(set["urn:x-nmos:cap:format:frame_width"]["maximum"], 1920);
    assert_eq!(set["urn:x-nmos:cap:format:frame_height"]["maximum"], 1080);
    for (width, height, ok) in [
        (1920, 1080, true),
        (1280, 720, true),
        (1922, 720, false),
        (1280, 1081, false),
    ] {
        assert_eq!(
            caps.accepts(&flow(Essence::Video {
                media_type: "video/v210".into(),
                width,
                height,
                scan: Scan::Progressive,
                colorspace: "BT709".into(),
                transfer: "SDR".into()
            })),
            ok
        );
    }
    assert!(!caps.accepts(&flow(Essence::Audio { channels: 2 })));
}

#[test]
fn node_exposes_the_planned_limits_and_current_timing() {
    use mfdk_runtime::nmos::{Nmos, receiver};
    let mut node = Nmos::from_env(
        &json!({"nmos":{"is04":true}}),
        |key| match key {
            "MFDK_NMOS_SEED" | "MFDK_NAMESPACE" | "MFDK_NMOS_INSTANCE" => Some("mix".into()),
            "MFDK_POD_IP" => Some("127.0.0.1".into()),
            _ => None,
        },
        1,
    )
    .unwrap()
    .unwrap();
    let port = json!({"name":"mics","nmos":"receiver","kind":"audio","formats":["audio/float32"],"caps":"plan","group":"mix"});
    let plan = Plan::default().caps(
        In::<Audio>::new("mics"),
        Caps::audio(["audio/float32"]).channels(2),
    );
    let mut r = receiver("mic-1", &port, plan.entry("mics").as_ref()).unwrap();
    r.offset = 480;
    r.read_lateness_ns = -100;
    let member = flow(Essence::Audio { channels: 2 });
    assert!(r.caps.accepts(&member));
    node.receivers.push(r);
    let resources = move || node.instance("127.0.0.1", 1, (80, 30, 2)).resources();
    let routes = mfdk_nmos::node::routes(resources, None);
    let response = routes("GET", "/x-nmos/node/v1.3/receivers/", b"");
    assert_eq!(response.status, 200);
    let receivers: Value = serde_json::from_slice(&response.body).unwrap();
    let r = &receivers[0];
    assert_eq!(r["version"], "0:2");
    assert_eq!(r["caps"]["version"], "0:1");
    assert_eq!(
        r["caps"]["constraint_sets"][0]["urn:x-nmos:cap:format:channel_count"]["enum"],
        json!([2])
    );
    let key = "urn:x-nmos:tag:grouphint/v1.0";
    assert_eq!(r["tags"][key], member["tags"][key]);
    assert_eq!(r["tags"]["urn:x-mfdk:read-lateness-ns"], json!(["-70"]));
    assert_eq!(r["tags"]["urn:x-mfdk:read-offset"], json!(["480"]));
}
