use futures_util::{SinkExt, StreamExt};
use mfdk_client::Client;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_tungstenite::{
    accept_async,
    tungstenite::{Message, protocol::CloseFrame},
};

async fn scripted(codes: Vec<u16>) -> Client {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/api/v1", listener.local_addr().unwrap());
    tokio::spawn(async move {
        for code in codes {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(socket).await.unwrap();
            let hello = ws.next().await.unwrap().unwrap();
            let hello: Value = serde_json::from_str(hello.to_text().unwrap()).unwrap();
            if code == 0 || code == 1009 {
                let sync = if let Some(cursor) = hello.get("resume") {
                    json!({"type":"resume","from":cursor})
                } else {
                    json!({"type":"snapshot","cursor":"a"})
                };
                for event in [json!({"type":"welcome","v":1,"replica":"1"}), sync] {
                    ws.send(Message::text(event.to_string())).await.unwrap();
                }
                if code == 0 {
                    continue;
                }
                assert!(ws.next().await.unwrap().unwrap().is_text());
            }
            ws.close(Some(CloseFrame {
                code: code.into(),
                reason: Default::default(),
            }))
            .await
            .unwrap();
        }
    });
    Client::new(&base, || None).unwrap()
}

async fn event(c: &mut Client) -> Result<Value, mfdk_client::Error> {
    tokio::time::timeout(Duration::from_secs(5), c.next_event())
        .await
        .unwrap()
}

#[tokio::test]
async fn transport_loss_does_not_spend_auth_renewal() {
    let mut c = scripted(vec![0, 4003, 0]).await;
    for kind in ["welcome", "snapshot", "welcome", "resume"] {
        assert_eq!(event(&mut c).await.unwrap()["type"], kind);
    }
    let mut c = scripted(vec![4003, 4003]).await;
    assert!(
        event(&mut c)
            .await
            .unwrap_err()
            .to_string()
            .contains("4003")
    );
}

#[tokio::test]
async fn permanent_closes_surface_and_transient_ones_reconnect() {
    let mut c = scripted(vec![4002, 4005, 1013, 4004]).await;
    assert!(
        event(&mut c)
            .await
            .unwrap_err()
            .to_string()
            .contains("4004")
    );
    let mut c = scripted(vec![1009, 0]).await;
    event(&mut c).await.unwrap();
    event(&mut c).await.unwrap();
    let id = c.issue(json!({"type":"command"})).unwrap();
    assert!(
        event(&mut c)
            .await
            .unwrap_err()
            .to_string()
            .contains("1009")
    );
    assert_eq!(
        event(&mut c).await.unwrap(),
        json!({"type":"unknown","id":id})
    );
    assert_eq!(event(&mut c).await.unwrap()["type"], "welcome");
}

#[tokio::test]
async fn interrupted_delta_sequence_applies_each_change_once() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/api/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for (from, to) in [(None, "a"), (Some("a"), "b"), (Some("b"), "c")] {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(socket).await.unwrap();
            let hello = ws.next().await.unwrap().unwrap();
            let hello: Value = serde_json::from_str(hello.to_text().unwrap()).unwrap();
            assert_eq!(hello["resume"].as_str(), from);
            ws.send(Message::text(
                json!({"type":"welcome","v":1,"replica":"1"}).to_string(),
            ))
            .await
            .unwrap();
            if let Some(from) = from {
                ws.send(Message::text(
                    json!({"type":"resume","from":from}).to_string(),
                ))
                .await
                .unwrap();
                ws.send(Message::text(
                    json!({"type":"delta","cursor":to,"ops":[{"op":"add","path":"/-","value":to}]})
                        .to_string(),
                ))
                .await
                .unwrap();
            } else {
                ws.send(Message::text(
                    json!({"type":"snapshot","cursor":to,"view":[]}).to_string(),
                ))
                .await
                .unwrap();
            }
        }
    });
    let mut c = Client::new(&base, || None).unwrap();
    let mut view = Value::Null;
    for kind in [
        "welcome", "snapshot", "welcome", "resume", "delta", "welcome", "resume", "delta",
    ] {
        let m = event(&mut c).await.unwrap();
        assert_eq!(m["type"], kind);
        match kind {
            "snapshot" => view = m["view"].clone(),
            "delta" => view
                .as_array_mut()
                .unwrap()
                .push(m["ops"][0]["value"].clone()),
            _ => {}
        }
    }
    server.await.unwrap();
    assert_eq!(view, json!(["b", "c"]));
}

// A replica at its most streams closes 1013 at once, so a search without
// pauses would spend its sixteen tries within milliseconds. With the
// shortest pauses the tries still take 375 ms.
#[tokio::test]
async fn a_standby_search_pauses_after_each_refusal() {
    let mut c = scripted([vec![0], vec![1013; 16]].concat()).await;
    event(&mut c).await.unwrap();
    let search = tokio::time::timeout(Duration::from_millis(300), c.standby());
    assert!(search.await.is_err());
}
