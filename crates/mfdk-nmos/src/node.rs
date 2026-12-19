//! The IS-04 Node API, read only, over the instance's resources.

use std::sync::Arc;

use mfdk_obs::ops::{Response, Routes};
use serde_json::{Value, json};

use crate::{API_VERSION, Kind};

/// The Node API's routes; `resources` gives the resources in force at
/// each request.
pub fn routes(resources: impl Fn() -> Vec<(Kind, Value)> + Send + Sync + 'static) -> Arc<Routes> {
    Arc::new(move |path: &str| {
        let list = |v: &[&str]| Some(Response::json(200, &json!(v)));
        let path = path.trim_end_matches('/');
        match path {
            "" => return list(&["x-nmos/"]),
            "/x-nmos" => return list(&["node/"]),
            "/x-nmos/node" => return list(&[&format!("{API_VERSION}/")]),
            _ => {}
        }
        let rest = path.strip_prefix(&format!("/x-nmos/node/{API_VERSION}"))?;
        if rest.is_empty() {
            let all = [
                "self/",
                "devices/",
                "sources/",
                "flows/",
                "senders/",
                "receivers/",
            ];
            return list(&all);
        }
        let all = resources();
        let of = |kind: Kind| all.iter().filter(move |(k, _)| *k == kind).map(|(_, d)| d);
        if rest == "/self" {
            return of(Kind::Node).next().map(|d| Response::json(200, d));
        }
        let rest = rest.strip_prefix('/')?;
        let (plural, id) = match rest.split_once('/') {
            Some((plural, id)) => (plural, Some(id)),
            None => (rest, None),
        };
        let kinds = [
            Kind::Device,
            Kind::Source,
            Kind::Flow,
            Kind::Sender,
            Kind::Receiver,
        ];
        let kind = kinds.into_iter().find(|k| k.plural() == plural)?;
        match id {
            None => Some(Response::json(
                200,
                &Value::Array(of(kind).cloned().collect()),
            )),
            Some(id) => of(kind)
                .find(|d| d["id"] == id)
                .map(|d| Response::json(200, d)),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(routes: &Arc<Routes>, path: &str) -> Option<Value> {
        let r = routes(path)?;
        assert_eq!(r.status, 200, "{path}");
        Some(serde_json::from_slice(&r.body).unwrap())
    }

    #[test]
    fn it_serves_each_resource_by_its_collection_and_id() {
        let routes = routes(|| {
            vec![
                (Kind::Node, json!({"id": "n"})),
                (Kind::Device, json!({"id": "d"})),
                (Kind::Sender, json!({"id": "s1"})),
                (Kind::Sender, json!({"id": "s2"})),
            ]
        });
        assert_eq!(get(&routes, "/"), Some(json!(["x-nmos/"])));
        assert_eq!(get(&routes, "/x-nmos/node/"), Some(json!(["v1.3/"])));
        assert_eq!(
            get(&routes, "/x-nmos/node/v1.3/self"),
            Some(json!({"id": "n"}))
        );
        assert_eq!(
            get(&routes, "/x-nmos/node/v1.3/senders/"),
            Some(json!([{"id": "s1"}, {"id": "s2"}]))
        );
        assert_eq!(get(&routes, "/x-nmos/node/v1.3/receivers"), Some(json!([])));
        assert_eq!(
            get(&routes, "/x-nmos/node/v1.3/senders/s2"),
            Some(json!({"id": "s2"}))
        );
        assert_eq!(get(&routes, "/x-nmos/node/v1.3/senders/s3"), None);
        assert_eq!(get(&routes, "/x-nmos/node/v1.3/nodes/"), None);
        assert_eq!(get(&routes, "/x-nmos/node/v1.2/self"), None);
    }
}
