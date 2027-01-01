//! Hand-written Prometheus text output. Labels are bounded: four groups,
//! and backend names come from the fixed config.
use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use crate::state::{lock, Backend};

const BUCKETS: [f64; 11] = [0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0];

#[derive(Default)]
struct Hist {
    counts: [u64; 12],
    sum: f64,
}

#[derive(Default)]
pub struct Metrics {
    calls: Mutex<BTreeMap<(String, String), u64>>,
    wait: Mutex<BTreeMap<String, Hist>>,
    failovers: Mutex<BTreeMap<&'static str, u64>>,
}

impl Metrics {
    pub fn call(&self, group: &str, backend: &str) {
        *lock(&self.calls)
            .entry((group.to_string(), backend.to_string()))
            .or_default() += 1;
    }

    pub fn waited(&self, group: &str, secs: f64) {
        let mut m = lock(&self.wait);
        let h = m.entry(group.to_string()).or_default();
        let i = BUCKETS
            .iter()
            .position(|b| secs <= *b)
            .unwrap_or(BUCKETS.len());
        h.counts[i] += 1;
        h.sum += secs;
    }

    pub fn failover(&self, reason: &'static str) {
        *lock(&self.failovers).entry(reason).or_default() += 1;
    }

    pub fn failover_total(&self) -> u64 {
        lock(&self.failovers).values().sum()
    }

    /// `queued` counts heavy calls that wait in the router and have no backend yet.
    pub fn render(&self, backends: &[Arc<Backend>], files: usize, queued: usize) -> String {
        let mut o = String::new();
        let _ = writeln!(o, "# TYPE paper_router_calls_total counter");
        for ((g, b), n) in lock(&self.calls).iter() {
            let _ = writeln!(
                o,
                "paper_router_calls_total{{group=\"{g}\",backend=\"{b}\"}} {n}"
            );
        }
        let _ = writeln!(o, "# TYPE paper_router_queue_wait_seconds histogram");
        for (g, h) in lock(&self.wait).iter() {
            let mut cum = 0;
            for (i, b) in BUCKETS.iter().enumerate() {
                cum += h.counts[i];
                let _ = writeln!(
                    o,
                    "paper_router_queue_wait_seconds_bucket{{group=\"{g}\",le=\"{b}\"}} {cum}"
                );
            }
            cum += h.counts[BUCKETS.len()];
            let _ = writeln!(
                o,
                "paper_router_queue_wait_seconds_bucket{{group=\"{g}\",le=\"+Inf\"}} {cum}"
            );
            let _ = writeln!(
                o,
                "paper_router_queue_wait_seconds_sum{{group=\"{g}\"}} {}",
                h.sum
            );
            let _ = writeln!(
                o,
                "paper_router_queue_wait_seconds_count{{group=\"{g}\"}} {cum}"
            );
        }
        let _ = writeln!(o, "# TYPE paper_router_running gauge");
        for b in backends {
            let _ = writeln!(
                o,
                "paper_router_running{{backend=\"{}\"}} {}",
                b.name,
                b.running.load(Ordering::Relaxed)
            );
        }
        let _ = writeln!(o, "# TYPE paper_router_waiting gauge");
        for b in backends {
            let _ = writeln!(
                o,
                "paper_router_waiting{{backend=\"{}\"}} {}",
                b.name,
                b.waiting.load(Ordering::Relaxed)
            );
        }
        let _ = writeln!(o, "paper_router_waiting{{backend=\"queue\"}} {queued}");
        let _ = writeln!(o, "# TYPE paper_router_backend_healthy gauge");
        for b in backends {
            let _ = writeln!(
                o,
                "paper_router_backend_healthy{{backend=\"{}\"}} {}",
                b.name,
                u8::from(b.is_healthy())
            );
        }
        let _ = writeln!(o, "# TYPE paper_router_failovers_total counter");
        for (r, n) in lock(&self.failovers).iter() {
            let _ = writeln!(o, "paper_router_failovers_total{{reason=\"{r}\"}} {n}");
        }
        let _ = writeln!(
            o,
            "# TYPE paper_router_tracked_files gauge\npaper_router_tracked_files {files}"
        );
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_bounded_series() {
        let m = Metrics::default();
        m.call("heavy", "extra0");
        m.call("heavy", "extra0");
        m.waited("heavy", 0.3);
        m.waited("heavy", 500.0);
        m.failover("timeout");
        let b = vec![Arc::new(Backend::new(
            "primary".into(),
            "h".into(),
            1,
            true,
            false,
        ))];
        let t = m.render(&b, 3, 2);
        assert!(t.contains("paper_router_waiting{backend=\"queue\"} 2"));
        assert!(t.contains("paper_router_calls_total{group=\"heavy\",backend=\"extra0\"} 2"));
        assert!(t.contains("le=\"0.5\"} 1"));
        assert!(t.contains("le=\"+Inf\"} 2"));
        assert!(t.contains("paper_router_failovers_total{reason=\"timeout\"} 1"));
        assert!(t.contains("paper_router_backend_healthy{backend=\"primary\"} 1"));
        assert_eq!(m.failover_total(), 1);
    }
}
