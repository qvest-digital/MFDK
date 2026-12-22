//! The IS-05 Connection API of an instance's MXL senders and receivers.
//!
//! Every replica answers from the same replicated state, which
//! [`Backend::state`] reads; a PATCH is checked here, then submitted as
//! one IS-05 command of its port, which stages at its commit and
//! activates at its apply point.
//!
//! ```text
//! PATCH /single/<senders|receivers>/<id>/staged
//!   -> schema and constraints               400
//!   -> mode null, an activation pending     cancel it, 200, or 500 once
//!                                           it applies all the same
//!   -> receiver flow known and refused      400
//!   -> "auto" unresolved, activating        500
//!   -> Backend::submit                      200 staged or immediate,
//!                                           202 scheduled, 423, 503
//! ```

use std::sync::Arc;

use mfdk_obs::ops::{AnyRoutes, Response};
use serde_json::{Map, Value, json};

use crate::TRANSPORT;
use crate::node::error;

/// The IS-05 version served.
pub const API_VERSION: &str = "v1.2";
/// The Device control type of the Connection API.
pub const CONTROL: &str = "urn:x-nmos:control:sr-ctrl/v1.2";

const MODES: [&str; 3] = [
    "activate_immediate",
    "activate_scheduled_absolute",
    "activate_scheduled_relative",
];

/// A sender or a receiver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Sender,
    Receiver,
}

/// A port the API serves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Port {
    pub role: Role,
    /// Its IS-04 id.
    pub id: String,
    /// The IS-05 command its PATCHes travel as.
    pub command: String,
    /// The MXL flow it writes or reads from its start, if any.
    pub flow: Option<String>,
}

/// What the replicated state holds for a port: the staged parameters, the
/// activation pending until its apply point, and the active parameters
/// with the activation that made them and its apply point. `None` stands
/// for the parameters the port starts with.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    pub staged: Option<Value>,
    pub pending: Option<(Value, u64)>,
    pub active: Option<(Value, Value, u64)>,
}

/// A refusal: the HTTP status and why.
pub type Refusal = (u16, String);

/// A write that did not succeed: the refusal, and whether it can still
/// apply.
pub type Failed = (Refusal, bool);

/// What the API needs of the replica that serves it.
pub trait Backend: Send + Sync {
    /// The state of `port` now.
    fn state(&self, port: &Port) -> State;
    /// The MXL domain's id, once its definition was read.
    fn domain(&self) -> Option<String>;
    /// Refuses a flow `port` is to read when this replica holds it and it
    /// does not fit; an absent flow passes.
    fn check(&self, port: &Port, flow: &str) -> Result<(), Refusal>;
    /// The time, TAI ns.
    fn now(&self) -> u64;
    /// Submits the command of `port` with `args`, `{"params", "activation"}`,
    /// received at `received`, and answers with the status and the
    /// activation's apply point, or as [`Failed`].
    fn submit(&self, port: &Port, args: Value, received: u64)
    -> Result<(u16, Option<u64>), Failed>;
    /// Cancels the activation pending on `port`, or fails once it applies
    /// all the same.
    fn cancel(&self, port: &Port) -> Result<(), Failed>;
    /// Told the status each PATCH of `port` is answered with, and whether
    /// it `wrote`: something of it applied, or still can.
    fn answered(&self, port: &Port, status: u16, wrote: bool);
}

/// `ns` as IS-05 writes an instant, `<seconds>:<nanoseconds>`.
fn time(ns: u64) -> String {
    crate::version(ns)
}

fn uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_digit() || (b'a'..=b'f').contains(c),
        })
}

impl Port {
    /// The parameters it starts with: the flow it starts with, enabled
    /// when it has one, in the MXL domain `domain`.
    pub fn initial(&self, domain: Option<&str>) -> Value {
        let mut p = json!({
            "master_enable": self.role == Role::Sender || self.flow.is_some(),
            "transport_params": [{"mxl_flow_id": self.flow, "mxl_domain_id": domain}],
        });
        match self.role {
            Role::Sender => p["receiver_id"] = Value::Null,
            Role::Receiver => {
                p["sender_id"] = Value::Null;
                p["transport_file"] = json!({"data": null, "type": null});
            }
        }
        p
    }

    /// The stored `params` as this process has the port: a sender's flow and
    /// the domain have one possible id each, which the start's configuration
    /// gives and a release can change under the log.
    fn current(&self, mut params: Value, domain: Option<&str>) -> Value {
        let Some(leg) = params.pointer_mut("/transport_params/0") else {
            return params;
        };
        let flow = self.flow.as_deref().filter(|_| self.role == Role::Sender);
        for (key, id) in [("mxl_flow_id", flow), ("mxl_domain_id", domain)] {
            if let Some(id) = id.filter(|_| leg[key].as_str().is_some_and(uuid)) {
                leg[key] = id.into();
            }
        }
        params
    }

    /// The constraints: a sender writes only its flow, both only in the
    /// domain; a receiver's flow is not enumerated.
    pub fn constraints(&self, domain: Option<&str>) -> Value {
        let one = |v: Option<&str>| v.map_or(json!({}), |v| json!({"enum": [v]}));
        let flow = match self.role {
            Role::Sender => one(self.flow.as_deref()),
            Role::Receiver => json!({}),
        };
        json!([{"mxl_flow_id": flow, "mxl_domain_id": one(domain)}])
    }

    /// The staged parameters `params` merged with the PATCH `patch`,
    /// refused 400 when it is not a valid MXL PATCH of this port.
    fn merge(&self, mut params: Value, patch: &Map<String, Value>) -> Result<Value, Refusal> {
        let bad = |why: String| Err((400, why));
        let other = match self.role {
            Role::Sender => "receiver_id",
            Role::Receiver => "sender_id",
        };
        for (key, value) in patch {
            match key.as_str() {
                "activation" => {}
                "master_enable" if value.is_boolean() => params[key] = value.clone(),
                k if k == other && (value.is_null() || value.as_str().is_some_and(uuid)) => {
                    params[key] = value.clone()
                }
                "transport_file" if self.role == Role::Receiver => {
                    if value["data"] != Value::Null || value["type"] != Value::Null {
                        return bad("an MXL receiver takes no transport file".into());
                    }
                }
                "transport_params" => {
                    let Some([leg]) = value.as_array().map(Vec::as_slice) else {
                        return bad("transport_params holds one leg".into());
                    };
                    let Some(leg) = leg.as_object() else {
                        return bad("a leg is an object".into());
                    };
                    for (name, v) in leg {
                        let auto = v == "auto";
                        let ok = match name.as_str() {
                            "mxl_flow_id" if auto => self.role == Role::Sender,
                            "mxl_flow_id" | "mxl_domain_id" => {
                                v.is_null() || auto || v.as_str().is_some_and(uuid)
                            }
                            _ => false,
                        };
                        if !ok {
                            return bad(format!("{name} {v} is not a value of this port"));
                        }
                        params["transport_params"][0][name] = v.clone();
                    }
                }
                _ => return bad(format!("{key} {value} is not a field of this port")),
            }
        }
        Ok(params)
    }

    /// `params` with each "auto" resolved, refused 500 when one cannot
    /// be.
    fn resolve(&self, mut params: Value, domain: Option<&str>) -> Result<Value, Refusal> {
        let leg = &mut params["transport_params"][0];
        for (name, value) in [
            ("mxl_flow_id", self.flow.as_deref()),
            ("mxl_domain_id", domain),
        ] {
            if leg[name] == "auto" {
                leg[name] = json!(value.ok_or((500, format!("{name} auto cannot be resolved")))?);
            }
        }
        Ok(params)
    }

    /// The flow `params` reads or writes, by the constraints refused 400.
    fn admissible(&self, params: &Value, domain: Option<&str>) -> Result<(), Refusal> {
        let leg = &params["transport_params"][0];
        let off = |name: &str, allowed: Option<&str>| {
            let v = leg[name].as_str().filter(|v| *v != "auto");
            v.zip(allowed).is_some_and(|(v, a)| v != a)
        };
        if off("mxl_domain_id", domain)
            || (self.role == Role::Sender && off("mxl_flow_id", self.flow.as_deref()))
        {
            return Err((
                400,
                "a transport parameter is outside the constraints".into(),
            ));
        }
        Ok(())
    }
}

/// An activation object as IS-05 answers it.
fn activation(requested: Option<&Value>, at: Option<u64>) -> Value {
    let field = |k: &str| requested.map_or(Value::Null, |r| r[k].clone());
    json!({
        "mode": field("mode"),
        "requested_time": field("requested_time"),
        "activation_time": at.map(time),
    })
}

/// The `/staged` document of `port` in `state`.
pub fn staged(port: &Port, state: &State, domain: Option<&str>) -> Value {
    let mut doc = match &state.staged {
        Some(params) => port.current(params.clone(), domain),
        None => port.initial(domain),
    };
    doc["activation"] = match &state.pending {
        Some((requested, at)) => activation(Some(requested), Some(*at)),
        None => activation(None, None),
    };
    doc
}

/// The `/active` document of `port` in `state`.
pub fn active(port: &Port, state: &State, domain: Option<&str>) -> Value {
    match &state.active {
        Some((params, requested, at)) => {
            let mut doc = port.current(params.clone(), domain);
            doc["activation"] = activation(Some(requested), Some(*at));
            doc
        }
        None => {
            let mut doc = port.initial(domain);
            doc["activation"] = activation(None, None);
            doc
        }
    }
}

/// [`patch`], and `backend` told the answer.
fn told(
    port: &Port,
    backend: &dyn Backend,
    body: &Value,
    received: u64,
) -> Result<(u16, Value), Refusal> {
    let mut wrote = false;
    let answer = patch(port, backend, body, received, &mut wrote);
    let status = match &answer {
        Ok((status, _)) | Err((status, _)) => *status,
    };
    backend.answered(port, status, wrote);
    answer
}

/// The outcome `r` of a write, `wrote` set when it applied or still can.
fn noted<T>(wrote: &mut bool, r: Result<T, Failed>) -> Result<T, Refusal> {
    *wrote |= r.as_ref().map_or_else(|(_, may)| *may, |_| true);
    r.map_err(|(why, _)| why)
}

/// A PATCH of `port`'s staged parameters received at `received`: the status
/// and the document it answers with. While an activation is pending, 423
/// to every PATCH but one that cancels it. Sets `wrote` once something of
/// it applied, or can still.
pub fn patch(
    port: &Port,
    backend: &dyn Backend,
    body: &Value,
    received: u64,
    wrote: &mut bool,
) -> Result<(u16, Value), Refusal> {
    let Some(fields) = body.as_object() else {
        return Err((400, "the body is no object".into()));
    };
    let domain = backend.domain();
    let domain = domain.as_deref();
    let state = backend.state(port);
    let requested = fields.get("activation");
    let mode = match requested {
        None => None,
        Some(a) => {
            let keys = a.as_object().is_some_and(|o| {
                o.keys().all(|k| k == "mode" || k == "requested_time") && o.contains_key("mode")
            });
            let mode = &a["mode"];
            let time = &a["requested_time"];
            let instant = time.as_str().is_some_and(|t| parse_time(t).is_some());
            let valid = keys
                && match mode.as_str() {
                    None => mode.is_null(),
                    Some("activate_immediate") => time.is_null(),
                    Some(m) => MODES.contains(&m) && instant,
                };
            if !valid {
                return Err((400, "activation is no valid activation".into()));
            }
            Some(mode.as_str())
        }
    };
    if let Some((_, at)) = &state.pending
        && mode != Some(None)
    {
        let why = format!("an activation is pending until {}", time(*at));
        return Err((423, why));
    }
    // Nothing staged is judged by a PATCH that only cancels.
    if mode == Some(None) && fields.len() == 1 {
        if state.pending.is_some() {
            noted(wrote, backend.cancel(port))?;
        }
        let mut params = staged(port, &state, domain);
        params["activation"] = activation(None, None);
        return Ok((200, params));
    }
    let base = staged(port, &state, domain);
    let mut params = port.merge(base, fields)?;
    params
        .as_object_mut()
        .expect("an object")
        .remove("activation");
    port.admissible(&params, domain)?;
    // One left disabled reads no flow; the PATCH that enables it is checked.
    if port.role == Role::Receiver
        && params["master_enable"] == true
        && let Some(flow) = params["transport_params"][0]["mxl_flow_id"].as_str()
    {
        backend.check(port, flow)?;
    }
    let (status, at, requested) = match mode {
        // A null mode cancels what is pending, and stages the rest.
        Some(None) => {
            if state.pending.is_some() {
                noted(wrote, backend.cancel(port))?;
            }
            let args = json!({"params": params, "activation": null});
            {
                let sent = noted(wrote, backend.submit(port, args, received))?;
                (sent.0, None, None)
            }
        }
        Some(Some(_)) => {
            let resolved = port.resolve(params.clone(), domain)?;
            let requested = requested.cloned();
            let args = json!({"params": resolved, "activation": requested});
            let (status, at) = noted(wrote, backend.submit(port, args, received))?;
            (status, at, requested)
        }
        None => {
            let args = json!({"params": params, "activation": null});
            {
                let sent = noted(wrote, backend.submit(port, args, received))?;
                (sent.0, None, None)
            }
        }
    };
    params["activation"] = activation(requested.as_ref(), at);
    Ok((status, params))
}

/// `<seconds>:<nanoseconds>` as ns.
pub fn parse_time(s: &str) -> Option<u64> {
    let (secs, nanos) = s.split_once(':')?;
    let digits =
        |p: &str, most| (1..=most).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit());
    // The log and the state keep the text: no more digits than a value has.
    if !digits(secs, 20) || !digits(nanos, 9) {
        return None;
    }
    let nanos: u64 = nanos.parse().ok().filter(|n| *n < 1_000_000_000)?;
    secs.parse::<u64>()
        .ok()?
        .checked_mul(1_000_000_000)?
        .checked_add(nanos)
}

/// The Connection API's routes over `ports` and `backend`.
pub fn routes(ports: Vec<Port>, backend: Arc<dyn Backend>) -> Arc<AnyRoutes> {
    Arc::new(move |method: &str, path: &str, body: &[u8]| {
        answer(&ports, &*backend, method, path, body)
    })
}

fn answer(ports: &[Port], b: &dyn Backend, method: &str, path: &str, body: &[u8]) -> Response {
    let list = |v: &[&str]| Response::json(200, &json!(v));
    let path = path.trim_end_matches('/');
    let Some(rest) = path.strip_prefix("/x-nmos/connection") else {
        return error(404, "no such resource");
    };
    if method == "OPTIONS" {
        return Response::text(200, "");
    }
    let get = matches!(method, "GET" | "HEAD");
    if rest.is_empty() {
        return list(&[&format!("{API_VERSION}/")]);
    }
    let Some(rest) = rest.strip_prefix(&format!("/{API_VERSION}")) else {
        return error(404, "no such version");
    };
    let role = |plural: &str| match plural {
        "senders" => Some(Role::Sender),
        "receivers" => Some(Role::Receiver),
        _ => None,
    };
    let parts: Vec<&str> = rest.split('/').skip(1).collect();
    match (method, parts.as_slice()) {
        (_, []) if get => list(&["bulk/", "single/"]),
        (_, ["bulk" | "single"]) if get => list(&["senders/", "receivers/"]),
        ("POST", ["bulk", plural]) if role(plural).is_some() => {
            bulk(ports, b, role(plural).expect("checked"), body)
        }
        (_, ["bulk", plural]) if role(plural).is_some() => Response {
            allow: "POST",
            ..error(405, "bulk takes POST")
        },
        (_, ["single", plural]) if get && role(plural).is_some() => {
            let r = role(plural);
            let ids = ports.iter().filter(|p| Some(p.role) == r);
            Response::json(
                200,
                &json!(ids.map(|p| format!("{}/", p.id)).collect::<Vec<_>>()),
            )
        }
        (_, ["single", plural, id, rest @ ..]) => {
            let Some(port) = ports
                .iter()
                .find(|p| Some(p.role) == role(plural) && p.id == *id)
            else {
                return error(404, "no such port");
            };
            single(port, b, method, rest, body)
        }
        _ => error(404, "no such resource"),
    }
}

fn single(port: &Port, b: &dyn Backend, method: &str, rest: &[&str], body: &[u8]) -> Response {
    let get = matches!(method, "GET" | "HEAD");
    let domain = b.domain();
    let domain = domain.as_deref();
    match (method, rest) {
        (_, []) if get => {
            let mut all = vec!["constraints/", "staged/", "active/", "transporttype/"];
            if port.role == Role::Sender {
                all.push("transportfile/");
            }
            Response::json(200, &json!(all))
        }
        (_, ["constraints"]) if get => Response::json(200, &port.constraints(domain)),
        (_, ["staged"]) if get => Response::json(200, &staged(port, &b.state(port), domain)),
        (_, ["active"]) if get => Response::json(200, &active(port, &b.state(port), domain)),
        (_, ["transporttype"]) if get => Response::json(200, &json!(TRANSPORT)),
        (_, ["transportfile"]) if get && port.role == Role::Sender => {
            error(404, "MXL has no transport file")
        }
        ("PATCH", ["staged"]) => {
            let parsed = serde_json::from_slice(body);
            match parsed
                .map_err(|e| (400, e.to_string()))
                .and_then(|v| told(port, b, &v, b.now()))
            {
                Ok((status, doc)) => Response::json(status, &doc),
                Err((status, why)) => error(status, &why),
            }
        }
        (_, ["staged"]) => Response {
            allow: "GET, HEAD, PATCH",
            ..error(405, "staged takes GET and PATCH")
        },
        (_, [_]) if !get => error(405, "read only"),
        _ => error(404, "no such resource"),
    }
}

fn bulk(ports: &[Port], b: &dyn Backend, role: Role, body: &[u8]) -> Response {
    let Ok(Value::Array(items)) = serde_json::from_slice::<Value>(body) else {
        return error(400, "the body is no array");
    };
    let mut named = std::collections::BTreeSet::new();
    for item in &items {
        let Some(id) = item["id"].as_str().filter(|_| item["params"].is_object()) else {
            return error(400, "each item holds an id and its params");
        };
        if !named.insert(id) {
            return error(400, &format!("{id} is named twice"));
        }
    }
    let received = b.now();
    let one = |item: &Value| {
        let id = item["id"].as_str().unwrap_or_default();
        let port = ports.iter().find(|p| p.role == role && p.id == id);
        let outcome = match port {
            None => Err((404, "no such port".to_string())),
            Some(port) => told(port, b, &item["params"], received),
        };
        match outcome {
            Ok((code, _)) => json!({"id": id, "code": code}),
            Err((code, why)) => json!({"id": id, "code": code, "error": why, "debug": null}),
        }
    };
    // Sent together, the ports' immediate activations reach the leader in
    // one turn, as each waits for its own to apply. No more at once than
    // there are ports: a longer body names one that is none.
    let answers = items.chunks(ports.len().max(1)).flat_map(|items| {
        std::thread::scope(|s| {
            let sent: Vec<_> = items.iter().map(|i| s.spawn(move || one(i))).collect();
            sent.into_iter()
                .map(|t| t.join().unwrap_or_else(|_| json!({"code": 500})))
                .collect::<Vec<_>>()
        })
    });
    Response::json(200, &Value::Array(answers.collect()))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    const FLOW: &str = "5fbec3b1-1b0f-417d-9059-8b94a47197ed";
    const OTHER: &str = "c3c5d0d8-6d1b-4b0e-9f2f-6f5e0b4f2a10";
    const DOMAIN: &str = "92c696c2-66f9-4d86-8a87-13135d847189";

    /// A backend that records what it submits and answers scheduled
    /// activations 202 at their requested instant, immediate ones 200 at
    /// 7 s, and refuses `OTHER` as a known flow that does not fit.
    #[derive(Default)]
    struct Fake {
        state: Mutex<State>,
        sent: Mutex<Vec<Value>>,
        cancelled: Mutex<u32>,
        /// The time, a second on at each read, and when each came.
        clock: std::sync::atomic::AtomicU64,
        received: Mutex<Vec<u64>>,
        answered: Mutex<Vec<(u16, bool)>>,
    }

    impl Backend for Fake {
        fn state(&self, _: &Port) -> State {
            self.state.lock().unwrap().clone()
        }
        fn domain(&self) -> Option<String> {
            Some(DOMAIN.into())
        }
        fn check(&self, _: &Port, flow: &str) -> Result<(), Refusal> {
            match flow {
                OTHER => Err((400, "caps".into())),
                _ => Ok(()),
            }
        }
        fn now(&self) -> u64 {
            self.clock
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        }
        fn submit(
            &self,
            _: &Port,
            args: Value,
            received: u64,
        ) -> Result<(u16, Option<u64>), Failed> {
            self.sent.lock().unwrap().push(args.clone());
            self.received.lock().unwrap().push(received);
            Ok(match args["activation"]["mode"].as_str() {
                None => (200, None),
                Some("activate_immediate") => (200, Some(7_000_000_000)),
                Some(_) => {
                    let t = args["activation"]["requested_time"].as_str().unwrap();
                    (202, parse_time(t))
                }
            })
        }
        fn cancel(&self, _: &Port) -> Result<(), Failed> {
            *self.cancelled.lock().unwrap() += 1;
            Ok(())
        }
        fn answered(&self, _: &Port, status: u16, wrote: bool) {
            self.answered.lock().unwrap().push((status, wrote));
        }
    }

    fn port(role: Role) -> Port {
        Port {
            role,
            id: "45971d3a-bd84-5754-8e3f-18b445360dce".into(),
            command: "mfdk.is05.receiver.cam-a".into(),
            flow: Some(FLOW.into()),
        }
    }

    fn call(r: &Arc<AnyRoutes>, method: &str, path: &str, body: Value) -> (u16, Value) {
        let r = r(method, path, body.to_string().as_bytes());
        (
            r.status,
            serde_json::from_slice(&r.body).unwrap_or(Value::Null),
        )
    }

    const BASE: &str =
        "/x-nmos/connection/v1.2/single/receivers/45971d3a-bd84-5754-8e3f-18b445360dce";

    // A receiver's flow is never enumerated, so a controller may route
    // any flow to it, and the domain is fixed; a sender has one flow.
    #[test]
    fn constraints_enumerate_the_domain_and_only_a_senders_flow() {
        let routes = routes(vec![port(Role::Receiver)], Arc::new(Fake::default()));
        let (s, c) = call(&routes, "GET", &format!("{BASE}/constraints"), Value::Null);
        assert_eq!(s, 200);
        assert_eq!(
            c,
            json!([{"mxl_flow_id": {}, "mxl_domain_id": {"enum": [DOMAIN]}}])
        );
        let sender = port(Role::Sender).constraints(Some(DOMAIN));
        assert_eq!(sender[0]["mxl_flow_id"], json!({"enum": [FLOW]}));
        let (s, t) = call(
            &routes,
            "GET",
            &format!("{BASE}/transporttype"),
            Value::Null,
        );
        assert_eq!((s, t), (200, json!(TRANSPORT)));
        assert_eq!(
            call(
                &routes,
                "GET",
                &format!("{BASE}/transportfile"),
                Value::Null
            )
            .0,
            404
        );
    }

    // A receiver starts reading its flow, and a PATCH without an
    // activation stages only, answered 200 with nothing active changed.
    #[test]
    fn a_port_starts_enabled_on_its_flow_and_a_patch_only_stages() {
        let fake = Arc::new(Fake::default());
        let routes = routes(vec![port(Role::Receiver)], fake.clone());
        let (_, active) = call(&routes, "GET", &format!("{BASE}/active"), Value::Null);
        assert_eq!(active["master_enable"], true);
        assert_eq!(active["transport_params"][0]["mxl_flow_id"], FLOW);
        assert_eq!(active["activation"]["mode"], Value::Null);
        let body = json!({"transport_params": [{"mxl_flow_id": OTHER.replace('c', "d")}]});
        let (s, doc) = call(&routes, "PATCH", &format!("{BASE}/staged"), body);
        assert_eq!(s, 200, "{doc}");
        assert_eq!(fake.sent.lock().unwrap()[0]["activation"], Value::Null);
    }

    // Auto resolves at the activation, which is submitted with the
    // request verbatim; a scheduled one answers 202 with its apply point.
    #[test]
    fn an_activation_is_submitted_resolved_and_answers_its_apply_point() {
        let fake = Arc::new(Fake::default());
        let routes = routes(vec![port(Role::Receiver)], fake.clone());
        let body = json!({
            "transport_params": [{"mxl_domain_id": "auto"}],
            "activation": {"mode": "activate_scheduled_absolute", "requested_time": "12:5"},
        });
        let (s, doc) = call(&routes, "PATCH", &format!("{BASE}/staged"), body);
        assert_eq!(s, 202, "{doc}");
        assert_eq!(doc["activation"]["activation_time"], "12:5");
        assert_eq!(doc["activation"]["requested_time"], "12:5");
        let sent = fake.sent.lock().unwrap()[0].clone();
        assert_eq!(
            sent["params"]["transport_params"][0]["mxl_domain_id"],
            DOMAIN
        );
        assert_eq!(sent["activation"]["mode"], "activate_scheduled_absolute");
        let now = json!({"activation": {"mode": "activate_immediate"}});
        let (s, doc) = call(&routes, "PATCH", &format!("{BASE}/staged"), now);
        assert_eq!(
            (s, doc["activation"]["activation_time"].clone()),
            (200, json!("7:0"))
        );
    }

    // The replicated state keeps a requested time as written, so one padded
    // to any length is refused before it is submitted.
    #[test]
    fn a_padded_requested_time_is_refused() {
        let fake = Arc::new(Fake::default());
        let routes = routes(vec![port(Role::Receiver)], fake.clone());
        for time in [
            format!("{}2:0", "0".repeat(1000)),
            format!("2:{}", "0".repeat(1000)),
        ] {
            let a = json!({"mode": "activate_scheduled_relative", "requested_time": time});
            let body = json!({"activation": a});
            assert_eq!(
                call(&routes, "PATCH", &format!("{BASE}/staged"), body).0,
                400
            );
        }
        assert!(fake.sent.lock().unwrap().is_empty());
    }

    // A receiver refuses auto for its flow, a known flow its caps refuse,
    // and a transport file; an absent flow is admitted. The backend is told
    // each answer, the refusals too, and which PATCH wrote something.
    #[test]
    fn a_receiver_refuses_what_it_cannot_read() {
        let fake = Arc::new(Fake::default());
        let routes = routes(vec![port(Role::Receiver)], fake.clone());
        let staged = format!("{BASE}/staged");
        let leg = |v: Value| json!({"transport_params": [{"mxl_flow_id": v}]});
        assert_eq!(call(&routes, "PATCH", &staged, leg(json!("auto"))).0, 400);
        assert_eq!(call(&routes, "PATCH", &staged, leg(json!(OTHER))).0, 400);
        assert_eq!(call(&routes, "PATCH", &staged, leg(json!(FLOW))).0, 200);
        assert_eq!(call(&routes, "PATCH", &staged, leg(Value::Null)).0, 200);
        let file = json!({"transport_file": {"data": "v=0", "type": "application/sdp"}});
        assert_eq!(call(&routes, "PATCH", &staged, file).0, 400);
        let answers = [400, 400, 200, 200, 400].map(|s| (s, s == 200));
        assert_eq!(*fake.answered.lock().unwrap(), answers);
        let two = json!({"transport_params": [{}, {}]});
        assert_eq!(call(&routes, "PATCH", &staged, two).0, 400);
        let late = json!({"activation": {"mode": "activate_immediate", "requested_time": "1:0"}});
        assert_eq!(call(&routes, "PATCH", &staged, late).0, 400);
    }

    // A null mode cancels the activation pending, which /staged shows
    // with its apply point until then.
    #[test]
    fn a_null_mode_cancels_the_activation_staged_shows() {
        let fake = Arc::new(Fake::default());
        let requested = json!({"mode": "activate_scheduled_relative", "requested_time": "2:0"});
        fake.state.lock().unwrap().pending = Some((requested, 9_000_000_000));
        let routes = routes(vec![port(Role::Receiver)], fake.clone());
        let (_, doc) = call(&routes, "GET", &format!("{BASE}/staged"), Value::Null);
        assert_eq!(doc["activation"]["activation_time"], "9:0");
        assert_eq!(doc["activation"]["requested_time"], "2:0");
        let cancel = json!({"activation": {"mode": null}});
        assert_eq!(
            call(&routes, "PATCH", &format!("{BASE}/staged"), cancel).0,
            200
        );
        assert_eq!(*fake.cancelled.lock().unwrap(), 1);
        assert_eq!(
            *fake.sent.lock().unwrap(),
            [json!(null); 0],
            "nothing to stage"
        );
        // Until then any other PATCH is refused, a stage included.
        let staged = format!("{BASE}/staged");
        let now = json!({"activation": {"mode": "activate_immediate"}});
        for body in [now, json!({"master_enable": false})] {
            assert_eq!(call(&routes, "PATCH", &staged, body).0, 423);
        }
        let both = json!({"master_enable": false, "activation": {"mode": null}});
        assert_eq!(call(&routes, "PATCH", &staged, both).0, 200);
        assert_eq!(
            fake.sent.lock().unwrap()[0]["params"]["master_enable"],
            false
        );
    }

    // A sender writes only its own flow; auto resolves to it.
    #[test]
    fn a_sender_takes_only_its_own_flow() {
        let mut sender = port(Role::Sender);
        sender.id = "db3dd688-81d2-5503-9247-ac8c75580665".into();
        let fake = Arc::new(Fake::default());
        let routes = routes(vec![sender], fake.clone());
        let staged =
            "/x-nmos/connection/v1.2/single/senders/db3dd688-81d2-5503-9247-ac8c75580665/staged";
        let leg = |v: &str| {
            json!({"transport_params": [{"mxl_flow_id": v}],
                   "activation": {"mode": "activate_immediate"}})
        };
        assert_eq!(call(&routes, "PATCH", staged, leg(OTHER)).0, 400);
        assert_eq!(call(&routes, "PATCH", staged, leg("auto")).0, 200);
        let sent = &fake.sent.lock().unwrap()[0];
        assert_eq!(sent["params"]["transport_params"][0]["mxl_flow_id"], FLOW);
    }

    // The ports of a bulk are received at one instant, from which a
    // relative activation counts, so they switch at one tick.
    #[test]
    fn the_ports_of_a_bulk_are_received_at_one_instant() {
        let mut other = port(Role::Receiver);
        (other.id, other.command) = (OTHER.into(), "mfdk.is05.receiver.cam-b".into());
        let fake = Arc::new(Fake::default());
        let ports = vec![port(Role::Receiver), other];
        let id = ports[0].id.clone();
        let routes = routes(ports, fake.clone());
        let relative = json!({"activation":
            {"mode": "activate_scheduled_relative", "requested_time": "2:0"}});
        let body = json!([{"id": id, "params": relative}, {"id": OTHER, "params": relative}]);
        let bulk = "/x-nmos/connection/v1.2/bulk/receivers";
        let (_, out) = call(&routes, "POST", bulk, body);
        assert_eq!(
            (&out[0]["code"], &out[1]["code"]),
            (&json!(202), &json!(202))
        );
        assert_eq!(*fake.received.lock().unwrap(), [0, 0]);
    }

    // The flow a scheduled activation names appears and does not fit. The
    // activation can still be cancelled, and the receiver switched off,
    // which reads nothing; enabling it is refused.
    #[test]
    fn a_staged_flow_that_does_not_fit_blocks_neither_a_cancel_nor_a_switch_off() {
        let fake = Arc::new(Fake::default());
        let requested = json!({"mode": "activate_scheduled_relative", "requested_time": "2:0"});
        let mut misfit = port(Role::Receiver).initial(Some(DOMAIN));
        misfit["transport_params"][0]["mxl_flow_id"] = json!(OTHER);
        *fake.state.lock().unwrap() = State {
            staged: Some(misfit),
            pending: Some((requested, 9_000_000_000)),
            active: None,
        };
        let routes = routes(vec![port(Role::Receiver)], fake.clone());
        let patch = |body| call(&routes, "PATCH", &format!("{BASE}/staged"), body);
        let (status, doc) = patch(json!({"activation": {"mode": null}}));
        assert_eq!(status, 200, "{doc}");
        assert_eq!(*fake.cancelled.lock().unwrap(), 1);
        fake.state.lock().unwrap().pending = None;
        let now = json!({"mode": "activate_immediate"});
        let (status, doc) = patch(json!({"master_enable": false, "activation": now}));
        assert_eq!(status, 200, "{doc}");
        let (status, _) = patch(json!({"master_enable": true, "activation": now}));
        assert_eq!(status, 400);
    }

    // A body that names a port twice, or an item without an id or its
    // params, is refused whole.
    #[test]
    fn a_malformed_bulk_is_refused_before_any_port_is_patched() {
        let fake = Arc::new(Fake::default());
        let port = port(Role::Receiver);
        let item = json!({"id": port.id, "params": {"master_enable": false}});
        let routes = routes(vec![port], fake.clone());
        for body in [
            json!([item, item]),
            json!([item, {"params": {}}]),
            json!([item, {"id": OTHER}]),
        ] {
            let bulk = "/x-nmos/connection/v1.2/bulk/receivers";
            assert_eq!(call(&routes, "POST", bulk, body).0, 400);
        }
        assert!(fake.sent.lock().unwrap().is_empty());
    }

    // A bulk request answers each port with its own code.
    #[test]
    fn bulk_answers_each_port() {
        let routes = routes(vec![port(Role::Receiver)], Arc::new(Fake::default()));
        let body = json!([
            {"id": "45971d3a-bd84-5754-8e3f-18b445360dce", "params": {"master_enable": false}},
            {"id": OTHER, "params": {}},
        ]);
        let (s, out) = call(
            &routes,
            "POST",
            "/x-nmos/connection/v1.2/bulk/receivers",
            body,
        );
        assert_eq!(s, 200);
        assert_eq!(out[0]["code"], 200);
        assert_eq!(out[1]["code"], 404);
        let get = call(
            &routes,
            "GET",
            "/x-nmos/connection/v1.2/bulk/receivers",
            Value::Null,
        );
        assert_eq!(get.0, 405);
        let raw = |path: &str| routes("DELETE", path, b"").allow;
        assert_eq!(raw("/x-nmos/connection/v1.2/bulk/receivers"), "POST");
        assert_eq!(raw(&format!("{BASE}/staged")), "GET, HEAD, PATCH");
        let (_, ids) = call(
            &routes,
            "GET",
            "/x-nmos/connection/v1.2/single/receivers/",
            Value::Null,
        );
        assert_eq!(ids, json!(["45971d3a-bd84-5754-8e3f-18b445360dce/"]));
    }

    // A release that gives an output another flow, or runs in another
    // domain, keeps the log and what it stored of the port. The documents
    // name what the port has now, and a plain switch-off is not refused for
    // ids the client never sent. A null and an "auto" stay as they are, and
    // so does the flow a receiver was routed to.
    #[test]
    fn stored_ids_follow_a_release_that_changes_them() {
        let mut p = port(Role::Sender);
        p.flow = Some(OTHER.into());
        let params = |flow: Value| {
            json!({"master_enable": true, "receiver_id": null, "transport_params":
                [{"mxl_flow_id": flow, "mxl_domain_id": OTHER}]})
        };
        let old = params(json!(FLOW));
        let state = State {
            staged: Some(old.clone()),
            pending: None,
            active: Some((old, json!({"mode": "activate_immediate"}), 1)),
        };
        let leg = |doc: Value| doc["transport_params"][0].clone();
        let now = json!({"mxl_flow_id": OTHER, "mxl_domain_id": DOMAIN});
        assert_eq!(leg(staged(&p, &state, Some(DOMAIN))), now);
        assert_eq!(leg(active(&p, &state, Some(DOMAIN))), now);
        for kept in [Value::Null, json!("auto")] {
            let doc = p.current(params(kept.clone()), Some(DOMAIN));
            assert_eq!(leg(doc)["mxl_flow_id"], kept);
        }
        let fake = Fake::default();
        *fake.state.lock().unwrap() = state;
        let off = json!({"master_enable": false, "activation": {"mode": "activate_immediate"}});
        let answer = patch(&p, &fake, &off, 1, &mut false);
        assert!(answer.is_ok(), "{answer:?}");
        let mut receiver = port(Role::Receiver);
        receiver.flow = Some(OTHER.into());
        let doc = receiver.current(params(json!(FLOW)), Some(DOMAIN));
        assert_eq!(
            leg(doc),
            json!({"mxl_flow_id": FLOW, "mxl_domain_id": DOMAIN})
        );
    }
}
