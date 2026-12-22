//! Reads a registry's series as `/metrics` gives them.
#![allow(dead_code)]

use mfdk_obs::metrics::Registry;

/// The value of the series `name`, labels included, as `/metrics` gives it.
pub fn series(r: &Registry, name: &str) -> f64 {
    let text = r.render();
    let line = text
        .lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(' '));
    line.unwrap_or_else(|| panic!("no {name}")).parse().unwrap()
}

/// The checks of a `method` credential, admitted and refused.
pub fn checks(r: &Registry, method: &str) -> (f64, f64) {
    let of = |outcome| {
        let labels = format!("{{method=\"{method}\",outcome=\"{outcome}\"}}");
        series(r, &format!("mfdk_auth_requests_total{labels}"))
    };
    (of("ok"), of("refused"))
}
