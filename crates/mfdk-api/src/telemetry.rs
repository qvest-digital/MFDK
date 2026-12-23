//! The telemetry topics a view [`stream`](crate::stream) offers and how
//! often it sends each.

use std::collections::BTreeMap;
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::Api;

/// The name of the declared topic `x` on a stream is `telemetry:x`.
pub const PREFIX: &str = "telemetry:";

/// The most messages of one topic a client can ask for ahead.
pub const CREDIT: u64 = 8;

/// A value `process` published.
#[derive(Clone, Debug, PartialEq)]
pub struct Published {
    /// The start of its tick, in TAI ns.
    pub at: u64,
    pub value: Value,
}

/// The value each topic had last, by the topic's declared name; `None`
/// before the first.
pub type Latest = BTreeMap<String, watch::Receiver<Option<Published>>>;

/// When a stream sends a topic next: while the client has credit, and at
/// least a period of the topic's rate after the last time.
#[derive(Debug)]
struct Pace {
    period: Duration,
    credit: u64,
    due: Instant,
}

impl Pace {
    fn new(max_hz: u64, now: Instant) -> Pace {
        Pace {
            period: Duration::from_secs(1) / u32::try_from(max_hz).unwrap_or(u32::MAX).max(1),
            credit: 0,
            due: now,
        }
    }

    fn grant(&mut self, n: u64) {
        self.credit = self.credit.saturating_add(n).min(CREDIT);
    }

    fn due(&self) -> Option<Instant> {
        (self.credit > 0).then_some(self.due)
    }

    fn sent(&mut self, now: Instant) {
        self.credit -= 1;
        self.due = now + self.period;
    }
}

/// One topic of one stream.
pub(crate) struct Feed {
    /// The topic's name on the stream.
    pub topic: String,
    pace: Pace,
    latest: Option<watch::Receiver<Option<Published>>>,
}

impl Feed {
    /// The topic a `hello` names `topic`, unless the function declares no
    /// such.
    pub fn new(api: &Api, topic: &str) -> Option<Feed> {
        let name = topic.strip_prefix(PREFIX)?;
        let max_hz = *api.telemetry.get(name)?;
        let mut latest = api.latest.get(name).cloned();
        if let Some(l) = latest.as_mut() {
            // The value it has now is new to this client.
            l.mark_changed();
        }
        Some(Feed {
            topic: topic.to_owned(),
            pace: Pace::new(max_hz, Instant::now()),
            latest,
        })
    }

    /// Lets the stream send `n` more messages, up to [`CREDIT`] in all.
    pub fn grant(&mut self, n: u64) {
        self.pace.grant(n);
    }

    /// Takes the credit back, until the client grants afresh.
    pub fn reset(&mut self) {
        self.pace.credit = 0;
    }

    /// Waits until the topic is due and has a value not sent yet.
    async fn next(&mut self) -> (&str, Published) {
        let (Some(due), Some(latest)) = (self.pace.due(), self.latest.as_mut()) else {
            return std::future::pending().await;
        };
        tokio::time::sleep_until(due).await;
        loop {
            if latest.changed().await.is_err() {
                return std::future::pending().await;
            }
            let value = latest.borrow_and_update().clone();
            if let Some(value) = value {
                self.pace.sent(Instant::now());
                return (&self.topic, value);
            }
        }
    }
}

/// The first of `feeds` to be due with a new value, and the value; `None`
/// without feeds. Dropped before it is ready it took none.
pub(crate) async fn next(feeds: &mut [Feed]) -> Option<(&str, Published)> {
    let mut each: FuturesUnordered<_> = feeds.iter_mut().map(Feed::next).collect();
    each.next().await
}

#[cfg(test)]
mod tests {
    use super::*;

    // A topic is due only with credit, of which a client holds at most
    // `CREDIT`, and no sooner than its period after the last message.
    #[test]
    fn a_topic_is_due_with_credit_at_its_rate() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut pace = Pace::new(25, start);
        assert_eq!(pace.due(), None, "no credit yet");
        pace.grant(1);
        assert_eq!(pace.due(), Some(start));
        pace.sent(start + ms(3));
        assert_eq!(pace.due(), None, "the credit is used");
        pace.grant(CREDIT);
        pace.grant(u64::MAX);
        assert_eq!(pace.due(), Some(start + ms(43)));
        for _ in 0..CREDIT {
            assert!(pace.due().is_some());
            pace.sent(start);
        }
        assert_eq!(pace.due(), None, "no more than the most it can hold");
    }

    // A stream sends a topic at the rate the descriptor declares for it.
    #[tokio::test]
    async fn a_topic_s_period_is_that_of_its_declared_rate() {
        let descriptor = include_str!("../../../examples/timecode/mfdk.descriptor.json");
        let mut descriptor: Value = serde_json::from_str(descriptor).unwrap();
        descriptor["telemetry"] = serde_json::json!({
            "slow": {"type": "f32", "maxHz": 5},
            "fast": {"type": "f32", "maxHz": 50},
        });
        let off = std::sync::Arc::new(crate::Off);
        let api = Api::new(&descriptor, "tcgen", "sha256:00", off).unwrap();
        let period = |topic| Feed::new(&api, topic).map(|f| f.pace.period.as_millis());
        assert_eq!(period("telemetry:slow"), Some(200));
        assert_eq!(period("telemetry:fast"), Some(20));
        assert_eq!(period("telemetry:other"), None);
    }

    // A topic faster than its rate sends the newest value once per period
    // and skips those between.
    #[tokio::test(start_paused = true)]
    async fn a_fast_topic_sends_its_newest_value_at_its_rate() {
        let (tx, rx) = watch::channel(None);
        let start = Instant::now();
        let mut feeds = [Feed {
            topic: "telemetry:x".into(),
            pace: Pace::new(25, start),
            latest: Some(rx),
        }];
        feeds[0].grant(CREDIT);
        tokio::spawn(async move {
            for at in 0.. {
                let value = Value::Null;
                if tx.send(Some(Published { at, value })).is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        let (mut then, mut last) = (None, None);
        for _ in 0..4 {
            let at = next(&mut feeds).await.unwrap().1.at;
            let now = Instant::now();
            if let Some((then, last)) = then.zip(last) {
                let waited: Duration = now - then;
                assert!((40..50).contains(&waited.as_millis()), "{waited:?}");
                assert!(at >= last + 3, "{at} after {last}");
            }
            (then, last) = (Some(now), Some(at));
        }
    }
}
