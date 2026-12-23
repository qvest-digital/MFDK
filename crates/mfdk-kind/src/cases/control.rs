//! Route upgrades through the Service proxy. A port forward would pin
//! every connection to the pod chosen at startup.
use super::*;
use mfdk_client::{Client, Error};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

struct Proxy(Child);
impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn sync(client: &mut Client) -> Result<u64, Error> {
    loop {
        let event = client.next_event().await?;
        if matches!(event["type"].as_str(), Some("snapshot" | "resume")) {
            return client.replica().ok_or_else(|| "no engine identity".into());
        }
    }
}

pub(super) fn failover(
    cluster: &Cluster,
    rel: &Release,
    engines: &[String],
) -> Result<(String, String), Error> {
    let ns = &rel.namespace;
    let service = cluster
        .get(&["get", "service", &rel.name, "-n", ns])
        .map_err(|e| e.0)?;
    if service["spec"]["sessionAffinity"] != "None" {
        return Err("Service uses affinity".into());
    }
    let mut ids = std::collections::BTreeMap::new();
    let mut uids = std::collections::BTreeMap::new();
    for pod in engines {
        let pod_info = cluster.get(&["get", "pod", pod, "-n", ns])?;
        uids.insert(
            pod,
            pod_info["metadata"]["uid"]
                .as_str()
                .ok_or("missing pod uid")?
                .to_owned(),
        );
        let path = format!("/api/v1/namespaces/{ns}/pods/{pod}:8080/proxy/api/v1/replicas");
        let body = cluster.kubectl(&["get", "--raw", &path]).map_err(|e| e.0)?;
        let id = serde_json::from_str::<Value>(&body)?["replica"]
            .as_str()
            .ok_or("missing engine id")?
            .parse::<u64>()?;
        ids.insert(id, pod);
    }
    let mut proxy = Proxy(
        Command::new("kubectl")
            .arg("--kubeconfig")
            .arg(&cluster.kubeconfig)
            .args(["proxy", "--port=0"])
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let mut line = String::new();
    BufReader::new(proxy.0.stdout.take().unwrap()).read_line(&mut line)?;
    let address = line
        .split_whitespace()
        .last()
        .ok_or("proxy failed to start")?;
    let url = format!(
        "http://{address}/api/v1/namespaces/{ns}/services/{}:api/proxy/api/v1",
        rel.name
    );
    let mut client = Client::new(&url, || None)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(30), async {
            let first = sync(&mut client).await?;
            let victim = *ids.get(&first).ok_or("Service selected a non-engine")?;
            let generation = client.generation();
            let mut standby = select_standby(&mut client).await?;
            let second = standby.replica().ok_or("missing standby")?;
            if first == second
                || !ids.contains_key(&second)
                || client.replica() != Some(first)
                || client.generation() != generation
            {
                return Err("engine changed before deletion".into());
            }
            let uid = uids.remove(victim).unwrap();
            let config = cluster.kubeconfig.clone();
            let namespace = ns.clone();
            let pod = victim.clone();
            let deletion = tokio::task::spawn_blocking(move || {
                cluster::run(
                    "kubectl",
                    &[
                        "--kubeconfig",
                        &config.to_string_lossy(),
                        "delete",
                        "pod",
                        &pod,
                        "-n",
                        &namespace,
                        "--wait=false",
                    ],
                )
            });
            let resume = async {
                loop {
                    let next = sync(&mut client).await?;
                    if next != first {
                        if client.departure() != Some(generation) || !ids.contains_key(&next) {
                            return Err::<(), Error>(
                                "no peer departure followed by survivor sync".into(),
                            );
                        }
                        return Ok(());
                    }
                }
            };
            let drive = async {
                loop {
                    standby.next_event().await?;
                    if standby.replica() != Some(second) {
                        return Err::<(), Error>("standby changed".into());
                    }
                }
            };
            tokio::select! {
                result=drive=>result?,
                (deleted,resumed)=async{tokio::join!(deletion,resume)}=>{deleted??;resumed?;}
            }
            Ok((victim.clone(), uid))
        })
        .await?
    })
}

// Keep the primary draining through discovery and wait for a fresh
// heartbeat from each engine before selecting the victim.
async fn select_standby(client: &mut Client) -> Result<Client, Error> {
    let pending = client.standby();
    let search = async move {
        let mut other = pending.await?.ok_or("no distinct standby")?;
        sync(&mut other).await?;
        Ok::<_, Error>(other)
    };
    tokio::pin!(search);
    let mut other = loop {
        tokio::select! {
            result=&mut search=>break result?,
            event=client.next_event()=>{event?;}
        }
    };
    let start = tokio::time::Instant::now();
    loop {
        tokio::select! {
            event=client.next_event()=>{event?;}
            event=other.next_event()=>{event?;}
            _=tokio::time::sleep(Duration::from_millis(50))=>{}
        }
        if client.last_contact() > Some(start) && other.last_contact() > Some(start) {
            return Ok(other);
        }
    }
}

#[tokio::test]
async fn slow_standby_search_keeps_the_serving_connection_live() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{accept_async, tungstenite::Message};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = Client::new(
        &format!("http://{}/api/v1", listener.local_addr().unwrap()),
        || None,
    )
    .unwrap();
    tokio::spawn(async move {
        for replica in [1, 2] {
            let (socket, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut ws = accept_async(socket).await.unwrap();
                ws.next().await.unwrap().unwrap();
                if replica == 2 {
                    tokio::time::sleep(Duration::from_secs(1)).await
                }
                for m in [
                    json!({"type":"welcome","v":1,"replica":replica.to_string()}),
                    json!({"type":"snapshot","cursor":"a"}),
                ] {
                    ws.send(Message::text(m.to_string())).await.unwrap();
                }
                while let Some(Ok(Message::Text(text))) = ws.next().await {
                    let mut ping: Value = serde_json::from_str(&text).unwrap();
                    ping["type"] = json!("pong");
                    ws.send(Message::text(ping.to_string())).await.unwrap();
                }
            });
        }
    });
    let first = sync(&mut client).await.unwrap();
    let second = tokio::time::timeout(Duration::from_secs(5), select_standby(&mut client))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (first, client.replica(), second.replica()),
        (1, Some(1), Some(2))
    );
    assert_eq!(client.generation(), 1);
    assert_eq!(client.departure(), None);
}
