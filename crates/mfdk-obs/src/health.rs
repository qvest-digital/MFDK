//! What the ops listener's health endpoints answer: flags and pages the
//! process's own threads set, read without waiting on any of them.
//!
//! | path | 200 when |
//! |---|---|
//! | `/livez`, `/healthz` | each heartbeat advanced within its window |
//! | `/startupz`, `/metrics` | the process said it started |
//! | `/readyz` | the process said it is ready, and it does not drain |
//! | `/status`, `/replicas`, `/delivering` | the process published the page |

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::Value;

use crate::metrics::{Gauge, Registry};
use crate::ops::{Response, Routes};

/// How long the supervisor's heartbeat may stand still, in ns.
pub const SUPERVISOR_WINDOW_NS: u64 = 5_000_000_000;

/// A heartbeat [`Health::alive`] watches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Beat {
    /// The tick thread's, as its reports reach the supervisor.
    Tick,
    /// The supervisor's loop, or the witness's turns.
    Supervisor,
}

/// The health of a process.
#[derive(Debug)]
pub struct Health {
    epoch: Instant,
    started: AtomicBool,
    ready: AtomicBool,
    draining: AtomicBool,
    /// The last advance of each [`Beat`], in ns since `epoch`.
    beats: [AtomicU64; 2],
    /// How long the tick heartbeat may stand still, in ns; 0 when the
    /// process has no ticks.
    tick_window: AtomicU64,
    pages: Mutex<BTreeMap<&'static str, Value>>,
    /// When `/status` was published last, in ns since `epoch`; 0 before.
    status_at: AtomicU64,
    /// The age of `/status` at the last scrape, in s.
    status_age: Gauge,
    /// The process's TAI clock, in ns, and what it read at the last
    /// scrape, in s.
    clock: Option<(fn() -> u64, Gauge)>,
}

impl Default for Health {
    fn default() -> Self {
        Health {
            epoch: Instant::now(),
            started: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            draining: AtomicBool::new(false),
            beats: [AtomicU64::new(0), AtomicU64::new(0)],
            tick_window: AtomicU64::new(0),
            pages: Mutex::default(),
            status_at: AtomicU64::new(0),
            status_age: Gauge::default(),
            clock: None,
        }
    }
}

impl Health {
    /// A health that exports the age of its `/status` page and the clock
    /// `tai` to `r`.
    pub fn exported(r: &Registry, tai: fn() -> u64) -> Health {
        Health {
            status_age: r.gauge("mfdk_status_snapshot_age_seconds", &[]),
            clock: Some((tai, r.gauge("mfdk_clock_tai_seconds", &[]))),
            ..Health::default()
        }
    }

    fn now(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    /// The heartbeat `b` advanced now.
    pub fn beat(&self, b: Beat) {
        self.beat_at(b, self.now());
    }

    fn beat_at(&self, b: Beat, now: u64) {
        self.beats[b as usize].store(now, Ordering::Relaxed);
    }

    /// The process started: its configuration valid, its RT set-up done
    /// or degraded, its domain open and its listeners bound. From now on
    /// the tick heartbeat may stand still for `tick_window_ns` at most, or
    /// for as long as it likes when 0.
    pub fn start(&self, tick_window_ns: u64) {
        let now = self.now();
        self.beat_at(Beat::Tick, now);
        self.beat_at(Beat::Supervisor, now);
        self.tick_window.store(tick_window_ns, Ordering::Relaxed);
        self.started.store(true, Ordering::Release);
    }

    pub fn set_ready(&self, ready: bool) {
        self.ready.store(ready, Ordering::Release);
    }

    /// A signal came: the process is unready from now on, and the tick
    /// heartbeat stops counting, since the lane stops.
    pub fn drain(&self) {
        self.draining.store(true, Ordering::Release);
    }

    pub fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire) && !self.draining.load(Ordering::Acquire)
    }

    /// Whether each heartbeat advanced within its window; before the
    /// start, and once the process drains, true.
    pub fn alive(&self) -> bool {
        self.alive_at(self.now())
    }

    fn alive_at(&self, now: u64) -> bool {
        if !self.started.load(Ordering::Acquire) || self.draining.load(Ordering::Acquire) {
            return true;
        }
        let since = |b: Beat| now.saturating_sub(self.beats[b as usize].load(Ordering::Relaxed));
        let window = self.tick_window.load(Ordering::Relaxed);
        let ticking = window == 0 || since(Beat::Tick) <= window;
        ticking && since(Beat::Supervisor) <= SUPERVISOR_WINDOW_NS
    }

    /// Publishes `page` at `path`, such as `/status`.
    pub fn publish(&self, path: &'static str, page: Value) {
        let mut pages = self.pages.lock().unwrap_or_else(|e| e.into_inner());
        pages.insert(path, page);
        if path == "/status" {
            self.status_at.store(self.now().max(1), Ordering::Relaxed);
        }
    }

    /// Sets the age of `/status` at `now`: NaN before the first page.
    fn age_at(&self, now: u64) {
        self.status_age
            .set(match self.status_at.load(Ordering::Relaxed) {
                0 => f64::NAN,
                at => now.saturating_sub(at) as f64 / 1e9,
            });
    }

    /// The ops listener's routes: the health endpoints, the published
    /// pages and `registry` at `/metrics`.
    pub fn routes(self: Arc<Self>, registry: Arc<Registry>) -> Arc<Routes> {
        Arc::new(move |path| {
            let flag = |ok: bool, no: &str| match ok {
                true => Response::text(200, "ok\n"),
                false => Response::text(503, format!("{no}\n")),
            };
            match path {
                "/livez" | "/healthz" => Some(flag(self.alive(), "a heartbeat stands still")),
                "/readyz" => Some(flag(self.ready(), "not ready")),
                // A counter kept across starts reads 0 until then, which a
                // scrape would take for a reset.
                "/startupz" | "/metrics" if !self.started.load(Ordering::Acquire) => {
                    Some(flag(false, "starting"))
                }
                "/startupz" => Some(flag(true, "")),
                "/metrics" => {
                    self.age_at(self.now());
                    if let Some((tai, g)) = &self.clock {
                        g.set(tai() as f64 / 1e9);
                    }
                    Some(Response {
                        content_type: "text/plain; version=0.0.4; charset=utf-8",
                        ..Response::text(200, registry.render())
                    })
                }
                _ => {
                    let pages = self.pages.lock().unwrap_or_else(|e| e.into_inner());
                    pages.get(path).map(|p| Response::json(200, p))
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = 1_000_000_000;

    #[test]
    fn a_heartbeat_that_stands_still_past_its_window_is_not_alive() {
        let h = Health::default();
        assert!(h.alive_at(100 * S), "starting");
        h.start(S);
        let at = h.beats[0].load(Ordering::Relaxed);
        assert!(h.alive_at(at + S));
        assert!(!h.alive_at(at + S + 1), "the tick stood still");
        h.beat_at(Beat::Tick, at + 4 * S);
        assert!(h.alive_at(at + 5 * S));
        assert!(!h.alive_at(at + 5 * S + 1), "the supervisor stood still");
        h.beat_at(Beat::Supervisor, at + 5 * S);
        h.drain();
        assert!(h.alive_at(at + 9 * S), "the lane stopped on the signal");
        assert!(h.alive_at(at + 99 * S), "the supervisor stopped too");
    }

    #[test]
    fn a_process_without_ticks_watches_its_supervisor_only() {
        let h = Health::default();
        h.start(0);
        let at = h.beats[1].load(Ordering::Relaxed);
        assert!(h.alive_at(at + SUPERVISOR_WINDOW_NS));
        assert!(!h.alive_at(at + SUPERVISOR_WINDOW_NS + 1));
    }

    // The clock is read at each scrape, whose time the reader of the page
    // compares it with, and keeps its microseconds.
    #[test]
    fn a_scrape_reads_the_clock() {
        static NOW: AtomicU64 = AtomicU64::new(1_790_000_037_000_001_000);
        let r = Arc::new(Registry::new());
        let h = Arc::new(Health::exported(&r, || NOW.load(Ordering::Relaxed)));
        h.start(0);
        let routes = h.routes(r);
        let scraped = || String::from_utf8(routes("/metrics").unwrap().body).unwrap();
        assert!(scraped().contains("\nmfdk_clock_tai_seconds 1790000037.000001\n"));
        NOW.fetch_add(S, Ordering::Relaxed);
        assert!(scraped().contains("\nmfdk_clock_tai_seconds 1790000038.000001\n"));
    }

    // A supervisor that no longer publishes shows as a page that ages at
    // each scrape; another page does not make `/status` young again.
    #[test]
    fn the_status_page_ages_until_it_is_published_again() {
        let r = Arc::new(Registry::new());
        let h = Arc::new(Health::exported(&r, || 0));
        h.start(0);
        let routes = h.clone().routes(r);
        let scraped = || {
            let text = String::from_utf8(routes("/metrics").unwrap().body).unwrap();
            let line = text
                .lines()
                .find_map(|l| l.strip_prefix("mfdk_status_snapshot_age_seconds "));
            line.unwrap().parse::<f64>().unwrap()
        };
        assert!(scraped().is_nan(), "no page yet");
        h.publish("/status", Value::Null);
        assert!(scraped() < 5.0);
        let at = h.status_at.load(Ordering::Relaxed);
        h.age_at(at + 7 * S);
        assert_eq!(h.status_age.get(), 7.0);
        h.publish("/replicas", Value::Null);
        assert_eq!(h.status_at.load(Ordering::Relaxed), at);
        h.publish("/status", Value::Null);
        assert!(h.status_at.load(Ordering::Relaxed) > at);
    }

    #[test]
    fn the_routes_answer_the_flags_and_the_pages() {
        let h = Arc::new(Health::default());
        let routes = h.clone().routes(Arc::new(Registry::new()));
        let status = |p: &str| routes(p).map(|r| r.status);
        assert_eq!(status("/livez"), Some(200));
        assert_eq!(status("/startupz"), Some(503));
        assert_eq!(status("/metrics"), Some(503));
        assert_eq!(status("/readyz"), Some(503));
        assert_eq!(status("/status"), None);
        h.start(0);
        h.set_ready(true);
        h.publish("/status", serde_json::json!({"lifecycle": "producing"}));
        assert_eq!(status("/startupz"), Some(200));
        assert_eq!(status("/livez"), Some(200));
        assert_eq!(status("/healthz"), Some(200));
        assert_eq!(status("/readyz"), Some(200));
        assert_eq!(status("/metrics"), Some(200));
        let page = routes("/status").unwrap();
        assert_eq!(
            (page.content_type, page.body),
            ("application/json", br#"{"lifecycle":"producing"}"#.to_vec())
        );
        h.drain();
        assert_eq!(status("/readyz"), Some(503), "unready at once on a signal");
    }
}
