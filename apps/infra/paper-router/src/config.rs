use std::time::Duration;

use crate::scale::ScaleCfg;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Only get_screenshot, export and export_combined_pdf may use an extra.
    HeavyOnly,
    /// Edits may use any healthy backend, one turn per fileId.
    All,
}

#[derive(Clone)]
pub struct Config {
    pub listen: String,
    pub metrics_listen: String,
    pub mode: Mode,
    pub primary: String,
    /// Send the token header to the primary too (test setup; live primary is local).
    pub primary_auth: bool,
    pub extras: Vec<String>,
    pub token: String,
    pub settle: Duration,
    pub gate_max: Duration,
    pub extra_timeout: Duration,
    pub probe_every: Duration,
    pub max_body: usize,
    pub drain_max: Duration,
    /// How long an edit waits for its file turn before it gets an error.
    pub edit_wait: Duration,
    /// How long a turn stays held after an edit failed in an unsafe way.
    pub quarantine: Duration,
    pub scale: ScaleCfg,
    /// Prometheus for the memory ratios. None: the memory rules are off.
    pub prom_url: Option<String>,
    pub primary_mem_query: Option<String>,
    pub worker_mem_query: Option<String>,
    pub mem_poll: Duration,
}

/// The token must not reach logs.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("listen", &self.listen)
            .field("metrics_listen", &self.metrics_listen)
            .field("mode", &self.mode)
            .field("primary", &self.primary)
            .field("primary_auth", &self.primary_auth)
            .field("extras", &self.extras)
            .field("token", &"<redacted>")
            .field("settle", &self.settle)
            .field("gate_max", &self.gate_max)
            .field("extra_timeout", &self.extra_timeout)
            .field("probe_every", &self.probe_every)
            .field("max_body", &self.max_body)
            .field("drain_max", &self.drain_max)
            .field("edit_wait", &self.edit_wait)
            .field("quarantine", &self.quarantine)
            .field("scale", &self.scale)
            .field("primary_mem_query", &self.primary_mem_query)
            .field("worker_mem_query", &self.worker_mem_query)
            .field("mem_poll", &self.mem_poll)
            .finish()
    }
}

fn secs(name: &str, default: f64) -> Result<Duration, String> {
    match std::env::var(name) {
        Ok(v) => v
            .parse::<f64>()
            .ok()
            .filter(|x| *x >= 0.0 && x.is_finite())
            .map(Duration::from_secs_f64)
            .ok_or_else(|| format!("{name} must be a number of seconds")),
        Err(_) => Ok(Duration::from_secs_f64(default)),
    }
}

fn num<T: std::str::FromStr>(name: &str, default: T) -> Result<T, String> {
    match std::env::var(name) {
        Ok(v) => v
            .trim()
            .parse()
            .map_err(|_| format!("{name} must be a number")),
        Err(_) => Ok(default),
    }
}

fn opt(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// "http://host:port" (optional trailing slash) into host and port.
pub fn parse_url(url: &str) -> Option<(String, u16)> {
    let rest = url.strip_prefix("http://")?.trim_end_matches('/');
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().ok()?),
        None => (rest, 80),
    };
    if host.is_empty() || host.contains('/') {
        return None;
    }
    Some((host.to_string(), port))
}

impl Config {
    pub fn from_env() -> Result<Config, String> {
        let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
        let mode = match env("MODE", "heavy-only").as_str() {
            "heavy-only" => Mode::HeavyOnly,
            "all" => Mode::All,
            other => return Err(format!("MODE must be heavy-only or all, got {other}")),
        };
        let cfg = Config {
            listen: env("LISTEN", "127.0.0.1:8083"),
            metrics_listen: env("METRICS_LISTEN", "0.0.0.0:9104"),
            mode,
            primary: env("PRIMARY", "http://127.0.0.1:8082"),
            primary_auth: env("PRIMARY_AUTH", "0") == "1",
            extras: env("EXTRAS", "")
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            token: env("ROUTER_TOKEN", ""),
            settle: secs("SETTLE_SECONDS", 0.1)?,
            gate_max: secs("GATE_MAX_SECONDS", 5.0)?,
            extra_timeout: secs("EXTRA_TIMEOUT_SECONDS", 90.0)?,
            probe_every: secs("PROBE_SECONDS", 5.0)?,
            max_body: env("MAX_BODY_MB", "64")
                .parse::<usize>()
                .map_err(|_| "MAX_BODY_MB must be a number".to_string())?
                * 1024
                * 1024,
            drain_max: secs("DRAIN_MAX_SECONDS", 120.0)?,
            edit_wait: secs("EDIT_WAIT_SECONDS", 60.0)?,
            quarantine: secs("EDIT_QUARANTINE_SECONDS", 120.0)?,
            scale: ScaleCfg {
                wake1: num("SCALE_WAKE1", 2)?,
                wake2: num("SCALE_WAKE2", 4)?,
                sustain: Duration::from_millis(num("SCALE_SUSTAIN_MS", 2000)?),
                quiet: secs("SCALE_QUIET_SECS", 60.0)?,
                primary_mem: num("SCALE_PRIMARY_MEM_PCT", 80.0_f64)? / 100.0,
                worker_mem: num("SCALE_WORKER_MEM_PCT", 70.0_f64)? / 100.0,
            },
            prom_url: opt("PROM_URL"),
            primary_mem_query: opt("PRIMARY_MEM_QUERY"),
            worker_mem_query: opt("WORKER_MEM_QUERY"),
            mem_poll: secs("MEM_POLL_SECS", 15.0)?,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        if parse_url(&self.primary).is_none() {
            return Err("PRIMARY must look like http://host:port".into());
        }
        for e in &self.extras {
            if parse_url(e).is_none() {
                return Err("every EXTRAS entry must look like http://host:port".into());
            }
        }
        if self
            .prom_url
            .as_deref()
            .is_some_and(|u| parse_url(u).is_none())
        {
            return Err("PROM_URL must look like http://host:port".into());
        }
        if self.scale.wake1 == 0 {
            return Err("SCALE_WAKE1 must be above 0".into());
        }
        if self.scale.wake2 < self.scale.wake1 {
            return Err("SCALE_WAKE2 must not be below SCALE_WAKE1".into());
        }
        for (name, ratio) in [
            ("SCALE_PRIMARY_MEM_PCT", self.scale.primary_mem),
            ("SCALE_WORKER_MEM_PCT", self.scale.worker_mem),
        ] {
            // Not a number is in no range.
            if !(0.0..=1.0).contains(&ratio) {
                return Err(format!("{name} must be from 0 to 100"));
            }
        }
        if self.mem_poll.is_zero() {
            return Err("MEM_POLL_SECS must be above 0".into());
        }
        if !self.extras.is_empty() && self.token.is_empty() {
            return Err("ROUTER_TOKEN is required when EXTRAS is set".into());
        }
        Ok(())
    }

    /// Defaults for tests.
    pub fn for_test(primary: &str, extras: &[String], mode: Mode) -> Config {
        Config {
            listen: "127.0.0.1:0".into(),
            metrics_listen: "127.0.0.1:0".into(),
            mode,
            primary: primary.into(),
            primary_auth: false,
            extras: extras.to_vec(),
            token: "test-token".into(),
            settle: Duration::from_millis(100),
            gate_max: Duration::from_secs(2),
            extra_timeout: Duration::from_millis(600),
            probe_every: Duration::from_millis(100),
            max_body: 64 * 1024 * 1024,
            drain_max: Duration::from_secs(5),
            edit_wait: Duration::from_secs(5),
            quarantine: Duration::from_millis(500),
            scale: ScaleCfg::default(),
            prom_url: None,
            primary_mem_query: None,
            worker_mem_query: None,
            mem_poll: Duration::from_secs(15),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_settings_are_checked() {
        let with = |f: fn(&mut ScaleCfg)| {
            let mut c = Config::for_test("http://h:1", &[], Mode::All);
            f(&mut c.scale);
            c.validate()
        };
        assert!(with(|_| {}).is_ok());
        assert!(with(|s| s.wake1 = 0).is_err());
        assert!(with(|s| s.wake2 = 1).is_err());
        assert!(with(|s| s.wake2 = s.wake1).is_ok());
        assert!(with(|s| s.primary_mem = f64::NAN).is_err());
        assert!(with(|s| s.worker_mem = f64::INFINITY).is_err());
        assert!(with(|s| s.primary_mem = -0.01).is_err());
        assert!(with(|s| s.worker_mem = 1.01).is_err());
        assert!(with(|s| (s.primary_mem, s.worker_mem) = (0.0, 1.0)).is_ok());
    }

    #[test]
    fn urls() {
        assert_eq!(parse_url("http://a.b:8090"), Some(("a.b".into(), 8090)));
        assert_eq!(parse_url("http://a.b:8090/"), Some(("a.b".into(), 8090)));
        assert_eq!(parse_url("http://a.b"), Some(("a.b".into(), 80)));
        assert_eq!(parse_url("https://a.b"), None);
        assert_eq!(parse_url("http://a.b:x"), None);
    }

    #[test]
    fn debug_hides_token() {
        let c = Config::for_test("http://127.0.0.1:1", &[], Mode::HeavyOnly);
        let text = format!("{c:?}");
        assert!(!text.contains(&c.token));
        assert!(text.contains("redacted"));
    }

    #[test]
    fn extras_need_token() {
        let mut c = Config::for_test(
            "http://127.0.0.1:1",
            &["http://x:2".into()],
            Mode::HeavyOnly,
        );
        assert!(c.validate().is_ok());
        c.token.clear();
        assert!(c.validate().is_err());
    }
}
