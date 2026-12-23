use super::*;
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::time::{Instant, sleep, sleep_until, timeout_at};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

const BEAT: Duration = Duration::from_millis(250);
const DEAD: Duration = Duration::from_millis(750);
const OPEN: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct Closed(u16);
impl std::fmt::Display for Closed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "WebSocket closed with {}", self.0)
    }
}
impl std::error::Error for Closed {}

pub(super) struct Connection {
    ws: WebSocketStream<Socket>,
    replica: Option<u64>,
    ready: bool,
    ping: Instant,
    pong: Instant,
    seq: u64,
    available: Option<(bool, Instant)>,
}

impl Connection {
    pub fn new(ws: WebSocketStream<Socket>) -> Self {
        Self {
            ws,
            replica: None,
            ready: false,
            ping: Instant::now() + BEAT,
            pong: Instant::now(),
            seq: 0,
            available: None,
        }
    }

    async fn send(&mut self, text: String) -> Result<(), Error> {
        timeout(DEAD, self.ws.send(Message::text(text))).await??;
        Ok(())
    }

    async fn read(&mut self) -> Result<Value, Error> {
        loop {
            let deadline = self.pong + if self.ready { DEAD } else { OPEN };
            tokio::select! {
                biased;
                _ = sleep_until(deadline) => return Err("stream timed out".into()),
                _ = sleep_until(self.ping), if self.ready => {
                    self.seq += 1;
                    self.send(json!({"type":"ping","t":self.seq}).to_string()).await?;
                    self.ping = Instant::now() + BEAT;
                }
                message = self.ws.next() => {
                    match message.ok_or("stream ended")?? {
                        Message::Text(t) => {
                            let m: Value = serde_json::from_str(&t)?;
                            match m["type"].as_str() {
                                Some("ping") => self.send(json!({"type":"pong","t":m["t"]}).to_string()).await?,
                                Some("pong") => self.pong = Instant::now(),
                                Some("behind") => return Err("replica behind".into()),
                                _ => return Ok(m),
                            }
                        }
                        Message::Close(Some(frame)) => return Err(Box::new(Closed(frame.code.into()))),
                        Message::Close(_) => return Err("closed".into()),
                        _ => {}
                    }
                }
            }
        }
    }

    fn accept(&mut self, m: &Value, cursor: &mut Option<String>) -> Result<(), Error> {
        match m["type"].as_str() {
            Some("welcome") if m["v"] == 1 && self.replica.is_none() => {
                self.replica = Some(m["replica"].as_str().ok_or("missing replica")?.parse()?);
            }
            _ if self.replica.is_none() => return Err("expected v1 welcome".into()),
            Some("snapshot" | "resume") => {
                if m["type"] == "snapshot" {
                    *cursor = Some(m["cursor"].as_str().ok_or("missing cursor")?.into());
                } else if self.ready || cursor.is_none() || m["from"].as_str() != cursor.as_deref()
                {
                    return Err("wrong resume cursor".into());
                }
                self.ready = true;
                self.pong = Instant::now();
            }
            Some("status") => {
                let healthy = m["commands"] == "available"
                    && m["contact"] != "lost"
                    && m["halted"] != true
                    && m["leaving"] != true;
                if self.available.is_none_or(|(was, _)| was != healthy) {
                    self.available = Some((healthy, Instant::now()));
                }
            }
            _ if !self.ready => return Err("expected snapshot or resume".into()),
            Some("delta") => *cursor = Some(m["cursor"].as_str().ok_or("missing cursor")?.into()),
            _ => {}
        }
        Ok(())
    }
}

fn jitter(attempt: u32) -> Duration {
    Duration::from_millis(rand::random_range(25..=(100 << attempt.min(5))))
}

impl Client {
    async fn connect(&mut self) -> Result<(), Error> {
        let mut c = self.endpoint.open().await?;
        let mut hello = json!({"type":"hello","v":1,"topics":["view","status","pending"]});
        if let Some(cursor) = &self.cursor {
            hello["resume"] = json!(cursor)
        }
        c.send(hello.to_string()).await?;
        self.generation += 1;
        self.connection = Some(c);
        Ok(())
    }

    /// The engine named by welcome, absent while disconnected.
    pub fn replica(&self) -> Option<u64> {
        self.connection.as_ref()?.replica
    }

    /// Return the next ordered v1 event, reconnecting after transport loss.
    /// Cancel with a timeout to bound waiting for a serving replica.
    pub async fn next_event(&mut self) -> Result<Value, Error> {
        loop {
            if let Some(m) = self.outbox.expire(Instant::now()) {
                return Ok(m);
            }
            let deadline = self.outbox.deadline();
            let step = self.step();
            let result = if let Some(end) = deadline {
                match timeout_at(end, step).await {
                    Ok(r) => r,
                    Err(_) => {
                        self.renew();
                        continue;
                    }
                }
            } else {
                step.await
            };
            match result {
                Ok(Some(m)) => return Ok(m),
                Ok(None) => continue,
                Err(error) => {
                    use tokio_tungstenite::tungstenite::{Error as WsError, error::ProtocolError};
                    if matches!(error.downcast_ref::<Closed>(), Some(Closed(1001)))
                        || matches!(
                            error.downcast_ref::<WsError>(),
                            Some(WsError::Protocol(
                                ProtocolError::ResetWithoutClosingHandshake
                            ))
                        )
                    {
                        self.departure = Some(self.generation);
                    }
                    self.renew();
                    match error.downcast_ref::<Closed>() {
                        Some(Closed(4003)) if !self.refused => self.refused = true,
                        Some(Closed(4003 | 4004 | 1008 | 1009)) => return Err(error),
                        _ => {}
                    }
                    self.attempts = self.attempts.saturating_add(1);
                }
            }
        }
    }

    async fn step(&mut self) -> Result<Option<Value>, Error> {
        let Some(c) = &mut self.connection else {
            if self.attempts > 0 {
                sleep(jitter(self.attempts - 1)).await
            }
            timeout(OPEN, self.connect()).await??;
            return Ok(None);
        };
        if c.ready
            && let Some(text) = self.outbox.take()
        {
            c.send(text).await?;
            return Ok(None);
        }
        let m = c.read().await?;
        c.accept(&m, &mut self.cursor)?;
        if matches!(m["type"].as_str(), Some("snapshot" | "resume")) {
            self.attempts = 0;
            self.refused = false;
        }
        if m["type"] == "problem" && m["problem"]["code"] == "not_applied" {
            self.outbox.observe(&m);
            return Ok(Some(
                json!({"type":"unknown","id":m["id"],"problem":m["problem"]}),
            ));
        }
        self.outbox.observe(&m);
        Ok(Some(m))
    }

    /// Try up to sixteen upgrades for a different engine, with a growing
    /// pause after each one that fails or is refused. The returned
    /// stream has consumed only welcome. Poll it independently and check
    /// replica again after each reconnect.
    pub fn standby(&self) -> impl Future<Output = Result<Option<Self>, Error>> + use<> {
        let primary = self.replica();
        let endpoint = self.endpoint.clone();
        async move {
            let primary = primary.ok_or("no primary engine")?;
            let mut other = Self::at(endpoint);
            let mut failures = 0;
            for _ in 0..16 {
                other.renew();
                if failures > 0 {
                    sleep(jitter(failures - 1)).await;
                }
                let welcome = timeout(OPEN, async {
                    other.connect().await?;
                    other.step().await
                });
                if !matches!(welcome.await, Ok(Ok(Some(_)))) {
                    failures += 1;
                } else if other.replica().is_some_and(|id| id != primary) {
                    return Ok(Some(other));
                }
            }
            Ok(None)
        }
    }

    /// Generation most recently ended by a peer departure or reset.
    pub fn departure(&self) -> Option<u64> {
        self.departure
    }

    /// Last heartbeat or initial sync on the current stream.
    pub fn last_contact(&self) -> Option<Instant> {
        self.connection.as_ref().filter(|c| c.ready).map(|c| c.pong)
    }

    /// Call while polling both clients. On true, swap their materialized
    /// views too. Unsent work follows the primary. Already attempted work
    /// becomes unknown because its reply belongs to the old connection.
    pub fn promote_if_needed(&mut self, standby: &mut Self) -> bool {
        if !Arc::ptr_eq(&self.endpoint.bearer, &standby.endpoint.bearer)
            || self.replica() == standby.replica()
            || !standby.outbox.is_empty()
        {
            return false;
        }
        let status = |client: &Self| {
            client
                .connection
                .as_ref()
                .filter(|c| c.ready && c.pong.elapsed() < DEAD)
                .and_then(|c| c.available)
        };
        let (Some((false, lost)), Some((true, available))) = (status(self), status(standby)) else {
            return false;
        };
        if lost.max(available).elapsed() < BEAT {
            return false;
        }
        self.outbox.disconnected();
        std::mem::swap(&mut self.outbox, &mut standby.outbox);
        std::mem::swap(self, standby);
        true
    }

    /// Count of upgrades, including reconnects to the same engine.
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::protocol::Role;

    pub(super) async fn pair() -> (Connection, WebSocketStream<tokio::io::DuplexStream>) {
        let (a, b) = tokio::io::duplex(1024);
        (
            Connection::new(
                WebSocketStream::from_raw_socket(Box::new(a) as Socket, Role::Client, None).await,
            ),
            WebSocketStream::from_raw_socket(b, Role::Server, None).await,
        )
    }

    #[tokio::test]
    async fn only_delivered_views_advance_resume() {
        let trace: Vec<Vec<Value>> =
            serde_json::from_str(include_str!("../tests/stream.json")).unwrap();
        let mut cursor = None;
        for (events, expected) in trace.iter().zip(["b", "c", "fresh"]) {
            let (mut c, _) = pair().await;
            for m in events {
                c.accept(m, &mut cursor).unwrap();
            }
            assert_eq!(cursor.as_deref(), Some(expected));
        }
        let (mut c, _) = pair().await;
        c.accept(&trace[0][0], &mut cursor).unwrap();
        assert!(c.accept(&trace[0][2], &mut cursor).is_err());
        assert!(c.accept(&trace[1][1], &mut cursor).is_err());
        assert_eq!(cursor.as_deref(), Some("fresh"));
    }

    #[tokio::test(start_paused = true)]
    async fn pinged_but_silent_peer_times_out() {
        let (mut c, mut server) = pair().await;
        c.ready = true;
        let start = Instant::now();
        assert!(c.read().await.is_err());
        assert_eq!(start.elapsed(), DEAD);
        for n in 1..=2 {
            let m = server.next().await.unwrap().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(m.to_text().unwrap()).unwrap(),
                json!({"type":"ping","t":n})
            );
        }
    }

    #[test]
    fn backoff_is_bounded_even_after_a_long_outage() {
        for attempt in [0, 1, 6, u32::MAX] {
            let bound = 100 << attempt.min(5);
            for _ in 0..100 {
                assert!((25..=bound).contains(&jitter(attempt).as_millis()));
            }
        }
    }
}

#[cfg(test)]
mod partition {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn switch_requires_sustained_asymmetric_loss() {
        let mut a = Client::new("http://localhost", || None).unwrap();
        let mut b = Client::new("http://localhost", || None).unwrap();
        b.endpoint = a.endpoint.clone();
        let (mut first, _) = super::tests::pair().await;
        let (mut second, _) = super::tests::pair().await;
        let status = |c: &mut Connection, ok: bool| {
            c.accept(
                &json!({"type":"status","commands":if ok{"available"}else{"unavailable"}}),
                &mut None,
            )
            .unwrap()
        };
        first.replica = Some(1);
        second.replica = Some(2);
        for c in [&mut first, &mut second] {
            c.ready = true;
            status(c, false);
        }
        a.connection = Some(first);
        b.connection = Some(second);
        a.cursor = Some("old".into());
        b.cursor = Some("new".into());
        sleep(BEAT).await;
        assert!(!a.promote_if_needed(&mut b));
        status(b.connection.as_mut().unwrap(), true);
        sleep(BEAT / 2).await;
        assert!(!a.promote_if_needed(&mut b));
        status(a.connection.as_mut().unwrap(), true);
        assert!(!a.promote_if_needed(&mut b));
        status(a.connection.as_mut().unwrap(), false);
        a.issue(json!({"type":"command"})).unwrap();
        a.outbox.take();
        a.issue(json!({"type":"cancel"})).unwrap();
        sleep(BEAT).await;
        assert!(a.promote_if_needed(&mut b));
        assert_eq!((a.replica(), a.cursor()), (Some(2), Some("new")));
        assert_eq!(b.cursor(), Some("old"));
        assert_eq!(a.outbox.expire(Instant::now()).unwrap()["type"], "unknown");
        assert!(a.outbox.take().is_some());
        assert!(a.outbox.take().is_none());
    }
}
