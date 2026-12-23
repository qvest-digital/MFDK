//! NMOS IS-04 for a function instance: the ids every replica derives
//! alike, the resources it serves on the Node API and registers, and the
//! registration client.
//!
//! One Node and one Device per instance, a Source, Flow and Sender per
//! output port and a Receiver per input port, each document built from
//! the descriptor and the replicated state alone, so every replica
//! serves the same bytes.

pub mod caps;
pub mod connection;
pub mod device;
pub mod discovery;
pub mod models;
pub mod node;
pub mod register;

use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use mfdk_mxl::flow::{Essence, FlowDef, Scan};
use mfdk_mxl::member::uuid_v5;
use serde_json::{Value, json};

/// The writes a control API without credentials takes at once, and then
/// each second, whoever they come from. Each costs an entry of the log and
/// an audit record.
const WRITES: u32 = 256;
const WRITES_PER_SECOND: u32 = 20;

/// Counts the writes an engine takes against that rate.
#[derive(Debug)]
pub struct Writes(Mutex<(f64, Instant)>);

impl Default for Writes {
    fn default() -> Writes {
        Writes(Mutex::new((f64::from(WRITES), Instant::now())))
    }
}

impl Writes {
    /// Whether one more stays within the rate, counting it.
    pub fn take(&self) -> bool {
        let mut room = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (left, at) = *room;
        let refill = at.elapsed().as_secs_f64() * f64::from(WRITES_PER_SECOND);
        let left = (left + refill).min(f64::from(WRITES));
        let takes = left >= 1.0;
        *room = (if takes { left - 1.0 } else { left }, Instant::now());
        takes
    }
}

/// The namespace of the ids, RFC 9562's NameSpace_X500,
/// 6ba7b814-9dad-11d1-80b4-00c04fd430c8.
pub const NAMESPACE: [u8; 16] = [
    0x6b, 0xa7, 0xb8, 0x14, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30, 0xc8,
];
/// The transport of every sender and receiver.
pub const TRANSPORT: &str = "urn:x-nmos:transport:mxl";
/// The IS-04 version served and registered.
pub const API_VERSION: &str = "v1.3";
/// The Device control type of the instance's command API.
pub const CONTROL: &str = "urn:x-mfdk:control/v1";

/// What an instance's ids derive from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ids {
    pub seed: String,
    pub namespace: String,
    pub instance: String,
}

impl Ids {
    /// The id of the resource `parts` names: the version 5 UUID of
    /// `seed NUL namespace NUL instance NUL parts[0] NUL parts[1] ...` in
    /// [`NAMESPACE`].
    ///
    /// ```
    /// let ids = mfdk_nmos::Ids {
    ///     seed: "example-cluster".into(),
    ///     namespace: "production-demo".into(),
    ///     instance: "mixer".into(),
    /// };
    /// assert_eq!(ids.id(&["node"]), "308b51d0-2615-5300-9bb5-e1b360915e9e");
    /// ```
    pub fn id(&self, parts: &[&str]) -> String {
        let mut name = [self.seed.as_str(), &self.namespace, &self.instance].join("\0");
        for part in parts {
            name.push('\0');
            name.push_str(part);
        }
        uuid_v5(NAMESPACE, name.as_bytes())
    }
}

/// An IS-04 version: the TAI instant `tai_ns` as `<seconds>:<nanoseconds>`.
pub fn version(tai_ns: u64) -> String {
    format!("{}:{}", tai_ns / 1_000_000_000, tai_ns % 1_000_000_000)
}

/// The part of a Flow's id that tells two formats of one port apart: the
/// picture geometry, scan and rate of video, the sample rate and channel
/// count of audio, the rate of data.
pub fn canon(flow: &FlowDef) -> String {
    let (n, d) = (flow.rate.numerator(), flow.rate.denominator());
    match &flow.essence {
        Essence::Video {
            width,
            height,
            scan,
            ..
        } => {
            let scan = if *scan == Scan::Progressive { "p" } else { "i" };
            format!("video:{width}x{height}{scan}@{n}/{d}")
        }
        Essence::Audio { channels } => format!("audio:{}Hz/{channels}ch", n / d),
        Essence::Data { .. } => format!("data:@{n}/{d}"),
    }
}

/// What a port's active connection says of it: whether it is enabled, and
/// the id of the receiver or sender at its other end.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Subscription {
    pub active: bool,
    pub peer: Option<String>,
}

/// An output port: its name and the definition of the flow it writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sender {
    pub name: String,
    pub flow: FlowDef,
    pub subscription: Subscription,
}

/// An input port: its name, IS-04 format and the media types it takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receiver {
    pub name: String,
    pub caps: caps::Constraints,
    pub group_hint: String,
    pub read_lateness_ns: i64,
    pub offset: u64,
    pub subscription: Subscription,
}

/// A resource type of the Node and registration APIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Node,
    Device,
    Source,
    Flow,
    Sender,
    Receiver,
}

impl Kind {
    /// The type as the registration API names it.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Node => "node",
            Kind::Device => "device",
            Kind::Source => "source",
            Kind::Flow => "flow",
            Kind::Sender => "sender",
            Kind::Receiver => "receiver",
        }
    }

    /// The type a registration API name names.
    pub fn parse(name: &str) -> Option<Kind> {
        use Kind::*;
        [Node, Device, Source, Flow, Sender, Receiver]
            .into_iter()
            .find(|k| k.name() == name)
    }

    /// The path segment of its collection.
    pub fn plural(self) -> &'static str {
        match self {
            Kind::Node => "nodes",
            Kind::Device => "devices",
            Kind::Source => "sources",
            Kind::Flow => "flows",
            Kind::Sender => "senders",
            Kind::Receiver => "receivers",
        }
    }
}

/// An instance's resources at one point of its log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instance {
    pub ids: Ids,
    /// The Node's and the Device's label, `<instance> <namespace>`.
    pub label: String,
    /// The registrar's address, which every document names, and the Node
    /// API's port.
    pub host: String,
    pub port: u16,
    pub senders: Vec<Sender>,
    pub receivers: Vec<Receiver>,
    /// The command API's base URL and whether it requires a token, the
    /// Device's [`CONTROL`] entry; none without one.
    pub control: Option<(String, bool)>,
    /// The Connection API is served beside the Node API.
    pub connection: bool,
    /// The Device names the IS-12 control protocol on the Node API's
    /// listener.
    pub ncp: bool,
    /// When the ports last changed and when the registrar did, TAI ns.
    pub ports_at: u64,
    pub registrar_at: u64,
}

impl Instance {
    /// Every resource, a parent before its children.
    pub fn resources(&self) -> Vec<(Kind, Value)> {
        let id = |parts: &[&str]| self.ids.id(parts);
        let (node, device) = (id(&["node"]), id(&["device"]));
        let ports = version(self.ports_at);
        let top = version(self.ports_at.max(self.registrar_at));
        // An IPv6 address is bracketed in a URL.
        let url_host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let sender_id = |k: &str| id(&["sender", "mxl", k]);
        let receiver_id = |k: &str| id(&["receiver", "mxl", k]);
        let mut out = vec![
            (
                Kind::Node,
                json!({
                    "id": node, "version": top, "label": self.label,
                    "description": self.label, "tags": {},
                    "href": format!("http://{url_host}:{}/", self.port),
                    "api": {"versions": [API_VERSION], "endpoints": [
                        {"host": self.host, "port": self.port, "protocol": "http"}]},
                    "caps": {}, "services": [], "interfaces": [],
                    "clocks": [{"name": "clk0", "ref_type": "internal"}],
                }),
            ),
            (
                Kind::Device,
                json!({
                    "id": device, "version": top, "label": self.label,
                    "description": self.label, "tags": {},
                    "type": "urn:x-nmos:device:generic", "node_id": node,
                    "senders": self.senders.iter().map(|s| sender_id(&s.name)).collect::<Vec<_>>(),
                    "receivers": self.receivers.iter().map(|r| receiver_id(&r.name)).collect::<Vec<_>>(),
                    "controls": self.ncp.then(|| json!({
                        "type": device::CONTROL, "authorization": false,
                        "href": format!("ws://{url_host}:{}{}", self.port, device::PATH),
                    })).into_iter().chain(self.control.iter().map(|(href, authorization)| json!({
                        "type": CONTROL, "href": href, "authorization": authorization,
                    })).chain(self.connection.then(|| json!({
                        "type": connection::CONTROL,
                        "href": format!("http://{url_host}:{}/x-nmos/connection/{}/", self.port, connection::API_VERSION),
                        "authorization": false,
                    })))).collect::<Vec<_>>(),
                }),
            ),
        ];
        let common = |id: String, label: &str| {
            json!({"id": id, "version": ports, "label": label, "description": label,
                   "tags": {}, "device_id": device})
        };
        for s in &self.senders {
            let k = s.name.as_str();
            let mut source = common(id(&["source", k]), k);
            source["caps"] = json!({});
            source["parents"] = json!([]);
            source["clock_name"] = json!("clk0");
            source["format"] = match s.flow.essence {
                Essence::Video { .. } => json!("urn:x-nmos:format:video"),
                Essence::Data { .. } => json!("urn:x-nmos:format:data"),
                Essence::Audio { channels } => {
                    let labels = (1..=channels).map(|c| json!({"label": format!("{c}")}));
                    source["channels"] = Value::Array(labels.collect());
                    json!("urn:x-nmos:format:audio")
                }
            };
            out.push((Kind::Source, source));
            let flow_id = id(&["flow", k, &canon(&s.flow)]);
            let mut flow: Value =
                serde_json::from_str(&s.flow.to_json()).expect("a flow definition is JSON");
            flow["id"] = json!(flow_id);
            flow["version"] = json!(ports);
            flow["source_id"] = json!(id(&["source", k]));
            flow["device_id"] = json!(device);
            out.push((Kind::Flow, flow));
            let mut sender = common(sender_id(k), k);
            sender["tags"]["urn:x-nmos:tag:grouphint/v1.0"] = json!([s.flow.group_hint]);
            sender["flow_id"] = json!(flow_id);
            sender["transport"] = json!(TRANSPORT);
            sender["manifest_href"] = Value::Null;
            sender["interface_bindings"] = json!([]);
            sender["subscription"] =
                json!({"receiver_id": s.subscription.peer, "active": s.subscription.active});
            out.push((Kind::Sender, sender));
        }
        for r in &self.receivers {
            let mut receiver = common(receiver_id(&r.name), &r.name);
            receiver["format"] = json!(r.caps.format());
            receiver["caps"] = r.caps.document();
            // The plan is fixed across timing changes.
            receiver["caps"]["version"] = version(self.registrar_at).into();
            receiver["tags"] = caps::receiver_tags(&r.group_hint, r.read_lateness_ns, r.offset);
            receiver["transport"] = json!(TRANSPORT);
            receiver["interface_bindings"] = json!([]);
            receiver["subscription"] =
                json!({"sender_id": r.subscription.peer, "active": r.subscription.active});
            out.push((Kind::Receiver, receiver));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mfdk_time::Rate;

    fn ids() -> Ids {
        Ids {
            seed: "example-cluster".into(),
            namespace: "production-demo".into(),
            instance: "mixer".into(),
        }
    }

    // The vectors an external system computes the same ids by.
    #[test]
    fn ids_match_the_pinned_vectors() {
        let ids = ids();
        assert_eq!(ids.id(&["node"]), "308b51d0-2615-5300-9bb5-e1b360915e9e");
        assert_eq!(
            ids.id(&["sender", "mxl", "program-video"]),
            "db3dd688-81d2-5503-9247-ac8c75580665"
        );
        assert_eq!(
            ids.id(&["receiver", "mxl", "cam-a"]),
            "45971d3a-bd84-5754-8e3f-18b445360dce"
        );
    }

    fn video(width: u32, scan: Scan) -> FlowDef {
        FlowDef {
            id: "62f5ff9a-ea32-52b7-a860-675db9301c2d".into(),
            label: "program".into(),
            group_hint: "program:Video".into(),
            lateness: Some((20_000_000, 10_000_000)),
            its_shift: Vec::new(),
            ordered_merge: false,
            rate: Rate::new(50, 1).unwrap(),
            essence: Essence::Video {
                media_type: "video/v210".into(),
                width,
                height: 1080,
                scan,
                colorspace: "BT709".into(),
                transfer: "SDR".into(),
            },
        }
    }

    #[test]
    fn a_format_is_named_by_what_makes_it_another_flow() {
        assert_eq!(
            canon(&video(1920, Scan::Progressive)),
            "video:1920x1080p@50/1"
        );
        assert_eq!(canon(&video(1920, Scan::Tff)), "video:1920x1080i@50/1");
        let audio = FlowDef {
            rate: Rate::new(48000, 1).unwrap(),
            essence: Essence::Audio { channels: 2 },
            ..video(1920, Scan::Progressive)
        };
        assert_eq!(canon(&audio), "audio:48000Hz/2ch");
        let data = FlowDef {
            essence: Essence::Data { max_bytes: 4096 },
            ..video(1920, Scan::Progressive)
        };
        assert_eq!(canon(&data), "data:@50/1");
    }

    fn instance(host: &str) -> Instance {
        Instance {
            ids: ids(),
            label: "mixer production-demo".into(),
            host: host.into(),
            port: 8081,
            senders: vec![Sender {
                name: "program-video".into(),
                flow: video(1920, Scan::Progressive),
                subscription: Subscription::default(),
            }],
            receivers: vec![Receiver {
                name: "cam-a".into(),
                caps:caps::Constraints::resolve(&json!({"kind":"video","formats":["video/v210"],"caps":{"formats":["video/v210"]}}),None).unwrap(),
                group_hint:"cam-a:Video".into(),read_lateness_ns:-50,offset:2,
                subscription: Subscription {
                    active: true,
                    peer: Some("5fbec3b1-1b0f-417d-9059-8b94a47197ed".into()),
                },
            }],
            control: None,
            connection: false,
            ncp: false,
            ports_at: 1_798_761_600_000_000_007,
            registrar_at: 1_798_761_601_500_000_000,
        }
    }

    // The documents name the registrar, take their versions from the
    // log's stamps and never carry the MXL flow id.
    #[test]
    fn the_documents_derive_from_the_ids_and_the_stamps() {
        let all = instance("10.0.0.7").resources();
        let kinds: Vec<Kind> = all.iter().map(|(k, _)| *k).collect();
        use Kind::*;
        assert_eq!(kinds, [Node, Device, Source, Flow, Sender, Receiver]);
        let doc = |k: Kind| &all.iter().find(|(x, _)| *x == k).unwrap().1;
        let node = doc(Node);
        assert_eq!(node["href"], "http://10.0.0.7:8081/");
        assert_eq!(node["version"], "1798761601:500000000");
        assert_eq!(doc(Device)["version"], "1798761601:500000000");
        assert_eq!(doc(Sender)["version"], "1798761600:7");
        let flow = doc(Flow);
        assert_ne!(flow["id"], "62f5ff9a-ea32-52b7-a860-675db9301c2d");
        assert_eq!(
            flow["id"],
            ids().id(&["flow", "program-video", "video:1920x1080p@50/1"])
        );
        assert_eq!(flow["frame_width"], 1920);
        assert_eq!(doc(Sender)["flow_id"], flow["id"]);
        assert_eq!(doc(Sender)["transport"], TRANSPORT);
        let hint = "urn:x-nmos:tag:grouphint/v1.0";
        assert_eq!(doc(Sender)["tags"][hint], json!(["program:Video"]));
        assert_eq!(doc(Sender)["tags"][hint], flow["tags"][hint]);
        assert_eq!(
            doc(Device)["receivers"],
            json!(["45971d3a-bd84-5754-8e3f-18b445360dce"])
        );
        assert_eq!(doc(Receiver)["caps"]["media_types"], json!(["video/v210"]));
        assert_eq!(doc(Device)["controls"], json!([]));
        let v6 = instance("fd00::7").resources();
        assert_eq!(v6[0].1["href"], "http://[fd00::7]:8081/");
        assert_eq!(v6[0].1["api"]["endpoints"][0]["host"], "fd00::7");
    }

    // A client finds the IS-12 control protocol and the command API from
    // the registry, through the Device's controls of the IS-04 v1.3 schema.
    #[test]
    fn the_device_names_the_command_api_as_its_control() {
        let mut i = instance("10.0.0.7");
        i.control = Some(("http://mixer.production-demo:8080/api/v1".into(), true));
        i.ncp = true;
        let all = i.resources();
        let device = &all.iter().find(|(k, _)| *k == Kind::Device).unwrap().1;
        assert_eq!(
            device["controls"],
            json!([{
                "type": "urn:x-nmos:control:ncp/v1.0",
                "href": "ws://10.0.0.7:8081/x-nmos/ncp/v1.0",
                "authorization": false,
            }, {
                "type": "urn:x-mfdk:control/v1",
                "href": "http://mixer.production-demo:8080/api/v1",
                "authorization": true,
            }])
        );
        // With IS-05, the registrar's Connection API, on the Node API's
        // listener, is a control of its own.
        i.connection = true;
        let all = i.resources();
        let device = &all.iter().find(|(k, _)| *k == Kind::Device).unwrap().1;
        assert_eq!(
            device["controls"][2],
            json!({
                "type": "urn:x-nmos:control:sr-ctrl/v1.2",
                "href": "http://10.0.0.7:8081/x-nmos/connection/v1.2/",
                "authorization": false,
            })
        );
    }
}
