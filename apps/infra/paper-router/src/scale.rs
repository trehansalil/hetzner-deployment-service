//! How many extra copies should run. KEDA reads the answer from GET /scale.
use std::time::Duration;

use serde_json::Value;
use tokio::time::Instant;

#[derive(Clone, Debug)]
pub struct ScaleCfg {
    pub wake1: usize,
    pub wake2: usize,
    pub sustain: Duration,
    pub quiet: Duration,
    /// Memory limits as 0..1 ratios.
    pub primary_mem: f64,
    pub worker_mem: f64,
}

impl Default for ScaleCfg {
    fn default() -> ScaleCfg {
        ScaleCfg {
            wake1: 2,
            wake2: 4,
            sustain: Duration::from_millis(2000),
            quiet: Duration::from_secs(60),
            primary_mem: 0.80,
            worker_mem: 0.70,
        }
    }
}

/// What the router sees at one moment. A memory value that is unknown is `None`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Seen {
    pub demand: usize,
    pub primary_mem: Option<f64>,
    pub worker_mem: Option<f64>,
    pub healthy_extras: usize,
}

pub struct Scaler {
    cfg: ScaleCfg,
    above1: Option<Instant>,
    above2: Option<Instant>,
    zero_since: Option<Instant>,
    /// The latched level, before the worker limit.
    level: usize,
}

impl Scaler {
    pub fn new(cfg: ScaleCfg) -> Scaler {
        Scaler {
            cfg,
            above1: None,
            above2: None,
            zero_since: None,
            level: 0,
        }
    }

    /// Work came and went between two steps: the quiet time starts again.
    pub fn touch(&mut self) {
        self.zero_since = None;
    }

    /// The wanted number of extras.
    pub fn step(&mut self, now: Instant, s: Seen) -> usize {
        let sustain = self.cfg.sustain;
        let held = |since: &mut Option<Instant>, above: bool| {
            if !above {
                *since = None;
                return false;
            }
            now.duration_since(*since.get_or_insert(now)) >= sustain
        };
        let one = held(&mut self.above1, s.demand >= self.cfg.wake1);
        let two = held(&mut self.above2, s.demand >= self.cfg.wake2);
        if two {
            self.level = 2;
        } else if one {
            self.level = self.level.max(1);
        }
        if s.demand >= 1 && s.primary_mem.is_some_and(|m| m > self.cfg.primary_mem) {
            self.level = self.level.max(1);
        }
        if s.demand == 0 {
            let since = *self.zero_since.get_or_insert(now);
            if now.duration_since(since) >= self.cfg.quiet {
                self.level = 0;
            }
        } else {
            self.zero_since = None;
        }
        if s.worker_mem.is_some_and(|m| m > self.cfg.worker_mem) {
            if s.demand == 0 {
                self.level = 0;
            }
            return self.level.min(s.healthy_extras);
        }
        self.level
    }
}

/// Percent-encode a query string value.
pub fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The one value of a Prometheus instant query reply (vector of one, or scalar).
pub fn prom_value(body: &[u8]) -> Option<f64> {
    let v: Value = serde_json::from_slice(body).ok()?;
    if v.get("status")? != "success" {
        return None;
    }
    let data = v.get("data")?;
    let text = match data.get("resultType")?.as_str()? {
        "scalar" => data.pointer("/result/1")?,
        "vector" => {
            let r = data.get("result")?.as_array()?;
            if r.len() != 1 {
                return None;
            }
            r[0].pointer("/value/1")?
        }
        _ => return None,
    };
    text.as_str()?.parse::<f64>().ok().filter(|x| x.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(demand: usize) -> Seen {
        Seen {
            demand,
            healthy_extras: 0,
            ..Seen::default()
        }
    }

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    #[test]
    fn levels_need_sustained_demand() {
        let t = Instant::now();
        let mut s = Scaler::new(ScaleCfg::default());
        assert_eq!(s.step(t, seen(2)), 0);
        assert_eq!(s.step(at(t, 1900), seen(2)), 0);
        // a dip starts the time again
        assert_eq!(s.step(at(t, 1950), seen(1)), 0);
        assert_eq!(s.step(at(t, 2000), seen(3)), 0);
        assert_eq!(s.step(at(t, 3900), seen(3)), 0);
        assert_eq!(s.step(at(t, 4000), seen(3)), 1);
        assert_eq!(s.step(at(t, 4200), seen(4)), 1);
        assert_eq!(s.step(at(t, 6200), seen(4)), 2);
    }

    #[test]
    fn level_is_latched_until_quiet() {
        let t = Instant::now();
        let mut s = Scaler::new(ScaleCfg::default());
        s.step(t, seen(5));
        assert_eq!(s.step(at(t, 2000), seen(5)), 2);
        assert_eq!(s.step(at(t, 3000), seen(1)), 2);
        assert_eq!(s.step(at(t, 4000), seen(0)), 2);
        assert_eq!(s.step(at(t, 63_000), seen(0)), 2);
        // work between two steps restarts the quiet time
        s.touch();
        assert_eq!(s.step(at(t, 65_000), seen(0)), 2);
        assert_eq!(s.step(at(t, 124_000), seen(0)), 2);
        assert_eq!(s.step(at(t, 125_000), seen(0)), 0);
    }

    #[test]
    fn primary_memory_wakes_one_when_busy() {
        let t = Instant::now();
        let mut s = Scaler::new(ScaleCfg::default());
        let mut x = seen(0);
        x.primary_mem = Some(0.9);
        assert_eq!(s.step(t, x), 0);
        x.demand = 1;
        x.primary_mem = Some(0.8);
        assert_eq!(s.step(t, x), 0);
        x.primary_mem = None;
        assert_eq!(s.step(t, x), 0);
        x.primary_mem = Some(0.81);
        assert_eq!(s.step(t, x), 1);
    }

    #[test]
    fn worker_memory_caps_the_level() {
        let t = Instant::now();
        let mut s = Scaler::new(ScaleCfg::default());
        let mut x = seen(5);
        x.worker_mem = Some(0.75);
        s.step(t, x);
        assert_eq!(s.step(at(t, 2000), x), 0, "no new helper starts");
        x.healthy_extras = 1;
        assert_eq!(s.step(at(t, 2200), x), 1, "a running helper stays");
        x.worker_mem = None;
        assert_eq!(s.step(at(t, 2400), x), 2, "unknown memory: no cap");
        x.worker_mem = Some(0.75);
        x.demand = 0;
        assert_eq!(s.step(at(t, 2600), x), 0, "idle: sleep at once");
        x.worker_mem = Some(0.5);
        assert_eq!(s.step(at(t, 2800), x), 0, "the latch was cleared");
    }

    #[test]
    fn prometheus_replies() {
        let v = br#"{"status":"success","data":{"resultType":"vector","result":[{"metric":{},"value":[1,"0.42"]}]}}"#;
        assert_eq!(prom_value(v), Some(0.42));
        let s = br#"{"status":"success","data":{"resultType":"scalar","result":[1,"1"]}}"#;
        assert_eq!(prom_value(s), Some(1.0));
        let empty = br#"{"status":"success","data":{"resultType":"vector","result":[]}}"#;
        assert_eq!(prom_value(empty), None);
        let nan = br#"{"status":"success","data":{"resultType":"scalar","result":[1,"NaN"]}}"#;
        assert_eq!(prom_value(nan), None);
        assert_eq!(prom_value(b"oops"), None);
        assert_eq!(encode("a{b=\"c d\"}"), "a%7Bb%3D%22c%20d%22%7D");
    }
}
