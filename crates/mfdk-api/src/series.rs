//! The series sign-in, the view streams and the commands report to; the
//! default ones are exported nowhere.

use mfdk_obs::metrics::{self, Counter, Gauge, Histogram, Registry};
use mfdk_replica::entry::Via;

use crate::Problem;

/// Decisions on one kind of credential.
#[derive(Clone, Debug, Default)]
pub struct Decisions {
    pub(crate) ok: Counter,
    pub(crate) refused: Counter,
}

impl Decisions {
    fn register(r: &Registry, method: &str) -> Decisions {
        let of = |outcome| {
            let labels = [("method", method), ("outcome", outcome)];
            r.counter("mfdk_auth_requests_total", &labels)
        };
        Decisions {
            ok: of("ok"),
            refused: of("refused"),
        }
    }

    pub(crate) fn count(&self, admitted: bool) {
        match admitted {
            true => self.ok.inc(),
            false => self.refused.inc(),
        }
    }
}

/// What sign-in reports.
#[derive(Clone, Debug, Default)]
pub struct Auth {
    pub(crate) token: Decisions,
    pub(crate) bearer: Decisions,
    pub(crate) session: Decisions,
    pub(crate) provider_up: Gauge,
    pub(crate) refreshed: Counter,
    pub(crate) refresh_failed: Counter,
    pub(crate) grace: Counter,
}

impl Auth {
    pub fn register(r: &Registry) -> Auth {
        let refresh = |outcome| r.counter("mfdk_auth_jwks_refresh_total", &[("outcome", outcome)]);
        let provider_up = r.gauge("mfdk_auth_provider_up", &[]);
        provider_up.set(f64::NAN);
        Auth {
            token: Decisions::register(r, "token"),
            bearer: Decisions::register(r, "bearer"),
            session: Decisions::register(r, "session"),
            provider_up,
            refreshed: refresh("ok"),
            refresh_failed: refresh("failed"),
            grace: r.counter("mfdk_auth_grace_requests_total", &[]),
        }
    }
}

/// What the view streams report.
#[derive(Clone, Debug, Default)]
pub struct Streams {
    pub(crate) open: Gauge,
    pub(crate) resumed: Counter,
    pub(crate) ring: Counter,
    pub(crate) send: Counter,
}

impl Streams {
    pub fn register(r: &Registry) -> Streams {
        let reset = |cause| r.counter("mfdk_ui_stream_resets_total", &[("cause", cause)]);
        Streams {
            open: r.gauge("mfdk_ui_connections", &[]),
            resumed: r.counter("mfdk_ui_resumes_total", &[]),
            ring: reset("ring"),
            send: reset("send"),
        }
    }

    /// A stream opened, until dropped.
    pub(crate) fn opened(&self) -> Open {
        self.open.add(1.0);
        Open(self.open.clone())
    }
}

pub(crate) struct Open(Gauge);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.add(-1.0);
    }
}

/// What the replica that receives commands reports of them. Those the
/// function did not declare, a cancel or a connection, count by origin
/// alone.
#[derive(Clone, Debug, Default)]
pub struct Commands {
    total: Vec<(String, String, Counter)>,
    origin: Vec<(String, Counter)>,
    /// By stage.
    latency: Vec<(String, Histogram)>,
    /// By command, 1 while the set admits this build's digest of it.
    pub enabled: Vec<(String, Gauge)>,
    /// The commands admitted and not applied yet.
    pub pending: Gauge,
}

impl Commands {
    /// Registers the series with the function's commands `names`.
    pub fn register(r: &Registry, names: &[&str]) -> Commands {
        let values = |name, label| metrics::closed(metrics::spec(name), label);
        const TOTAL: &str = "mfdk_command_total";
        const ORIGIN: &str = "mfdk_command_origin_total";
        const LATENCY: &str = "mfdk_command_latency_seconds";
        let outcomes = values(TOTAL, "outcome");
        Commands {
            total: (names.iter())
                .flat_map(|name| outcomes.iter().map(move |outcome| (*name, outcome)))
                .map(|(name, outcome)| {
                    let c = r.counter(TOTAL, &[("command", name), ("outcome", outcome)]);
                    (name.to_owned(), outcome.clone(), c)
                })
                .collect(),
            origin: (values(ORIGIN, "origin").into_iter())
                .map(|v| (v.clone(), r.counter(ORIGIN, &[("origin", &v)])))
                .collect(),
            latency: (values(LATENCY, "stage").into_iter())
                .map(|v| (v.clone(), r.histogram(LATENCY, &[("stage", &v)])))
                .collect(),
            enabled: (names.iter())
                .map(|&name| {
                    let labels = [("command", name)];
                    let g = r.gauge("mfdk_command_enabled_digests", &labels);
                    (name.to_owned(), g)
                })
                .collect(),
            pending: r.gauge("mfdk_command_pending", &[]),
        }
    }

    /// The command `name` ended as `outcome`.
    pub fn ended(&self, name: &str, outcome: &str) {
        let found = (self.total.iter()).find(|(n, o, _)| n == name && o == outcome);
        if let Some((.., c)) = found {
            c.inc();
        }
    }

    /// The command `name` was refused with `p` instead of taken.
    pub(crate) fn refused(&self, name: &str, p: &Problem) {
        let outcome = match (p.status(), p.code()) {
            (401 | 403, _) => "rejected_auth",
            // A resend whose first copy's record is gone, a duplicate.
            (_, "not_found") => return,
            (_, "expired" | "too_soon") => "late",
            (500.., _) => "not_applied",
            _ => "rejected_invalid",
        };
        self.ended(name, outcome);
    }

    /// A command came in by `via`.
    pub fn received(&self, via: Via) {
        let origin = match via {
            Via::Http => "http",
            Via::Ws => "ws",
            Via::NmosIs05 => "nmos_is05",
            Via::Is12 => "is12",
            Via::Surface => "surface",
            Via::Automation => "automation",
            Via::System => "system",
        };
        if let Some((_, c)) = self.origin.iter().find(|(o, _)| o == origin) {
            c.inc();
        }
    }

    /// A command spent `ns` in `stage`.
    pub fn took(&self, stage: &str, ns: u64) {
        if let Some((_, h)) = self.latency.iter().find(|(s, _)| s == stage) {
            h.observe(ns as f64 / 1e9);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each refusal counts once under the outcome its problem means, and a
    // command the function does not declare counts nowhere.
    #[test]
    fn a_refusal_counts_by_what_it_means() {
        let r = Registry::new();
        let commands = Commands::register(&r, &["cut"]);
        for (code, outcome) in [
            ("unauthenticated", "rejected_auth"),
            ("forbidden", "rejected_auth"),
            ("malformed", "rejected_invalid"),
            ("locked", "rejected_invalid"),
            ("expired", "late"),
            ("too_soon", "late"),
            ("not_applied", "not_applied"),
        ] {
            let count = || {
                let of = |(n, o, c): &(String, String, Counter)| {
                    (n == "cut" && o == outcome).then(|| c.get())
                };
                commands.total.iter().find_map(of).unwrap()
            };
            let before = count();
            commands.refused("cut", &Problem::new(code));
            assert_eq!(count(), before + 1, "{code}");
        }
        let all = || commands.total.iter().map(|(.., c)| c.get()).sum::<u64>();
        assert_eq!(all(), 7);
        commands.refused("other", &Problem::new("malformed"));
        commands.refused("cut", &Problem::new("not_found"));
        assert_eq!(all(), 7);
    }
}
