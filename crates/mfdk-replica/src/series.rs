//! What a voter measures of its peers, as series of its registry: its own
//! send jitter, and per peer slot the age of the last report heard
//! directly, the round trip of its own reports, the offset of the peer's
//! clock and whether it lies within the guard, the reports sent to it and
//! the handshakes that failed.

use std::io;

use mfdk_obs::metrics::{self, Counter, Gauge, Histogram, Registry};
use serde_json::{Value, json};
use tokio_rustls::rustls::{self, AlertDescription};

use crate::NodeId;
use crate::contact::Contact;
use crate::exchange::Exchange;
use crate::stamp;

/// The voters `ids` as `/replicas` lists them: what `c`, the contact core
/// of the voter `own`, heard of each by `now`.
pub fn voters(c: &Contact, own: NodeId, ids: &[NodeId], now: u64) -> Vec<Value> {
    let voter = |&id: &NodeId| {
        let heard = c.heard(id).map(|(sent, of)| {
            json!({
                "agoNs": now.saturating_sub(sent),
                "role": of.role.name(),
                "ready": of.ready,
                "withdrawn": of.withdrawn.is_some(),
                "clockVerified": of.clock_verified,
                "diverged": of.diverged,
            })
        });
        json!({
            "id": id.to_string(),
            "self": id == own,
            "direct": c.in_contact(id, now),
            "clockWithin": id == own || c.clock_within(id, now) == Some(true),
            "clockOut": c.clock_out(id),
            "heard": heard,
        })
    };
    ids.iter().map(voter).collect()
}

/// The series of a voter's contact exchange, one of each per peer slot.
pub struct Peers {
    jitter: Gauge,
    peers: Vec<Peer>,
}

struct Peer {
    slot: String,
    /// When its last report arrived, kept past the break of its contact,
    /// so the age goes on growing.
    heard: Option<u64>,
    age: Gauge,
    rtt: Gauge,
    offset: Gauge,
    within: Gauge,
}

impl Peers {
    /// Registers the series with the peers in `slots`, NaN until measured.
    pub fn register(r: &Registry, slots: impl IntoIterator<Item = String>) -> Peers {
        let unmeasured = |name: &str, labels: &[(&str, &str)]| {
            let g = r.gauge(name, labels);
            g.set(f64::NAN);
            g
        };
        Peers {
            jitter: unmeasured("mfdk_contact_send_jitter_seconds", &[]),
            peers: slots
                .into_iter()
                .map(|slot| Peer {
                    age: unmeasured("mfdk_peer_contact_age_seconds", &[("peer", &slot)]),
                    rtt: unmeasured("mfdk_peer_rtt_seconds", &[("peer", &slot)]),
                    offset: unmeasured("mfdk_clock_offset_seconds", &[("peer", &slot)]),
                    within: unmeasured("mfdk_clock_peer_verified", &[("peer", &slot)]),
                    heard: None,
                    slot,
                })
                .collect(),
        }
    }

    /// Takes what `exchange` measured by now.
    pub fn sample(&mut self, exchange: &Exchange) {
        let latest = exchange.latest();
        exchange.with(|c, now| {
            self.jitter.set(seconds(c.send_jitter()));
            for p in &mut self.peers {
                let l = latest.get(&p.slot);
                let offset = l.and_then(|l| c.clock_offset(l.node)).map(|(o, _)| o);
                p.rtt.set(seconds(l.and_then(|l| c.round_trip(l.node))));
                let within = l.and_then(|l| c.clock_within(l.node, now));
                p.take(l.map(|l| l.at), offset, within, now);
            }
        });
    }
}

impl Peer {
    /// Its last report arrived at `at`, and its clock lies `offset` ns
    /// ahead of this voter's, `within` the guard or not; none of them while
    /// its contact is broken.
    fn take(&mut self, at: Option<u64>, offset: Option<i64>, within: Option<bool>, now: u64) {
        self.heard = at.or(self.heard);
        let age = self.heard.map(|h| now.saturating_sub(h) as f64 / 1e9);
        self.age.set(age.unwrap_or(f64::NAN));
        self.offset.set(offset.map_or(f64::NAN, |o| o as f64 / 1e9));
        self.within.set(within.map_or(f64::NAN, f64::from));
    }
}

/// Where an engine stands in its set: how far its fence is behind, what of
/// it does not match the set, and what it holds of the others.
pub struct Voter {
    fence_lag: Gauge,
    /// The newest instant [`Contact::covered`] gave, kept while it gives
    /// none, so the lag goes on growing.
    covered: Option<u64>,
    mismatch: Vec<(String, Gauge)>,
    roll_departed: Gauge,
    build_lead: Gauge,
    lead: Gauge,
    lead_cap: Gauge,
    /// By the engine's slot.
    raised: Vec<(String, Counter)>,
    /// One tick of the set's reference rate, in ns.
    tick_ns: u64,
}

impl Voter {
    /// Registers the series in a set of the engines in `slots` that ticks
    /// every `tick_ns`.
    pub fn register(r: &Registry, slots: &[String], tick_ns: u64) -> Voter {
        const RAISED: &str = "mfdk_replica_apply_lead_raised_total";
        const MISMATCH: &str = "mfdk_replica_compat_mismatch";
        let fence_lag = r.gauge("mfdk_replica_fence_lag_seconds", &[]);
        fence_lag.set(f64::NAN);
        let lead = r.gauge("mfdk_replica_apply_lead_seconds", &[]);
        lead.set(f64::NAN);
        Voter {
            fence_lag,
            covered: None,
            mismatch: metrics::closed(metrics::spec(MISMATCH), "reason")
                .into_iter()
                .map(|v| (v.clone(), r.gauge(MISMATCH, &[("reason", &v)])))
                .collect(),
            roll_departed: r.gauge("mfdk_replica_roll_departed", &[]),
            build_lead: r.gauge("mfdk_command_build_lead_seconds", &[]),
            lead,
            lead_cap: r.gauge("mfdk_replica_apply_lead_cap_seconds", &[]),
            raised: (slots.iter())
                .map(|s| (s.clone(), r.counter(RAISED, &[("peer", s)])))
                .collect(),
            tick_ns,
        }
    }

    /// Takes what `c` holds at `now`; `witness` is the set's witness.
    pub fn sample(&mut self, c: &Contact, witness: Option<NodeId>, now: u64) {
        self.covered = c.covered(now).or(self.covered);
        let lag = self.covered.map(|t| now.saturating_sub(t));
        self.fence_lag.set(seconds(lag));
        for (reason, g) in &self.mismatch {
            let differs = match reason.as_str() {
                "key" => c.version_mismatch(now),
                "version" => c.other_versions(now),
                _ => c.config_mismatch(now),
            };
            g.set(f64::from(u8::from(differs)));
        }
        let departed = c.roll_departed(|v| Some(v) != witness, now);
        self.roll_departed.set(f64::from(u8::from(departed)));
        self.build_lead.set(seconds(Some(c.build_lead(now))));
        let cap = stamp::cap(c.largest_from(now).lead_min(), self.tick_ns);
        self.lead_cap.set(seconds(Some(cap)));
    }

    /// The lead this replica stamps with, `None` while it does not lead.
    pub fn leads(&self, lead: Option<u64>) {
        self.lead.set(seconds(lead));
    }

    /// The slack the engine in `slot` reported raised the lead `n` times.
    pub fn raised(&self, slot: &str, n: u64) {
        if let Some((_, c)) = self.raised.iter().find(|(s, _)| s == slot) {
            c.add(n);
        }
    }
}

/// What the log says of the commands it carries, counted by every replica
/// that applies it.
#[derive(Clone, Default)]
pub struct Timeline {
    /// By reason, the codes that void an admitted command.
    voided: Vec<(String, Counter)>,
    restamps: Counter,
    late: Option<Histogram>,
    /// Per output, by what the leader found of a unit.
    verdicts: Vec<Vec<(String, Counter)>>,
}

impl Timeline {
    /// Registers the series, of the outputs `outputs` in their order.
    pub fn register(r: &Registry, outputs: &[&str]) -> Timeline {
        const VERDICTS: &str = "mfdk_replica_verdicts_total";
        let found = metrics::closed(metrics::spec(VERDICTS), "verdict");
        let of = |output: &&str| {
            let counter = |v: &String| r.counter(VERDICTS, &[("output", output), ("verdict", v)]);
            found.iter().map(|v| (v.clone(), counter(v))).collect()
        };
        const VOIDED: &str = "mfdk_command_voided_total";
        let reasons = metrics::closed(metrics::spec(VOIDED), "reason");
        Timeline {
            voided: (reasons.into_iter())
                .map(|v| (v.clone(), r.counter(VOIDED, &[("reason", &v)])))
                .collect(),
            restamps: r.counter("mfdk_command_restamps_total", &[]),
            late: Some(r.histogram("mfdk_command_late_seconds", &[])),
            verdicts: outputs.iter().map(of).collect(),
        }
    }

    /// An admitted command was refused with `code`.
    pub(crate) fn refused(&self, code: &str) {
        if let Some((_, c)) = self.voided.iter().find(|(reason, _)| reason == code) {
            c.inc();
        }
    }

    /// The leader's verdict on a unit of output `output` committed:
    /// `diverged` engines computed other content than the `agreed` ones,
    /// which `majority` says decides for the set.
    pub(crate) fn judged(&self, output: u16, diverged: usize, agreed: usize, majority: bool) {
        let verdict = match (diverged, majority) {
            (0, _) => "agree",
            (_, false) => "minority",
            _ if agreed > diverged => "diverged",
            // Of two engines that differ the baseline's content wins.
            _ => "baseline",
        };
        let of = self.verdicts.get(usize::from(output)).into_iter().flatten();
        for (_, c) in of.filter(|(v, _)| v == verdict) {
            c.inc();
        }
    }

    pub(crate) fn restamped(&self) {
        self.restamps.inc();
    }

    /// A command applied `late_by` ns after the instant it asked for.
    pub(crate) fn applied(&self, late_by: u64) {
        if let Some(h) = self.late.as_ref().filter(|_| late_by > 0) {
            h.observe(late_by as f64 / 1e9);
        }
    }
}

/// What the connections to a voter's peers report to. The default counts
/// into no registry.
#[derive(Clone, Default)]
pub struct Transport {
    sent: Vec<(String, Sent)>,
    /// Per peer and reason; an accepted connection that fails has not
    /// proved a slot and counts under [`UNKNOWN`].
    tls: Vec<(String, String, Counter)>,
}

/// The reports sent to one peer.
#[derive(Clone, Default)]
pub(crate) struct Sent {
    pub bytes: Counter,
    pub timeouts: Counter,
}

pub(crate) const UNKNOWN: &str = "unknown";
const TLS_FAILURES: &str = "mfdk_peer_tls_failures_total";

impl Transport {
    /// Registers the series with the peers in `slots`.
    pub fn register(r: &Registry, slots: &[String]) -> Transport {
        let reasons = metrics::closed(metrics::spec(TLS_FAILURES), "reason");
        let peers = slots.iter().map(String::as_str).chain([UNKNOWN]);
        Transport {
            sent: (slots.iter())
                .map(|slot| {
                    let labels = [("peer", slot.as_str())];
                    let sent = Sent {
                        bytes: r.counter("mfdk_peer_report_bytes_total", &labels),
                        timeouts: r.counter("mfdk_peer_report_timeouts_total", &labels),
                    };
                    (slot.clone(), sent)
                })
                .collect(),
            tls: peers
                .flat_map(|peer| reasons.iter().map(move |reason| (peer, reason)))
                .map(|(peer, reason)| {
                    let c = r.counter(TLS_FAILURES, &[("peer", peer), ("reason", reason)]);
                    (peer.to_owned(), reason.clone(), c)
                })
                .collect(),
        }
    }

    pub(crate) fn sent(&self, slot: &str) -> Sent {
        let found = self.sent.iter().find(|(s, _)| s == slot);
        found.map(|(_, sent)| sent.clone()).unwrap_or_default()
    }

    /// The handshake with the peer in `slot` failed by `e`.
    pub(crate) fn tls_failed(&self, slot: &str, e: &io::Error) {
        let of = |slot: &str| {
            let reason = reason(e);
            (self.tls.iter()).find(|(s, r, _)| s == slot && r == reason)
        };
        if let Some((.., c)) = of(slot).or_else(|| of(UNKNOWN)) {
            c.inc();
        }
    }
}

/// Why a handshake failed: a certificate either side refused, a peer that
/// may not speak as it says, no answer in time, or anything else.
fn reason(e: &io::Error) -> &'static str {
    use AlertDescription as Alert;
    let tls = e.get_ref().and_then(|e| e.downcast_ref::<rustls::Error>());
    match (tls, e.kind()) {
        (
            Some(
                rustls::Error::InvalidCertificate(_)
                | rustls::Error::NoCertificatesPresented
                | rustls::Error::AlertReceived(
                    Alert::BadCertificate
                    | Alert::UnsupportedCertificate
                    | Alert::CertificateRevoked
                    | Alert::CertificateExpired
                    | Alert::CertificateUnknown
                    | Alert::UnknownCA
                    | Alert::DecryptError
                    | Alert::CertificateRequired,
                ),
            ),
            _,
        ) => "certificate",
        (_, io::ErrorKind::PermissionDenied) => "identity",
        (_, io::ErrorKind::TimedOut) => "timeout",
        _ => "io",
    }
}

/// A quantile in s, NaN until measured and infinite past its histogram's
/// last bucket.
fn seconds(ns: Option<u64>) -> f64 {
    match ns {
        None => f64::NAN,
        Some(u64::MAX) => f64::INFINITY,
        Some(ns) => ns as f64 / 1e9,
    }
}

#[cfg(test)]
mod tests {
    use mfdk_time::window::MEASURED;

    use super::*;
    use crate::contact::{Contact, Timing};
    use crate::report::Role;

    const S: u64 = 1_000_000_000;

    // A peer that broke off keeps ageing from its last report, which is
    // when the age matters, and its clock offset is no longer known.
    #[test]
    fn a_peer_that_broke_off_keeps_ageing_and_loses_its_offset() {
        let mut s = Peers::register(&Registry::new(), ["0".to_owned()]);
        let p = &mut s.peers[0];
        p.take(None, None, None, 5 * S);
        assert!(p.age.get().is_nan() && p.offset.get().is_nan());
        p.take(Some(5 * S), Some(-2_500_000), Some(true), 6 * S);
        assert_eq!(p.within.get(), 1.0);
        p.take(Some(5 * S), Some(-2_500_000), Some(false), 6 * S);
        assert_eq!(p.within.get(), 0.0);
        assert_eq!((p.age.get(), p.offset.get()), (1.0, -0.0025));
        p.take(None, None, None, 9 * S);
        assert!(p.within.get().is_nan());
        assert_eq!(p.age.get(), 4.0);
        assert!(p.offset.get().is_nan());
    }

    #[test]
    fn the_jitter_counts_once_measured() {
        let timing = Timing {
            w: 8_000_000,
            g: 6_000_000,
            d: 10_000_000,
            m: 0,
            cap: 80_000_000,
        };
        let mut c = Contact::new(1, Role::Witness, timing);
        (1..MEASURED).for_each(|_| c.record_jitter(120_000, S));
        assert!(seconds(c.send_jitter()).is_nan());
        c.record_jitter(120_000, S);
        assert_eq!(seconds(c.send_jitter()), 0.000_15);
        (0..MEASURED).for_each(|_| c.record_jitter(S, S));
        assert_eq!(seconds(c.send_jitter()), f64::INFINITY);
    }

    #[test]
    fn every_reason_a_command_is_voided_for_has_its_series() {
        use crate::decide::Stage;
        use crate::entry::Void;
        let timeline = Timeline::register(&Registry::new(), &[]);
        let voids = [Void::Late, Void::Superseded, Void::ActivationLate].map(Void::reason);
        let faults = [Stage::Reduce, Stage::Derive, Stage::Process].map(Stage::reason);
        for reason in voids.into_iter().chain(faults) {
            timeline.refused(reason);
        }
        let counts: Vec<u64> = timeline.voided.iter().map(|(_, c)| c.get()).collect();
        assert_eq!(counts, [1; 6]);
    }
}
