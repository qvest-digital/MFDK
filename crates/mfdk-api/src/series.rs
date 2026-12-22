//! The series sign-in reports to; the default ones are exported nowhere.

use mfdk_obs::metrics::{Counter, Gauge, Registry};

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
