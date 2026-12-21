use super::*;
use serde_json::json;
use tokio::time::Instant;

struct Entry {
    id: String,
    text: Option<String>,
    until: Instant,
}

#[derive(Default)]
pub(super) struct Outbox(Vec<Entry>);

impl Client {
    /// Queue a command or cancel without an id. Returns its fresh wire key.
    /// Each call is a new action, even after an unknown outcome.
    pub fn issue(&mut self, mut message: Value) -> Result<String, Error> {
        if !matches!(message["type"].as_str(), Some("command" | "cancel"))
            || message.get("id").is_some()
        {
            return Err("expected command or cancel without id".into());
        }
        if self.outbox.0.len() >= 64 {
            return Err("outbox full".into());
        }
        let id = format!("{:032x}", rand::random::<u128>());
        message["id"] = json!(id);
        let text = message.to_string();
        if text.len() > 65 * 1024 {
            return Err("control message too large".into());
        }
        self.outbox.0.push(Entry {
            id: id.clone(),
            text: Some(text),
            until: Instant::now() + Duration::from_secs(3),
        });
        Ok(id)
    }
}

impl Outbox {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.0.first().map(|e| e.until)
    }
    pub fn expire(&mut self, now: Instant) -> Option<Value> {
        (now >= self.deadline()?).then(|| json!({"type":"unknown","id":self.0.remove(0).id}))
    }
    // Consume before awaiting the write. Even a failed write may have
    // committed, and the server can evict its key at any time.
    pub fn take(&mut self) -> Option<String> {
        self.0.iter_mut().find_map(|e| e.text.take())
    }
    pub fn disconnected(&mut self) {
        for e in self.0.iter_mut().take_while(|e| e.text.is_none()) {
            e.until = Instant::now();
        }
    }
    pub fn observe(&mut self, m: &Value) {
        if matches!(m["type"].as_str(), Some("ack" | "problem")) {
            self.0.retain(|e| e.text.is_some() || m["id"] != e.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn another_principals_record_cannot_settle_a_call() {
        let mut a = Client::new("http://localhost", || None).unwrap();
        let mut b = Client::new("http://localhost", || None).unwrap();
        let command = json!({"type":"command"});
        let id = a.issue(command.clone()).unwrap();
        assert_ne!(id, b.issue(command.clone()).unwrap());
        assert_ne!(id, a.issue(command).unwrap());
        let q = &mut a.outbox;
        let item = json!({"record":{"idem":id}});
        q.observe(&json!({"type":"snapshot","pending":[item]}));
        assert_eq!(
            serde_json::from_str::<Value>(&q.take().unwrap()).unwrap()["id"],
            id
        );
        q.observe(&json!({"type":"resume","pending":[item]}));
        q.observe(&json!({"type":"pending","add":item}));
        q.observe(&json!({"type":"command","record":item["record"]}));
        q.disconnected();
        assert_eq!(
            q.expire(Instant::now()),
            Some(json!({"type":"unknown","id":id}))
        );
        assert!(q.take().is_some());
        assert!(q.take().is_none());
    }

    #[test]
    fn only_direct_replies_settle_before_the_deadline() {
        let mut c = Client::new("http://localhost", || None).unwrap();
        for kind in ["ack", "problem", "pending"] {
            let id = c.issue(json!({"type":"command"})).unwrap();
            c.outbox.take().unwrap();
            c.outbox.observe(&json!({"type":kind,"id":id}));
        }
        let q = &mut c.outbox;
        let end = q.deadline().unwrap();
        assert!(q.expire(end - Duration::from_millis(1)).is_none());
        assert_eq!(q.expire(end).unwrap()["type"], "unknown");
        assert!(q.deadline().is_none());
    }
}
