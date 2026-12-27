//! What the IS-05 activations of a set make of its ports, read from the
//! committed state alike on every replica: the flow each input reads and
//! whether each output is written, from the activation's apply point on.
//!
//! ```text
//! no activation, or a port without IS-05 -> as configured
//! master_enable false, or no flow id -----> closed / not written
//! else -----------------------------------> the flow id / written
//! ```

use mfdk_replica::entry::IS05;
use mfdk_replica::observe::Observed;
use mfdk_rt::params::Route;
use serde_json::Value;

/// The IS-05 command that connects the port `name` of `role`, `sender` or
/// `receiver`.
pub fn command(role: &str, name: &str) -> String {
    format!("{IS05}{role}.{name}")
}

/// The command that connects each of `inputs`, by name.
pub fn receivers(inputs: &[(String, Value)]) -> Vec<String> {
    let command = |(name, _): &(String, Value)| command("receiver", name);
    inputs.iter().map(command).collect()
}

/// Whether the parameters `params` enable their port.
fn enabled(params: &Value) -> bool {
    params["master_enable"] == true
}

/// The flow a port's parameters `params` read or write; `None` closes it.
pub fn flow(params: &Value) -> Option<String> {
    let id = params["transport_params"][0]["mxl_flow_id"].as_str();
    id.filter(|_| enabled(params)).map(str::to_owned)
}

/// Whether the parameters `params`, as the log holds them, open their port.
pub fn open(params: &str) -> bool {
    serde_json::from_str(params).map_or(true, |p| flow(&p).is_some())
}

/// The parameters the port of `command` runs by at `t`, with their apply
/// point, once one was activated.
fn active(observed: &Observed, command: &str, t: u64) -> Option<(u64, Value)> {
    let (at, (params, _)) = observed.connections.get(command)?.active_at(t)?;
    Some((at, serde_json::from_str(params).ok()?))
}

/// What the input of `command` reads at `t`, once an activation routed it.
pub fn route_at(observed: &Observed, command: &str, t: u64) -> Option<Route> {
    active(observed, command, t).map(|(at, p)| Route { at, flow: flow(&p) })
}

/// Whether the output of `command` is written at `t`.
pub fn written_at(observed: &Observed, command: &str, t: u64) -> bool {
    active(observed, command, t).is_none_or(|(_, p)| flow(&p).is_some())
}

/// What an input reads once an IS-05 command of the arguments `args`
/// applied at `at`; `None` for one that activates nothing.
pub fn activates(at: u64, args: &[u8]) -> Option<Route> {
    let args: Value = serde_json::from_slice(args).ok()?;
    args["activation"].is_object().then(|| Route {
        at,
        flow: flow(&args["params"]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const RX: &str = "mfdk.is05.receiver.in";

    fn args(enable: bool, flow: Value) -> Vec<u8> {
        let params = json!({"master_enable": enable, "transport_params": [{"mxl_flow_id": flow}]});
        (json!({"params": params, "activation": {"mode": "activate_immediate"}}).to_string()).into()
    }

    // A port follows its activations from each one's apply point on and
    // not before; one disabled, or left without a flow, is closed.
    #[test]
    fn a_port_follows_its_activations_from_their_apply_points() {
        let mut o = Observed::default();
        assert_eq!(route_at(&o, RX, 500), None);
        assert!(written_at(&o, RX, 500));
        o.activate(RX, &args(true, json!("b")), 100);
        o.activate(RX, &args(false, json!("b")), 200);
        o.activate(RX, &args(true, Value::Null), 300);
        let route = |at, flow: Option<&str>| {
            let flow = flow.map(str::to_owned);
            Some(Route { at, flow })
        };
        assert_eq!(route_at(&o, RX, 99), None);
        assert_eq!(route_at(&o, RX, 100), route(100, Some("b")));
        assert_eq!(route_at(&o, RX, 200), route(200, None));
        assert_eq!(route_at(&o, RX, 300), route(300, None));
        let written = [99, 100, 200, 300].map(|t| written_at(&o, RX, t));
        assert_eq!(written, [true, true, false, false]);
    }
}
