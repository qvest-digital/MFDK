//! The container's CPU throttling and pressure, and its memory limit, from its cgroup v2 files.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::metrics::Gauge;

/// Where the container's cgroup is mounted.
pub const ROOT: &str = "/sys/fs/cgroup";

/// The `throttled_usec` of a `cpu.stat`.
pub fn throttled_usec(cpu_stat: &str) -> Option<u64> {
    cpu_stat
        .lines()
        .find_map(|l| l.strip_prefix("throttled_usec "))
        .and_then(|v| v.trim().parse().ok())
}

/// The `some avg10` of a `cpu.pressure`, as a ratio.
pub fn pressure_some_avg10(cpu_pressure: &str) -> Option<f64> {
    let some = cpu_pressure.lines().find_map(|l| l.strip_prefix("some "))?;
    let avg10 = some.split(' ').find_map(|f| f.strip_prefix("avg10="))?;
    avg10.parse::<f64>().ok().map(|p| p / 100.0)
}

/// The memory limit in bytes of the cgroup at `root`; `None` without one.
pub fn memory_max(root: &str) -> Option<u64> {
    let max = std::fs::read_to_string(format!("{root}/memory.max")).ok()?;
    max.trim().parse().ok()
}

/// Raises `throttled` to the time throttled, in us, and sets `pressure`,
/// each as far as the cgroup at `root` says it.
pub fn sample(root: &str, throttled: &AtomicU64, pressure: &Gauge) {
    let (time, some) = read(root);
    if let Some(t) = time {
        throttled.fetch_max(t, Ordering::Relaxed);
    }
    if let Some(p) = some {
        pressure.set(p);
    }
}

fn read(root: &str) -> (Option<u64>, Option<f64>) {
    let file = |name: &str| std::fs::read_to_string(format!("{root}/{name}")).ok();
    (
        file("cpu.stat").as_deref().and_then(throttled_usec),
        file("cpu.pressure")
            .as_deref()
            .and_then(pressure_some_avg10),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cgroup_files_parse() {
        let stat = "usage_usec 100\nnr_throttled 3\nthrottled_usec 2500\n";
        assert_eq!(throttled_usec(stat), Some(2500));
        assert_eq!(throttled_usec("usage_usec 1\n"), None);
        let pressure = "some avg10=12.50 avg60=1.00 avg300=0.00 total=9\n\
                        full avg10=1.00 avg60=0.00 avg300=0.00 total=1\n";
        assert_eq!(pressure_some_avg10(pressure), Some(0.125));
        assert_eq!(pressure_some_avg10("full avg10=1.00\n"), None);
    }
}
