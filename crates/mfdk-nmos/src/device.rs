//! The IS-12 device model of an instance, MS-05-02 with the BCP-008
//! monitors, and the IS-12 control protocol over it.
//!
//! ```text
//! oid 1  root               NcBlock
//!   2    DeviceManager      NcDeviceManager
//!   3    ClassManager       NcClassManager
//!   4    receiver-monitors  NcBlock
//!          NcReceiverMonitor per NMOS receiver, role = port, in declaration order
//!   n    sender-monitors    NcBlock
//!          NcSenderMonitor per NMOS sender, role = port, in declaration order
//!        NcWorker per declared worker, role = name, in declaration order
//! ```
//!
//! Every replica builds the same model from the descriptor. What a
//! controller writes, a `Set` of a writable property or a monitor's
//! `ResetCountersAndMessages`, is a [`Write`] the log applies; the answer
//! follows its apply, and each replica notifies its subscribers of the
//! values the log holds. The log keeps them by role path, as an oid moves
//! with the ports and workers a release declares.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Write as _};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tungstenite::protocol::{Role, WebSocket, WebSocketConfig};
use tungstenite::{Error, Message};

use mfdk_obs::ops::Takeover;

use crate::{Ids, Writes, models};

/// Where the control protocol is served, on the Node API's listener.
pub const PATH: &str = "/x-nmos/ncp/v1.0";
/// The Device control type of the control protocol.
pub const CONTROL: &str = "urn:x-nmos:control:ncp/v1.0";
/// The most controllers connected at once.
pub const SESSIONS: usize = 16;
/// How often a session looks for values to notify.
const POLL: Duration = Duration::from_millis(100);
/// The longest message, and frame, a controller may send.
const MAX_MESSAGE: usize = 64 << 10;
/// The most commands one message may hold.
const MAX_COMMANDS: usize = 64;
/// The bytes of an answer past which no further value is added to it.
const MAX_ANSWER: usize = 256 << 10;
/// How long a session lives without a frame from its controller, which
/// is pinged three times in it.
const IDLE: Duration = Duration::from_secs(30);
/// The most characters a string property takes, which each object names
/// in its `runtimePropertyConstraints`.
pub const MAX_CHARACTERS: usize = 128;

const BLOCK: &[u32] = &[1, 1];
const WORKER: &[u32] = &[1, 2];
const RECEIVER_MONITOR: &[u32] = &[1, 2, 2, 1];
const SENDER_MONITOR: &[u32] = &[1, 2, 2, 2];
const DEVICE_MANAGER: &[u32] = &[1, 3, 1];
const CLASS_MANAGER: &[u32] = &[1, 3, 2];

/// MS-05-02 method statuses.
const OK: u16 = 200;
const BAD_FORMAT: u16 = 400;
const BAD_OID: u16 = 404;
const READ_ONLY: u16 = 405;
const INVALID: u16 = 406;
const TOO_BIG: u16 = 413;
const OUT_OF_BOUNDS: u16 = 414;
const PARAMETER: u16 = 417;
const DEVICE_ERROR: u16 = 500;
const NOT_READY: u16 = 503;
const NO_METHOD: u16 = 501;
const NO_PROPERTY: u16 = 502;

/// A property or method id, `(level, index)`.
pub type Id = (u16, u16);

/// What a controller asks the log to apply.
#[derive(Debug, Clone, PartialEq)]
pub enum Write {
    /// Sets property `id` of object `oid` to `value`.
    Set { oid: u32, id: Id, value: Value },
    /// Resets the counters and messages of the monitor `oid`.
    Reset { oid: u32 },
}

/// The property values the log set and the monitors judged, by object and
/// property.
pub type Values = BTreeMap<(u32, u16, u16), Value>;

/// What the model needs from the replica it runs on.
pub trait Link: Send + Sync {
    /// The values the log and the monitors hold now.
    fn values(&self) -> Values;
    /// The counters monitor `oid` answers its method `4m<method>` with.
    fn counters(&self, oid: u32, method: u16) -> Vec<Value>;
    /// Takes `write` to the log and waits for its apply; the refusal's
    /// reason otherwise.
    fn submit(&self, write: Write) -> Result<(), String>;
    /// Told of a change the model refused with `status`, which it never
    /// submits: a `Set`, a change of a sequence or, past the writes it
    /// takes a second, a counter reset, on object `oid`, of the property
    /// it names if it names one.
    fn refused(&self, oid: u32, property: Option<Id>, status: u16) {
        let _ = (oid, property, status);
    }
}

struct Object {
    class: &'static [u32],
    role: String,
    /// The roles from the root to it, its own last.
    path: Vec<String>,
    label: String,
    owner: Option<u32>,
    /// The IS-04 resource a monitor touches: its type and id.
    touchpoint: Option<(&'static str, String)>,
    members: Vec<u32>,
}

/// An instance's device model.
pub struct Device {
    objects: Vec<Object>,
    manufacturer: Value,
    product: Value,
    serial: String,
    writes: Writes,
}

type Answer = Result<Value, (u16, String)>;

fn fail<T>(status: u16, why: impl Into<String>) -> Result<T, (u16, String)> {
    Err((status, why.into()))
}

impl Device {
    /// The model of the instance `ids` labelled `label`, of the function
    /// `function` at revision `revision`, with a monitor per NMOS
    /// receiver and sender port and a worker per declared role, each in
    /// declaration order.
    pub fn new(
        ids: &Ids,
        label: &str,
        (function, revision): (&str, &str),
        (receivers, senders): (&[String], &[String]),
        workers: &[String],
    ) -> Device {
        let object = |class, role: &str, label: &str, owner| Object {
            class,
            role: role.into(),
            path: vec![role.into()],
            label: label.into(),
            owner,
            touchpoint: None,
            members: Vec::new(),
        };
        let mut objects = vec![
            object(BLOCK, "root", label, None),
            object(DEVICE_MANAGER, "DeviceManager", "Device manager", Some(1)),
            object(CLASS_MANAGER, "ClassManager", "Class manager", Some(1)),
        ];
        let blocks = [
            (
                "receiver-monitors",
                "Receiver monitors",
                RECEIVER_MONITOR,
                "receiver",
                receivers,
            ),
            (
                "sender-monitors",
                "Sender monitors",
                SENDER_MONITOR,
                "sender",
                senders,
            ),
        ];
        for (role, block_label, class, kind, ports) in blocks {
            objects.push(object(BLOCK, role, block_label, Some(1)));
            let block = objects.len() as u32;
            for port in ports {
                let mut monitor = object(class, port, port, Some(block));
                monitor.touchpoint = Some((kind, ids.id(&[kind, "mxl", port])));
                objects.push(monitor);
            }
        }
        for worker in workers {
            objects.push(object(WORKER, worker, worker, Some(1)));
        }
        for oid in 2..=objects.len() as u32 {
            let owner = objects[oid as usize - 1]
                .owner
                .expect("only the root has none");
            let owner = &mut objects[owner as usize - 1];
            owner.members.push(oid);
            let mut path = owner.path.clone();
            let object = &mut objects[oid as usize - 1];
            path.append(&mut object.path);
            object.path = path;
        }
        Device {
            objects,
            manufacturer: json!({"name": function, "organizationId": null, "website": null}),
            product: json!({"name": function, "key": function, "revisionLevel": revision,
                            "brandName": null, "uuid": null, "description": null}),
            serial: ids.id(&["device"]),
            writes: Writes::default(),
        }
    }

    /// The role path of object `oid`, from the root. A later release that
    /// declares more ports or workers gives an object another oid, and
    /// the same path.
    pub fn path(&self, oid: u32) -> Option<&[String]> {
        Some(&self.object(oid)?.path)
    }

    /// The object at role path `path`, from the root.
    pub fn oid(&self, path: &[String]) -> Option<u32> {
        let at = self.objects.iter().position(|o| o.path == path)?;
        Some(at as u32 + 1)
    }

    fn object(&self, oid: u32) -> Option<&Object> {
        self.objects.get((oid as usize).checked_sub(1)?)
    }

    fn descriptor(&self, oid: u32, values: &Values) -> Value {
        let o = self.object(oid).expect("a member exists");
        json!({"description": o.label, "role": o.role, "oid": oid, "constantOid": constant(oid),
               "classId": o.class, "userLabel": self.label(oid, values), "owner": o.owner})
    }

    fn label(&self, oid: u32, values: &Values) -> Value {
        let set = values.get(&(oid, 1, 6)).cloned();
        set.unwrap_or_else(|| json!(self.objects[oid as usize - 1].label))
    }

    /// The members of block `oid`, and with `recurse` theirs, depth first.
    fn members(&self, oid: u32, recurse: bool) -> Vec<u32> {
        let mut out = Vec::new();
        for &m in &self.object(oid).expect("a block").members {
            out.push(m);
            if recurse {
                out.extend(self.members(m, true));
            }
        }
        out
    }

    /// The value of property `id` of object `oid`.
    pub fn get(&self, oid: u32, id: Id, values: &Values) -> Answer {
        let Some(o) = self.object(oid) else {
            return fail(BAD_OID, format!("no object {oid}"));
        };
        if models::member(o.class, "properties", id).is_none() {
            return fail(NO_PROPERTY, format!("no property {}p{}", id.0, id.1));
        }
        let set = |default: Value| values.get(&(oid, id.0, id.1)).cloned().unwrap_or(default);
        let monitor = o.class.starts_with(&[1, 2, 2]);
        Ok(match (id, o.class) {
            ((1, 1), _) => json!(o.class),
            ((1, 2), _) => json!(oid),
            ((1, 3), _) => json!(constant(oid)),
            ((1, 4), _) => json!(o.owner),
            ((1, 5), _) => json!(o.role),
            ((1, 6), _) => self.label(oid, values),
            ((1, 7), _) => match &o.touchpoint {
                Some((kind, id)) => json!([{"contextNamespace": "x-nmos",
                                            "resource": {"resourceType": kind, "id": id}}]),
                None => Value::Null,
            },
            ((1, 8), _) => self.constraints(oid),
            ((2, 1), BLOCK) => json!(true),
            ((2, 2), BLOCK) => {
                let all = o.members.iter().map(|m| self.descriptor(*m, values));
                Value::Array(all.collect())
            }
            ((2, 1), _) => set(json!(true)),
            ((3, 1), CLASS_MANAGER) => json!(models::classes()),
            ((3, 2), CLASS_MANAGER) => json!(models::datatypes()),
            ((3, 1), DEVICE_MANAGER) => json!("v1.0.0"),
            ((3, 2), DEVICE_MANAGER) => self.manufacturer.clone(),
            ((3, 3), DEVICE_MANAGER) => self.product.clone(),
            ((3, 4), DEVICE_MANAGER) => json!(self.serial),
            ((3, 5..=7), DEVICE_MANAGER) => set(Value::Null),
            ((3, 8), DEVICE_MANAGER) => json!({"generic": 1, "deviceSpecificDetails": null}),
            ((3, 9), DEVICE_MANAGER) => json!(0),
            ((3, 3), _) if monitor => set(json!(3)),
            ((4, 14), _) => set(json!(true)),
            // What the monitors judge. Without one: the link up, the other
            // statuses inactive or not used, nothing counted.
            ((4, 1), _) => set(json!(1)),
            ((3, 1) | (4, 3 | 4 | 6 | 7 | 9 | 11 | 13), _) => set(json!(0)),
            ((3, 2) | (4, 2 | 5 | 8 | 10 | 12), _) => set(Value::Null),
            _ => Value::Null,
        })
    }

    /// The [`Write`] that sets property `id` of object `oid` to `value`,
    /// or the refusal: a read-only property, or a value its type refuses.
    pub fn set(&self, oid: u32, id: Id, value: Value) -> Result<Write, (u16, String)> {
        let Some(o) = self.object(oid) else {
            return fail(BAD_OID, format!("no object {oid}"));
        };
        let Some(p) = models::member(o.class, "properties", id) else {
            return fail(NO_PROPERTY, format!("no property {}p{}", id.0, id.1));
        };
        if p["isReadOnly"] != false {
            return fail(READ_ONLY, format!("{} is read only", p["name"]));
        }
        let fits = match p["typeName"].as_str() {
            _ if value.is_null() => p["isNullable"] == true,
            Some("NcBoolean") => value.is_boolean(),
            Some("NcString") => value.is_string(),
            Some("NcUint32") => value.as_u64().is_some_and(|v| v <= u32::MAX.into()),
            _ => false,
        };
        if !fits {
            return fail(
                PARAMETER,
                format!("{} takes a {}", p["name"], p["typeName"]),
            );
        }
        if (value.as_str()).is_some_and(|v| v.chars().count() > MAX_CHARACTERS) {
            let why = format!("{} takes {MAX_CHARACTERS} characters", p["name"]);
            return fail(PARAMETER, why);
        }
        Ok(Write::Set { oid, id, value })
    }

    /// The answer of method `method` of object `oid` with `args`: a value,
    /// the monitor's counters, or a write the caller takes to the log.
    fn invoke(
        &self,
        oid: u32,
        method: Id,
        args: &Value,
        values: &Values,
    ) -> Result<Call, (u16, String)> {
        let Some(o) = self.object(oid) else {
            return fail(BAD_OID, format!("no object {oid}"));
        };
        if models::member(o.class, "methods", method).is_none() {
            return fail(NO_METHOD, format!("no method {}m{}", method.0, method.1));
        }
        let id = || -> Result<Id, (u16, String)> {
            id_of(&args["id"]).ok_or((BAD_FORMAT, "takes an id".into()))
        };
        let flag = |name: &str| args[name].as_bool().unwrap_or(false);
        let value = |v| Ok(Call::Value(v));
        match (method, o.class) {
            ((1, 1), _) => self.get(oid, id()?, values).map(Call::Value),
            ((1, 2), _) => {
                let id = id()?;
                let value = args
                    .get("value")
                    .ok_or((BAD_FORMAT, "takes a value".into()))?;
                self.set(oid, id, value.clone()).map(Call::Write)
            }
            ((1, 3 | 7), _) => {
                let id = id()?;
                let v = self.get(oid, id, values)?;
                let p = models::member(o.class, "properties", id).expect("got it");
                if p["isSequence"] != true {
                    return fail(INVALID, format!("{} is not a sequence", p["name"]));
                }
                let items = v.as_array();
                if method.1 == 7 {
                    return value(json!(items.map(Vec::len)));
                }
                let at = args["index"]
                    .as_u64()
                    .ok_or((BAD_FORMAT, "takes an index".into()))?;
                match items.and_then(|i| i.get(at as usize)) {
                    Some(item) => value(item.clone()),
                    None => fail(OUT_OF_BOUNDS, format!("no item {at}")),
                }
            }
            ((1, 4..=6), _) => fail(READ_ONLY, "every sequence is read only"),
            ((2, 1), BLOCK) => {
                let all = self.members(oid, flag("recurse"));
                value(Value::Array(
                    all.iter().map(|m| self.descriptor(*m, values)).collect(),
                ))
            }
            ((2, 2..=4), BLOCK) => self.find(oid, method, args, values).map(Call::Value),
            ((3, 1), CLASS_MANAGER) => {
                let id: Vec<u32> = serde_json::from_value(args["classId"].clone())
                    .map_err(|_| (BAD_FORMAT, "takes a classId".to_owned()))?;
                let found = match flag("includeInherited") {
                    true => models::class_inherited(&id),
                    false => models::class(&id).cloned(),
                };
                found
                    .map(Call::Value)
                    .ok_or((PARAMETER, format!("no class {id:?}")))
            }
            ((3, 2), CLASS_MANAGER) => {
                let name = args["name"]
                    .as_str()
                    .ok_or((BAD_FORMAT, "takes a name".to_owned()))?;
                let found = models::datatype(name, flag("includeInherited"));
                found
                    .map(Call::Value)
                    .ok_or((PARAMETER, format!("no datatype {name}")))
            }
            ((4, 3), RECEIVER_MONITOR) | ((4, 2), SENDER_MONITOR) => {
                Ok(Call::Write(Write::Reset { oid }))
            }
            ((4, 1 | 2), _) => Ok(Call::Counters),
            _ => fail(NO_METHOD, format!("no method {}m{}", method.0, method.1)),
        }
    }

    /// FindMembersByPath, FindMembersByRole or FindMembersByClassId on
    /// block `oid`.
    fn find(&self, oid: u32, method: Id, args: &Value, values: &Values) -> Answer {
        let found: Vec<u32> = match method.1 {
            2 => {
                let path: Vec<String> = serde_json::from_value(args["path"].clone())
                    .map_err(|_| (BAD_FORMAT, "takes a path".to_owned()))?;
                let mut at = oid;
                for role in &path {
                    let next = self.members(at, false).into_iter();
                    let next = next
                        .clone()
                        .find(|m| self.objects[*m as usize - 1].role == *role);
                    at = next.ok_or((PARAMETER, format!("no member at {path:?}")))?;
                }
                if path.is_empty() {
                    return fail(PARAMETER, "an empty path");
                }
                vec![at]
            }
            3 => {
                let role = args["role"].as_str().filter(|r| !r.is_empty());
                let role = role.ok_or((PARAMETER, "takes a role".to_owned()))?;
                let fold = |s: &str| match args["caseSensitive"] == true {
                    true => s.to_owned(),
                    false => s.to_lowercase(),
                };
                let want = fold(role);
                let all = self.members(oid, args["recurse"] == true).into_iter();
                all.filter(|m| {
                    let have = fold(&self.objects[*m as usize - 1].role);
                    match args["matchWholeString"] == true {
                        true => have == want,
                        false => have.contains(&want),
                    }
                })
                .collect()
            }
            _ => {
                let id: Vec<u32> = serde_json::from_value(args["classId"].clone())
                    .map_err(|_| (BAD_FORMAT, "takes a classId".to_owned()))?;
                if id.is_empty() {
                    return fail(PARAMETER, "an empty classId");
                }
                let all = self.members(oid, args["recurse"] == true).into_iter();
                all.filter(|m| {
                    let class = self.objects[*m as usize - 1].class;
                    class == id || args["includeDerived"] == true && class.starts_with(&id)
                })
                .collect()
            }
        };
        Ok(Value::Array(
            found.iter().map(|m| self.descriptor(*m, values)).collect(),
        ))
    }

    /// The writable properties of `oid`, whose values a notification
    /// follows, each with its type.
    fn writable(&self, oid: u32) -> Vec<(Id, &'static str)> {
        let class = self.objects[oid as usize - 1].class;
        let lineage = (1..=class.len()).filter_map(|n| models::class(&class[..n]));
        let props = lineage.flat_map(|c| c["properties"].as_array().into_iter().flatten());
        props
            .filter(|p| p["isReadOnly"] == false)
            .filter_map(|p| {
                let id = &p["id"];
                let id = (id["level"].as_u64()? as u16, id["index"].as_u64()? as u16);
                Some((id, p["typeName"].as_str()?))
            })
            .collect()
    }

    /// The runtime constraints of `oid`: the length of each string a
    /// controller writes.
    fn constraints(&self, oid: u32) -> Value {
        let strings = self.writable(oid).into_iter();
        let strings = strings.filter(|(_, of)| *of == "NcString");
        let of = strings.map(|((level, index), _)| {
            json!({"propertyId": {"level": level, "index": index}, "defaultValue": null,
                   "maxCharacters": MAX_CHARACTERS, "pattern": null})
        });
        Value::Array(of.collect())
    }

    /// The answer to one message from a controller, `text`, in `session`,
    /// as JSON text. Each value is written out before the next is made,
    /// and none is added once the answer passed 256 KiB.
    pub fn message(&self, session: &mut Session, text: &str, link: &dyn Link) -> String {
        let refuse = |status: u16, why: &str| {
            json!({"messageType": 5, "status": status, "errorMessage": why}).to_string()
        };
        let error = |why: &str| refuse(BAD_FORMAT, why);
        let Ok(m) = serde_json::from_str::<Value>(text) else {
            return error("not JSON");
        };
        match m["messageType"].as_u64() {
            Some(0) => {
                let Some(commands) = m["commands"].as_array() else {
                    return error("a command message carries commands");
                };
                let handles = commands.iter().map(|c| c["handle"].as_u64());
                if handles
                    .clone()
                    .any(|h| !h.is_some_and(|h| (1..=65535).contains(&h)))
                {
                    return error("every handle is 1 to 65535");
                }
                if commands.len() > MAX_COMMANDS {
                    return refuse(TOO_BIG, "a message holds at most 64 commands");
                }
                let mut out = String::from(r#"{"messageType":1,"responses":["#);
                for (i, c) in commands.iter().enumerate() {
                    let result = self.command(c, link, out.len() > MAX_ANSWER);
                    let response = json!({"handle": c["handle"], "result": result});
                    out.push_str(if i > 0 { "," } else { "" });
                    out.push_str(&response.to_string());
                }
                out + "]}"
            }
            Some(3) => {
                let Some(oids) = m["subscriptions"].as_array() else {
                    return error("a subscription message carries subscriptions");
                };
                let values = link.values();
                session.subscribed = (oids.iter().filter_map(Value::as_u64))
                    .filter_map(|o| u32::try_from(o).ok())
                    .filter(|o| self.object(*o).is_some())
                    .collect();
                // What changed on an object it stays subscribed to is
                // still to be notified.
                let told = std::mem::take(&mut session.seen);
                session.seen = self.watched(session, &values);
                for (k, v) in &mut session.seen {
                    if let Some(told) = told.get(k) {
                        v.clone_from(told);
                    }
                }
                json!({"messageType": 4, "subscriptions": session.subscribed}).to_string()
            }
            _ => error("not a message a controller sends"),
        }
    }

    /// The result of command `c`. With `full` it carries no value: the
    /// answer has no room for one.
    fn command(&self, c: &Value, link: &dyn Link, full: bool) -> Value {
        let (Some(oid), Some(method)) = (c["oid"].as_u64(), id_of(&c["methodId"])) else {
            return json!({"status": BAD_FORMAT, "errorMessage": "takes an oid and a methodId"});
        };
        let oid = oid.try_into().unwrap_or(0);
        let values = link.values();
        let call = match self.invoke(oid, method, &c["arguments"], &values) {
            Ok(Call::Write(_)) if !self.writes.take() => {
                fail(NOT_READY, "too many writes, try again in a second")
            }
            call => call,
        };
        match call {
            Ok(Call::Value(_) | Call::Counters) if full => {
                json!({"status": TOO_BIG, "errorMessage": "the answer is full, ask again"})
            }
            Ok(Call::Value(v)) => json!({"status": OK, "value": v}),
            Ok(Call::Counters) => json!({"status": OK, "value": link.counters(oid, method.1)}),
            Ok(Call::Write(w)) => match link.submit(w) {
                Ok(()) => json!({"status": OK}),
                Err(why) => json!({"status": DEVICE_ERROR, "errorMessage": why}),
            },
            Err((status, why)) => {
                if matches!(method, (1, 2 | 4..=6)) || status == NOT_READY {
                    link.refused(oid, id_of(&c["arguments"]["id"]), status);
                }
                json!({"status": status, "errorMessage": why})
            }
        }
    }

    /// The values `session` is told of when they change: those a controller
    /// writes and those the monitors judge.
    fn watched(&self, session: &Session, values: &Values) -> Values {
        let mut out = Values::new();
        for &oid in &session.subscribed {
            let judged = values.range((oid, 3, 0)..(oid + 1, 0, 0));
            let judged = judged.map(|((_, level, index), _)| (*level, *index));
            let monitor = self.objects[oid as usize - 1].class.starts_with(&[1, 2, 2]);
            let judged = judged.filter(|_| monitor);
            for id in self
                .writable(oid)
                .into_iter()
                .map(|(id, _)| id)
                .chain(judged)
            {
                let v = self.get(oid, id, values).expect("a property of its class");
                out.insert((oid, id.0, id.1), v);
            }
        }
        out
    }

    /// The notification of the values that changed for `session`'s
    /// subscriptions since it last looked, `None` when none did.
    pub fn notifications(&self, session: &mut Session, values: &Values) -> Option<Value> {
        let now = self.watched(session, values);
        let changed: Vec<Value> = now
            .iter()
            .filter(|(k, v)| session.seen.get(*k) != Some(*v))
            .map(|((oid, level, index), value)| {
                json!({"oid": oid, "eventId": {"level": 1, "index": 1},
                       "eventData": {"propertyId": {"level": level, "index": index},
                                     "changeType": 0, "value": value, "sequenceItemIndex": null}})
            })
            .collect();
        session.seen = now;
        (!changed.is_empty()).then(|| json!({"messageType": 2, "notifications": changed}))
    }
}

/// Whether object `oid` has that oid in every release: the root, the
/// managers and the receiver monitors' block come first, and the others
/// after as many ports as are declared.
fn constant(oid: u32) -> bool {
    oid <= 4
}

/// The property or method id `id` holds; a number no id has reads as 0.
fn id_of(id: &Value) -> Option<Id> {
    let part = |name| Some(id[name].as_u64()?.try_into().unwrap_or(0));
    Some((part("level")?, part("index")?))
}

enum Call {
    Value(Value),
    /// The counters of the monitor and method called.
    Counters,
    Write(Write),
}

/// One controller's subscriptions and the values it was last told.
#[derive(Default)]
pub struct Session {
    subscribed: BTreeSet<u32>,
    seen: Values,
}

/// What takes over a request for [`PATH`] that asks to upgrade to a
/// WebSocket: a session on a thread of its own, at most [`SESSIONS`] at
/// once.
pub fn upgrade(
    device: Arc<Device>,
    link: Arc<dyn Link>,
) -> impl Fn(&str, &[u8]) -> Option<Takeover> + Send + Sync {
    let open = Arc::new(AtomicUsize::new(0));
    move |path: &str, head: &[u8]| {
        if path.trim_end_matches('/') != PATH {
            return None;
        }
        let key = websocket_key(head)?;
        let (device, link, open) = (device.clone(), link.clone(), open.clone());
        Some(Box::new(move |mut stream: TcpStream| {
            if open.fetch_add(1, Ordering::AcqRel) >= SESSIONS {
                open.fetch_sub(1, Ordering::AcqRel);
                let _ = stream.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\
                      Connection: close\r\n\r\n",
                );
                return;
            }
            let spawned = std::thread::Builder::new().name("ncp".into()).spawn({
                let open = open.clone();
                move || {
                    let _ = session(stream, &key, &device, &*link, IDLE);
                    open.fetch_sub(1, Ordering::AcqRel);
                }
            });
            if spawned.is_err() {
                open.fetch_sub(1, Ordering::AcqRel);
            }
        }))
    }
}

/// The `Sec-WebSocket-Key` of a request head that asks to upgrade to a
/// WebSocket of version 13.
fn websocket_key(head: &[u8]) -> Option<String> {
    let head = std::str::from_utf8(head).ok()?;
    head.starts_with("GET ").then_some(())?;
    let header = |name: &str| {
        head.lines().skip(1).find_map(|l| {
            let (n, v) = l.split_once(':')?;
            n.trim()
                .eq_ignore_ascii_case(name)
                .then(|| v.trim().to_owned())
        })
    };
    let upgrade = header("upgrade")?.eq_ignore_ascii_case("websocket");
    let connection = header("connection")?;
    let mut tokens = connection.split(',').map(str::trim);
    let upgrade = upgrade && tokens.any(|t| t.eq_ignore_ascii_case("upgrade"));
    (upgrade && header("sec-websocket-version")? == "13").then_some(())?;
    header("sec-websocket-key")
}

/// One controller's session on `stream`, whose upgrade request carried
/// `key`, until either end closes it or no frame came for `idle`.
fn session(
    mut stream: TcpStream,
    key: &str,
    device: &Device,
    link: &dyn Link,
    idle: Duration,
) -> Result<(), Error> {
    let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
    let head = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    stream.write_all(head.as_bytes())?;
    stream.set_read_timeout(Some(POLL))?;
    stream.set_write_timeout(Some(crate::register::TIMEOUT))?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    let mut ws = WebSocket::from_raw_socket(stream, Role::Server, Some(config));
    let mut s = Session::default();
    let (mut heard, mut pinged) = (Instant::now(), Instant::now());
    loop {
        match ws.read() {
            Ok(message) => {
                if let Message::Text(text) = message {
                    ws.send(Message::text(device.message(&mut s, text.as_str(), link)))?;
                }
                heard = Instant::now();
            }
            Err(Error::Io(e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => return Err(e),
        }
        if heard.elapsed() >= idle {
            return Ok(());
        }
        if heard.max(pinged).elapsed() >= idle / 4 {
            pinged = Instant::now();
            ws.send(Message::Ping(Default::default()))?;
        }
        if s.subscribed.is_empty() {
            continue;
        }
        if let Some(n) = device.notifications(&mut s, &link.values()) {
            ws.send(Message::text(n.to_string()))?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use crate::{WRITES, WRITES_PER_SECOND};

    fn ids() -> Ids {
        Ids {
            seed: "example-cluster".into(),
            namespace: "production-demo".into(),
            instance: "mixer".into(),
        }
    }

    fn device() -> Device {
        let ports = |p: &[&str]| p.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        Device::new(
            &ids(),
            "mixer production-demo",
            ("mixer", "3"),
            (&ports(&["cam-a", "cam-b"]), &ports(&["program"])),
            &ports(&["keyer"]),
        )
    }

    /// A log that applies each write at once, and remembers it.
    #[derive(Default)]
    struct Log {
        values: Mutex<Values>,
        writes: Mutex<Vec<Write>>,
        refused: Mutex<Vec<(u32, Option<Id>, u16)>>,
    }

    impl Link for Log {
        fn values(&self) -> Values {
            self.values.lock().unwrap().clone()
        }
        fn counters(&self, oid: u32, method: u16) -> Vec<Value> {
            vec![json!([oid, method])]
        }
        fn submit(&self, w: Write) -> Result<(), String> {
            if let Write::Set { oid, id, value } = &w {
                self.values
                    .lock()
                    .unwrap()
                    .insert((*oid, id.0, id.1), value.clone());
            }
            self.writes.lock().unwrap().push(w);
            Ok(())
        }
        fn refused(&self, oid: u32, property: Option<Id>, status: u16) {
            self.refused.lock().unwrap().push((oid, property, status));
        }
    }

    fn message(d: &Device, s: &mut Session, text: &str, link: &dyn Link) -> Value {
        serde_json::from_str(&d.message(s, text, link)).unwrap()
    }

    fn call(d: &Device, link: &dyn Link, oid: u32, method: Id, args: Value) -> Value {
        let msg = json!({"messageType": 0, "commands": [{"handle": 7, "oid": oid,
            "methodId": {"level": method.0, "index": method.1}, "arguments": args}]});
        let answer = message(d, &mut Session::default(), &msg.to_string(), link);
        assert_eq!(answer["messageType"], 1);
        assert_eq!(answer["responses"][0]["handle"], 7);
        answer["responses"][0]["result"].clone()
    }

    fn get(d: &Device, oid: u32, id: Id) -> Value {
        d.get(oid, id, &Values::new()).unwrap()
    }

    // The root is 1 and the managers 2 and 3; the monitors and workers
    // follow in declaration order, each owned by its block.
    #[test]
    fn oids_follow_the_declaration_order() {
        let d = device();
        let role = |oid| get(&d, oid, (1, 5));
        let class = |oid| get(&d, oid, (1, 1));
        assert_eq!(
            (role(1), class(1), get(&d, 1, (1, 4))),
            (json!("root"), json!([1, 1]), Value::Null)
        );
        assert_eq!(
            (role(2), class(2)),
            (json!("DeviceManager"), json!([1, 3, 1]))
        );
        assert_eq!(
            (role(3), class(3)),
            (json!("ClassManager"), json!([1, 3, 2]))
        );
        let roles: Vec<Value> = (4..=9).map(role).collect();
        assert_eq!(
            roles,
            [
                "receiver-monitors",
                "cam-a",
                "cam-b",
                "sender-monitors",
                "program",
                "keyer"
            ]
            .map(|r| json!(r))
        );
        assert_eq!(
            (class(5), get(&d, 5, (1, 4))),
            (json!([1, 2, 2, 1]), json!(4))
        );
        assert_eq!(
            (class(8), get(&d, 8, (1, 4))),
            (json!([1, 2, 2, 2]), json!(7))
        );
        assert_eq!((class(9), get(&d, 9, (1, 4))), (json!([1, 2]), json!(1)));
        let members: Vec<Value> = (get(&d, 1, (2, 2)).as_array().unwrap().iter())
            .map(|m| m["oid"].clone())
            .collect();
        assert_eq!(members, [2, 3, 4, 7, 9].map(|o| json!(o)));
        assert_eq!(d.get(10, (1, 1), &Values::new()).unwrap_err().0, BAD_OID);
    }

    // A monitor's touchpoint names the IS-04 resource of its port by the
    // id the Node API serves it under.
    #[test]
    fn a_monitor_touches_its_port_by_the_is04_id() {
        let d = device();
        let touch = |oid| get(&d, oid, (1, 7))[0]["resource"].clone();
        assert_eq!(
            touch(6),
            json!({"resourceType": "receiver", "id": ids().id(&["receiver", "mxl", "cam-b"])})
        );
        assert_eq!(
            touch(8),
            json!({"resourceType": "sender", "id": ids().id(&["sender", "mxl", "program"])})
        );
        assert_eq!(get(&d, 6, (1, 7))[0]["contextNamespace"], "x-nmos");
        assert_eq!(get(&d, 9, (1, 7)), Value::Null);
    }

    // A read-only property refuses a Set before anything reaches the
    // log, and so does a value its type refuses; a writable one becomes a
    // write.
    #[test]
    fn only_a_writable_property_of_its_type_is_written() {
        let d = device();
        let log = Log::default();
        let set = |oid, id: Id, value| {
            call(
                &d,
                &log,
                oid,
                (1, 2),
                json!({"id": {"level": id.0, "index": id.1}, "value": value}),
            )["status"]
                .clone()
        };
        assert_eq!(set(1, (1, 5), json!("x")), READ_ONLY);
        assert_eq!(set(5, (4, 4), json!(1)), READ_ONLY);
        assert_eq!(set(3, (3, 1), json!([])), READ_ONLY);
        assert_eq!(set(9, (2, 1), json!("no")), PARAMETER);
        assert_eq!(set(5, (3, 3), json!(-1)), PARAMETER);
        assert_eq!(set(5, (4, 14), Value::Null), PARAMETER);
        assert_eq!(set(5, (9, 9), json!(1)), NO_PROPERTY);
        assert!(log.writes.lock().unwrap().is_empty());
        assert_eq!(set(9, (2, 1), json!(false)), OK);
        assert_eq!(set(5, (3, 3), json!(10)), OK);
        assert_eq!(set(2, (3, 6), Value::Null), OK);
        assert_eq!(set(1, (1, 6), json!("studio mixer")), OK);
        assert_eq!(log.writes.lock().unwrap().len(), 4);
        let values = log.values();
        assert_eq!(d.get(9, (2, 1), &values).unwrap(), false);
        assert_eq!(d.get(1, (1, 6), &values).unwrap(), "studio mixer");
        assert_eq!(get(&d, 9, (2, 1)), true);
        assert_eq!(get(&d, 5, (3, 3)), 3);
        let sequence = |method, oid, id: Id| {
            call(
                &d,
                &log,
                oid,
                (1, method),
                json!({"id": {"level": id.0, "index": id.1}, "index": 0, "value": 1}),
            )["status"]
                .clone()
        };
        assert_eq!(sequence(5, 1, (2, 2)), READ_ONLY);
        assert_eq!(sequence(6, 1, (2, 2)), READ_ONLY);
    }

    // A reset is a write of the monitor's own method; each other method
    // reads the monitor's own counters.
    #[test]
    fn a_monitor_resets_through_the_log() {
        let d = device();
        let log = Log::default();
        assert_eq!(call(&d, &log, 5, (4, 3), json!({})), json!({"status": OK}));
        assert_eq!(call(&d, &log, 8, (4, 2), json!({})), json!({"status": OK}));
        assert_eq!(
            *log.writes.lock().unwrap(),
            [Write::Reset { oid: 5 }, Write::Reset { oid: 8 }]
        );
        let counters = |oid, index| call(&d, &log, oid, (4, index), json!({}))["value"].clone();
        assert_eq!(counters(5, 1), json!([[5, 1]]));
        assert_eq!(counters(5, 2), json!([[5, 2]]));
        assert_eq!(counters(8, 1), json!([[8, 1]]));
        assert_eq!(call(&d, &log, 8, (4, 3), json!({}))["status"], NO_METHOD);
        assert_eq!(call(&d, &log, 9, (4, 3), json!({}))["status"], NO_METHOD);
    }

    // A controller browses the model: members, searches, sequences and
    // the class manager's descriptors.
    #[test]
    fn a_controller_browses_the_model() {
        let d = device();
        let log = Log::default();
        let all = call(&d, &log, 1, (2, 1), json!({"recurse": true}))["value"].clone();
        assert_eq!(all.as_array().unwrap().len(), 8);
        let path = call(
            &d,
            &log,
            1,
            (2, 2),
            json!({"path": ["sender-monitors", "program"]}),
        );
        assert_eq!(path["value"][0]["oid"], 8);
        let role = call(&d, &log, 1, (2, 3), json!({"role": "CAM", "recurse": true}));
        assert_eq!(role["value"].as_array().unwrap().len(), 2);
        let derived = call(
            &d,
            &log,
            1,
            (2, 4),
            json!({"classId": [1, 2], "includeDerived": true, "recurse": true}),
        );
        assert_eq!(derived["value"].as_array().unwrap().len(), 4);
        let len = call(&d, &log, 1, (1, 7), json!({"id": {"level": 2, "index": 2}}));
        assert_eq!(len["value"], 5);
        let item = call(
            &d,
            &log,
            4,
            (1, 3),
            json!({"id": {"level": 2, "index": 2}, "index": 1}),
        );
        assert_eq!(item["value"]["role"], "cam-b");
        let past = call(
            &d,
            &log,
            4,
            (1, 3),
            json!({"id": {"level": 2, "index": 2}, "index": 2}),
        );
        assert_eq!(past["status"], OUT_OF_BOUNDS);
        let class = call(
            &d,
            &log,
            3,
            (3, 1),
            json!({"classId": [1, 2, 2, 2], "includeInherited": true}),
        );
        assert_eq!(class["value"]["name"], "NcSenderMonitor");
        assert_eq!(class["value"]["methods"][0]["name"], "Get");
        let datatype = call(&d, &log, 3, (3, 2), json!({"name": "NcTouchpointNmos"}));
        assert_eq!(datatype["value"]["parentType"], "NcTouchpoint");
        assert_eq!(get(&d, 2, (3, 3))["name"], "mixer");
        assert_eq!(call(&d, &log, 2, (2, 1), json!({}))["status"], NO_METHOD);
    }

    // A subscriber is told each value the log changed on an object it
    // subscribed to, once, and nothing of the others.
    #[test]
    fn a_subscriber_is_notified_of_what_the_log_changed() {
        let d = device();
        let log = Log::default();
        let mut s = Session::default();
        let sub = message(
            &d,
            &mut s,
            r#"{"messageType": 3, "subscriptions": [1, 9, 99]}"#,
            &log,
        );
        assert_eq!(sub, json!({"messageType": 4, "subscriptions": [1, 9]}));
        assert_eq!(d.notifications(&mut s, &log.values()), None);
        log.submit(Write::Set {
            oid: 9,
            id: (2, 1),
            value: json!(false),
        })
        .unwrap();
        log.submit(Write::Set {
            oid: 5,
            id: (1, 6),
            value: json!("x"),
        })
        .unwrap();
        let n = d.notifications(&mut s, &log.values()).unwrap();
        assert_eq!(
            n["notifications"],
            json!([{"oid": 9, "eventId": {"level": 1, "index": 1}, "eventData": {
                "propertyId": {"level": 2, "index": 1}, "changeType": 0, "value": false,
                "sequenceItemIndex": null}}])
        );
        assert_eq!(d.notifications(&mut s, &log.values()), None);
    }

    // What the monitors judge is what a controller reads, and is told of
    // when it changes, though none of it is writable.
    #[test]
    fn a_subscriber_is_notified_of_what_a_monitor_judged() {
        let d = device();
        let log = Log::default();
        let judge = |id: Id, v: Value| log.values.lock().unwrap().insert((5, id.0, id.1), v);
        let judged = [
            ((3, 1), json!(3)),
            ((3, 2), json!("1 grain lost")),
            ((4, 1), json!(3)),
            ((4, 4), json!(3)),
            ((4, 5), json!("1 grain lost")),
            ((4, 6), json!(2)),
            ((4, 7), json!(1)),
            ((4, 13), json!(4)),
        ];
        for (id, _) in &judged {
            judge(*id, json!(0));
        }
        let mut s = Session::default();
        let text = r#"{"messageType": 3, "subscriptions": [5]}"#;
        message(&d, &mut s, text, &log);
        for (id, v) in &judged {
            judge(*id, v.clone());
        }
        let told = d.notifications(&mut s, &log.values()).unwrap();
        let told: Vec<_> = (told["notifications"].as_array().unwrap().iter())
            .map(|n| {
                let data = &n["eventData"];
                (id_of(&data["propertyId"]).unwrap(), data["value"].clone())
            })
            .collect();
        assert_eq!(told, judged);
        for (id, v) in judged {
            assert_eq!(d.get(5, id, &log.values()).unwrap(), v);
        }
    }

    #[test]
    fn a_malformed_message_answers_an_error() {
        let d = device();
        let log = Log::default();
        let mut s = Session::default();
        for bad in [
            "x",
            r#"{"messageType": 2}"#,
            r#"{"messageType": 0, "commands": [{"handle": 0}]}"#,
        ] {
            assert_eq!(message(&d, &mut s, bad, &log)["messageType"], 5, "{bad}");
        }
    }

    // A string of 128 characters is taken, however many bytes they are,
    // and a longer one refused; each object names that limit for the
    // strings a controller writes, and for no other property.
    #[test]
    fn a_string_takes_the_characters_its_constraint_names() {
        let d = device();
        let label = |n| d.set(5, (1, 6), json!("\u{e9}".repeat(n)));
        assert!(label(MAX_CHARACTERS).is_ok());
        assert_eq!(label(MAX_CHARACTERS + 1).unwrap_err().0, PARAMETER);
        let constrained = |oid| {
            let all = get(&d, oid, (1, 8));
            let ids = all.as_array().unwrap().iter().map(|c| {
                assert_eq!(c["maxCharacters"], MAX_CHARACTERS);
                id_of(&c["propertyId"]).unwrap()
            });
            ids.collect::<Vec<_>>()
        };
        assert_eq!(constrained(5), [(1, 6)]);
        assert_eq!(constrained(2), [(1, 6), (3, 5), (3, 6), (3, 7)]);
    }

    // A Set that names no value is malformed, not a Set to null, and the
    // link is told of each change the model refuses, for the audit.
    #[test]
    fn a_refused_change_is_told_and_a_set_needs_a_value() {
        let d = device();
        let log = Log::default();
        let id = json!({"level": 3, "index": 5});
        let status = |oid, method, args| call(&d, &log, oid, method, args)["status"].clone();
        assert_eq!(status(2, (1, 2), json!({"id": id})), BAD_FORMAT);
        let role = json!({"id": {"level": 1, "index": 5}, "value": "x"});
        assert_eq!(status(1, (1, 2), role), READ_ONLY);
        assert_eq!(status(99, (1, 2), json!({"value": 1})), BAD_OID);
        assert_eq!(status(1, (1, 5), json!({"id": id})), READ_ONLY);
        assert_eq!(status(99, (1, 1), json!({"id": id})), BAD_OID);
        assert!(log.writes.lock().unwrap().is_empty());
        assert_eq!(
            *log.refused.lock().unwrap(),
            [
                (2, Some((3, 5)), BAD_FORMAT),
                (1, Some((1, 5)), READ_ONLY),
                (99, None, BAD_OID),
                (1, Some((3, 5)), READ_ONLY),
            ]
        );
    }

    // The model takes a write of each property of a large model at once,
    // then so many a second over all sessions. One more is refused as not
    // ready, told as refused, and never submitted; a read still answers.
    #[test]
    fn writes_past_the_rate_are_refused() {
        let d = device();
        let log = Log::default();
        let id = json!({"level": 1, "index": 6});
        let args = json!({"id": id, "value": "x"});
        let set = || call(&d, &log, 1, (1, 2), args.clone())["status"] == OK;
        let taken = (0..100 * WRITES).take_while(|_| set()).count();
        assert!(taken >= WRITES as usize, "{taken}");
        assert_eq!(log.writes.lock().unwrap().len(), taken);
        assert_eq!(*log.refused.lock().unwrap(), [(1, Some((1, 6)), NOT_READY)]);
        assert_eq!(call(&d, &log, 1, (1, 1), json!({"id": id}))["status"], OK);
        std::thread::sleep(Duration::from_millis(
            1000 / u64::from(WRITES_PER_SECOND) + 10,
        ));
        assert!(set());
    }

    // However much a message asks for, its answer stays within the bound
    // and one value, every command is answered, and a write past the
    // bound still applies. More commands than a message may hold run none.
    #[test]
    fn an_answer_is_bounded_and_answers_every_command() {
        let d = device();
        let log = Log::default();
        let command = |handle: usize, method: u16, id: Id, rest: Value| {
            let mut args = rest;
            args["id"] = json!({"level": id.0, "index": id.1});
            json!({"handle": handle, "oid": if method == 2 { 1 } else { 3 },
                   "methodId": {"level": 1, "index": method}, "arguments": args})
        };
        let datatypes = |n: usize| (1..=n).map(|h| command(h, 1, (3, 2), json!({})));
        let send = |commands: Vec<Value>| {
            let text = json!({"messageType": 0, "commands": commands}).to_string();
            d.message(&mut Session::default(), &text, &log)
        };
        let one = send(datatypes(1).collect()).len();
        assert!(one < MAX_ANSWER, "the largest value fits: {one}");
        let mut commands: Vec<Value> = datatypes(MAX_COMMANDS - 1).collect();
        commands.push(command(MAX_COMMANDS, 2, (1, 6), json!({"value": "last"})));
        let answer = send(commands.clone());
        assert!(answer.len() < MAX_ANSWER + 2 * one, "{}", answer.len());
        let answer: Value = serde_json::from_str(&answer).unwrap();
        let responses = answer["responses"].as_array().unwrap();
        assert_eq!(responses.len(), MAX_COMMANDS);
        let status = |i: usize| responses[i]["result"]["status"].clone();
        assert_eq!(
            (status(0), status(MAX_COMMANDS - 2)),
            (json!(OK), json!(TOO_BIG))
        );
        assert_eq!(status(MAX_COMMANDS - 1), OK);
        assert_eq!(log.writes.lock().unwrap().len(), 1);
        commands.insert(0, commands[MAX_COMMANDS - 1].clone());
        let refused: Value = serde_json::from_str(&send(commands)).unwrap();
        assert_eq!(
            (&refused["messageType"], &refused["status"]),
            (&json!(5), &json!(TOO_BIG))
        );
        assert_eq!(log.writes.lock().unwrap().len(), 1);
    }

    // A controller sends its whole list to subscribe to one more object: a
    // change it was not told of yet still follows.
    #[test]
    fn a_resubscription_loses_no_change() {
        let d = device();
        let log = Log::default();
        let mut s = Session::default();
        let subscribe = |s: &mut Session, oids: &[u32]| {
            let text = json!({"messageType": 3, "subscriptions": oids}).to_string();
            message(&d, s, &text, &log);
        };
        let label = |oid, to: &str| {
            let (id, value) = ((1, 6), json!(to));
            log.submit(Write::Set { oid, id, value }).unwrap();
        };
        subscribe(&mut s, &[1]);
        label(1, "studio");
        label(2, "manager");
        subscribe(&mut s, &[1, 2]);
        let told = d.notifications(&mut s, &log.values()).unwrap();
        let told = told["notifications"].as_array().unwrap();
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(
            (&told[0]["oid"], &told[0]["eventData"]["value"]),
            (&json!(1), &json!("studio"))
        );
    }

    // A release that declares another input moves the oids after it and no
    // role path, and only the oids no release moves are served constant.
    #[test]
    fn a_role_path_outlives_an_oid() {
        let ports = |p: &[&str]| p.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let next = Device::new(
            &ids(),
            "mixer production-demo",
            ("mixer", "4"),
            (&ports(&["cam-0", "cam-a", "cam-b"]), &ports(&["program"])),
            &ports(&["keyer"]),
        );
        let d = device();
        assert_eq!(d.path(6).unwrap(), ["root", "receiver-monitors", "cam-b"]);
        assert_eq!(d.path(9).unwrap(), ["root", "keyer"]);
        for oid in 1..=9 {
            let path = d.path(oid).unwrap();
            assert_eq!(d.oid(path), Some(oid));
            let moved = next.oid(path).unwrap() != oid;
            let constant = d.get(oid, (1, 3), &Values::new()).unwrap();
            assert_eq!(constant, !moved, "{path:?}");
        }
        assert_eq!((d.path(0), d.path(10)), (None, None));
        assert_eq!(d.oid(next.path(5).unwrap()), None);
    }

    #[test]
    fn only_a_websocket_upgrade_is_taken() {
        let head = |method: &str, connection: &str| {
            format!(
                "{method} {PATH} HTTP/1.1\r\nUpgrade: websocket\r\n{connection}\r\n\
                 Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: k\r\n\r\n"
            )
        };
        let key = |method, connection| websocket_key(head(method, connection).as_bytes());
        assert_eq!(
            key("GET", "Connection: keep-alive, Upgrade").as_deref(),
            Some("k")
        );
        assert_eq!(key("POST", "Connection: Upgrade"), None);
        assert_eq!(key("GET", "Connection: close"), None);
        assert_eq!(key("GET", "Host: mixer"), None);
    }

    /// A connection to a listener and the end `serve` takes of it.
    fn connected(serve: impl FnOnce(TcpStream) + Send + 'static) -> TcpStream {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (server, _) = l.accept().unwrap();
        std::thread::spawn(move || serve(server));
        client
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        client
    }

    /// Reads `s` to the end of a response's head.
    fn read_head(s: &mut TcpStream) -> String {
        let mut head = Vec::new();
        let mut b = [0; 1];
        while !head.ends_with(b"\r\n\r\n") {
            std::io::Read::read_exact(s, &mut b).unwrap();
            head.push(b[0]);
        }
        String::from_utf8(head).unwrap()
    }

    // A frame that announces more than a message may hold ends the session
    // at its header, before any of it is kept.
    #[test]
    fn a_frame_past_the_message_limit_ends_the_session() {
        let (ended, end) = std::sync::mpsc::channel();
        let mut s = connected(move |server| {
            let r = session(server, "k", &device(), &Log::default(), IDLE);
            ended.send(r).unwrap();
        });
        read_head(&mut s);
        let mut header = vec![0x81, 0xff];
        header.extend((MAX_MESSAGE as u64 + 1).to_be_bytes());
        header.extend([0; 4]);
        s.write_all(&header).unwrap();
        let r = end.recv_timeout(Duration::from_secs(10)).expect("it ended");
        assert!(matches!(r, Err(Error::Capacity(_))), "{r:?}");
    }

    // A peer that answers no ping holds its session for the idle time
    // only, and one that answers keeps it.
    #[test]
    fn a_silent_peer_loses_its_session() {
        let idle = Duration::from_secs(2);
        let start = || {
            let (ended, end) = std::sync::mpsc::channel();
            let s = connected(move |server| {
                let _ = session(server, "k", &device(), &Log::default(), idle);
                ended.send(()).unwrap();
            });
            (s, end)
        };
        let ((mut silent, silent_end), (mut alive, alive_end)) = (start(), start());
        read_head(&mut silent);
        read_head(&mut alive);
        let mut alive = WebSocket::from_raw_socket(alive, Role::Client, None);
        let began = Instant::now();
        let mut pings = 0;
        while began.elapsed() < 2 * idle {
            pings += usize::from(alive.read().unwrap().is_ping());
            alive.flush().unwrap();
        }
        assert!(pings >= 2, "{pings}");
        silent_end
            .try_recv()
            .expect("the silent peer's session ended");
        assert!(alive_end.try_recv().is_err(), "the answering peer's ended");
    }

    // A controller past the most sessions is told so over HTTP.
    #[test]
    fn a_controller_past_the_limit_is_answered_503() {
        let take = Arc::new(upgrade(Arc::new(device()), Arc::new(Log::default())));
        let open = || {
            let take = take.clone();
            let head = "GET / HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                        Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: k\r\n\r\n";
            let mut s = connected(move |server| take(PATH, head.as_bytes()).unwrap()(server));
            let answer = read_head(&mut s);
            (s, answer)
        };
        let held: Vec<_> = (0..SESSIONS).map(|_| open()).collect();
        assert!(held.iter().all(|(_, a)| a.starts_with("HTTP/1.1 101 ")));
        assert!(open().1.starts_with("HTTP/1.1 503 "));
    }

    // A controller connects to the listener, writes and is answered after
    // the write applied, and is notified of it.
    #[test]
    fn a_session_runs_over_a_websocket() {
        let log: Arc<Log> = Arc::default();
        let take = upgrade(Arc::new(device()), log.clone());
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let head = read_head(&mut s);
            assert!(take("/x-nmos/node/v1.3/", head.as_bytes()).is_none());
            take(PATH, head.as_bytes()).unwrap()(s);
        });
        let (mut ws, _) = tungstenite::connect(format!("ws://{addr}{PATH}")).unwrap();
        let mut send = |m: Value| {
            ws.send(Message::text(m.to_string())).unwrap();
            serde_json::from_str::<Value>(ws.read().unwrap().to_text().unwrap()).unwrap()
        };
        assert_eq!(
            send(json!({"messageType": 3, "subscriptions": [9]}))["messageType"],
            4
        );
        let set = json!({"messageType": 0, "commands": [{"handle": 1, "oid": 9,
            "methodId": {"level": 1, "index": 2},
            "arguments": {"id": {"level": 2, "index": 1}, "value": false}}]});
        assert_eq!(send(set)["responses"][0]["result"]["status"], OK);
        let n: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(n["messageType"], 2);
        assert_eq!(n["notifications"][0]["eventData"]["value"], false);
    }
}
