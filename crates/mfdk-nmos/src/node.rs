//! The IS-04 Node API, read only, over the instance's resources, and
//! beside it the IS-05 Connection API when one is given.

use std::sync::Arc;

use mfdk_obs::ops::{AnyRoutes, Response};
use serde_json::{Value, json};

use crate::{API_VERSION, Kind};

/// The Node API's routes; `resources` gives the resources in force at
/// each request. Requests under `/x-nmos/connection` go to `connection`.
pub fn routes(
    resources: impl Fn() -> Vec<(Kind, Value)> + Send + Sync + 'static,
    connection: Option<Arc<AnyRoutes>>,
) -> Arc<AnyRoutes> {
    Arc::new(move |method: &str, path: &str, body: &[u8]| match method {
        _ if path.starts_with("/x-nmos/connection") && connection.is_some() => {
            connection.as_ref().expect("checked")(method, path, body)
        }
        "GET" | "HEAD" if path.trim_end_matches('/') == "/x-nmos" => {
            let apis = match connection {
                Some(_) => json!(["connection/", "node/"]),
                None => json!(["node/"]),
            };
            Response::json(200, &apis)
        }
        "GET" | "HEAD" => get(&resources, path).unwrap_or_else(|| error(404, "no such resource")),
        "OPTIONS" => Response::text(200, ""),
        // The deprecated target of an existing Receiver is not implemented.
        "PUT" => match path.trim_end_matches('/').strip_suffix("/target") {
            Some(receiver)
                if receiver.contains("/receivers/") && get(&resources, receiver).is_some() =>
            {
                error(501, "the deprecated Receiver target is not implemented")
            }
            _ => error(404, "no such Receiver"),
        },
        _ => error(405, "the Node API is read only"),
    })
}

/// An error in the NMOS form, with nothing to debug.
pub(crate) fn error(code: u16, msg: &str) -> Response {
    Response::json(code, &json!({"code": code, "error": msg, "debug": null}))
}

fn get(resources: &impl Fn() -> Vec<(Kind, Value)>, path: &str) -> Option<Response> {
    {
        let list = |v: &[&str]| Some(Response::json(200, &json!(v)));
        let path = path.trim_end_matches('/');
        match path {
            "" => return list(&["x-nmos/"]),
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(routes: &Arc<AnyRoutes>, path: &str) -> Option<Value> {
        let r = routes("GET", path, b"");
        let body: Value = serde_json::from_slice(&r.body).unwrap();
        if r.status == 404 {
            assert_eq!(body["code"], 404, "{path}");
            return None;
        }
        assert_eq!(r.status, 200, "{path}");
        Some(body)
    }

    // A browser's preflight passes, the deprecated target of a Receiver
    // that exists answers 501, and every error carries the NMOS body.
    #[test]
    fn it_answers_preflight_target_and_errors_as_the_node_api_does() {
        let routes = routes(|| vec![(Kind::Receiver, json!({"id": "r"}))], None);
        assert_eq!(
            routes("OPTIONS", "/x-nmos/node/v1.3/receivers/r/target", b"").status,
            200
        );
        let status = |method, path| {
            let r = routes(method, path, b"");
            let body: Value = serde_json::from_slice(&r.body).unwrap();
            assert_eq!(body["code"], r.status);
            assert!(body["error"].is_string() && body["debug"].is_null());
            r.status
        };
        assert_eq!(status("PUT", "/x-nmos/node/v1.3/receivers/r/target"), 501);
        assert_eq!(status("PUT", "/x-nmos/node/v1.3/receivers/x/target"), 404);
        assert_eq!(status("GET", "/x-nmos/node/v1.3/receivers/x"), 404);
        assert_eq!(status("POST", "/x-nmos/node/v1.3/receivers"), 405);
    }

    #[test]
    fn it_serves_each_resource_by_its_collection_and_id() {
        let routes = routes(
            || {
                vec![
                    (Kind::Node, json!({"id": "n"})),
                    (Kind::Device, json!({"id": "d"})),
                    (Kind::Sender, json!({"id": "s1"})),
                    (Kind::Sender, json!({"id": "s2"})),
                ]
            },
            None,
        );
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
        assert_eq!(get(&routes, "/x-nmos/"), Some(json!(["node/"])));
    }

    // With IS-05 on, the Connection API is listed beside the Node API and
    // answers its own paths, bodies included.
    #[test]
    fn the_connection_api_is_listed_and_routed_beside_it() {
        let connection: Arc<AnyRoutes> = Arc::new(|method, path, body| {
            let body = String::from_utf8_lossy(body);
            Response::json(200, &json!([method, path, body]))
        });
        let routes = routes(Vec::new, Some(connection));
        assert_eq!(
            get(&routes, "/x-nmos"),
            Some(json!(["connection/", "node/"]))
        );
        let r = routes("PATCH", "/x-nmos/connection/v1.2/x", b"{}");
        let body: Value = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(body, json!(["PATCH", "/x-nmos/connection/v1.2/x", "{}"]));
    }
}
