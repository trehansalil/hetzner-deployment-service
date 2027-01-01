//! The router: passthrough to the primary, heavy calls (and in mode `all`
//! edits) to extra Paper copies.
use std::any::Any;
use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty, Full, LengthLimitError, Limited};
use hyper::body::{Frame, Incoming, SizeHint};
use hyper::header::{
    HeaderMap, HeaderName, HeaderValue, ACCEPT, CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST,
};
use hyper::http::request::Parts;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, Uri};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::time::Instant;
use tracing::{info, warn};

use crate::config::{parse_url, Config, Mode};
use crate::metrics::Metrics;
use crate::proto::{self, Call, Group, Parsed};
use crate::queue::{HeavyQueue, May, Slot, Waiting};
use crate::scale::{encode, prom_value, Scaler, Seen};
use crate::state::{choose, lock, Backend, Files, Hold, LoadGuard, Lock, SessSlot};

pub type BoxErr = Box<dyn std::error::Error + Send + Sync>;
pub type Body = BoxBody<Bytes, BoxErr>;
type HClient = Client<HttpConnector, Body>;

const TOKEN_HEADER: &str = "x-paper-router-token";
const EXTRA_PATH: &str = "/mcp";
const SESSION_HEADER: &str = "mcp-session-id";
const INITS_CAP: usize = 2000;
/// A pod that was removed must fail fast, and as a failure that is safe to retry.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const SCALE_TICK: Duration = Duration::from_millis(200);
/// How often to probe an extra that is wanted and not yet there.
const WAKE_PROBE: Duration = Duration::from_secs(1);

/// One memory ratio from Prometheus.
#[derive(Default)]
struct Mem {
    value: Mutex<Option<(f64, Instant)>>,
}

impl Mem {
    /// None when missing, or older than three polls.
    fn get(&self, poll: Duration) -> Option<f64> {
        lock(&self.value)
            .filter(|(_, at)| at.elapsed() <= poll * 3)
            .map(|(v, _)| v)
    }
}

fn full(b: impl Into<Bytes>) -> Body {
    Full::new(b.into())
        .map_err(|never| -> BoxErr { match never {} })
        .boxed()
}

fn empty() -> Body {
    Empty::<Bytes>::new()
        .map_err(|never| -> BoxErr { match never {} })
        .boxed()
}

fn text_resp(status: StatusCode, msg: &str) -> Response<Body> {
    let mut r = Response::new(full(msg.to_string()));
    *r.status_mut() = status;
    r.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    r
}

fn json_resp(bytes: Vec<u8>) -> Response<Body> {
    let mut r = Response::new(full(bytes));
    r.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    r
}

fn is_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "proxy-connection"
    )
}

/// Header names listed in the Connection header. They are hop by hop too.
fn conn_tokens(h: &HeaderMap) -> Vec<String> {
    h.get_all(CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect()
}

/// Why a call on an extra failed. `safe` means the tool call certainly did not run there.
#[derive(Debug, Clone, Copy)]
pub struct Fail {
    pub safe: bool,
    pub reason: &'static str,
}

struct ExtraReply {
    status: StatusCode,
    ctype: String,
    body: Vec<u8>,
}

pub struct ActiveGuard(Arc<AtomicUsize>);

impl ActiveGuard {
    fn new(c: &Arc<AtomicUsize>) -> ActiveGuard {
        c.fetch_add(1, Ordering::SeqCst);
        ActiveGuard(c.clone())
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

type Keep = Box<dyn Any + Send + Sync>;

fn keep<T: Any + Send + Sync>(t: T) -> Keep {
    Box::new(t)
}

/// Response body that keeps guards (counters, the active-call mark) until the client has
/// read it or gone away.
struct Held {
    inner: Body,
    _keep: Vec<Keep>,
}

impl hyper::body::Body for Held {
    type Data = Bytes;
    type Error = BoxErr;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxErr>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

fn with_keep(resp: Response<Body>, k: Vec<Keep>) -> Response<Body> {
    let (p, body) = resp.into_parts();
    Response::from_parts(
        p,
        Held {
            inner: body,
            _keep: k,
        }
        .boxed(),
    )
}

/// Body fed by a task that reads the backend reply.
struct PumpBody(mpsc::Receiver<Result<Frame<Bytes>, BoxErr>>);

impl hyper::body::Body for PumpBody {
    type Data = Bytes;
    type Error = BoxErr;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxErr>>> {
        self.0.poll_recv(cx)
    }
}

/// One edit: what it excludes, and the call itself if it is a plain one that may run on an extra.
struct EditJob {
    lock: Lock,
    call: Option<Call>,
    sid: String,
}

pub struct App {
    pub cfg: Config,
    client: HClient,
    pub backends: Vec<Arc<Backend>>,
    pub files: Arc<Files>,
    pub metrics: Metrics,
    inits: Mutex<HashMap<String, (Value, Instant)>>,
    active: Arc<AtomicUsize>,
    ids: AtomicU64,
    rng: AtomicU64,
    /// Makes choosing a backend and counting the call one step.
    pick_lock: Mutex<()>,
    pub queue: Arc<HeavyQueue>,
    /// Extras the scaler wants now.
    desired: AtomicUsize,
    primary_mem: Mem,
    worker_mem: Mem,
    /// Wakes the probes of absent extras when more are wanted.
    wake: Notify,
}

impl App {
    pub fn new(cfg: Config) -> Arc<App> {
        let mut backends = Vec::new();
        let (h, p) = parse_url(&cfg.primary).unwrap_or(("127.0.0.1".into(), 8082));
        backends.push(Arc::new(Backend::new(
            "primary".into(),
            h,
            p,
            true,
            cfg.primary_auth,
        )));
        for (i, e) in cfg.extras.iter().enumerate() {
            let (h, p) = parse_url(e).unwrap_or(("127.0.0.1".into(), 1));
            backends.push(Arc::new(Backend::new(
                format!("extra{i}"),
                h,
                p,
                false,
                true,
            )));
        }
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(1);
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(CONNECT_TIMEOUT));
        let client = Client::builder(TokioExecutor::new()).build(connector);
        let queue = HeavyQueue::new(backends.clone());
        Arc::new(App {
            cfg,
            client,
            backends,
            files: Arc::new(Files::default()),
            metrics: Metrics::default(),
            inits: Mutex::new(HashMap::new()),
            active: Arc::new(AtomicUsize::new(0)),
            // Below 2^53 so a JavaScript backend keeps every digit.
            ids: AtomicU64::new(secs * 1_000_000),
            rng: AtomicU64::new(secs | 1),
            pick_lock: Mutex::new(()),
            queue,
            desired: AtomicUsize::new(0),
            primary_mem: Mem::default(),
            worker_mem: Mem::default(),
            wake: Notify::new(),
        })
    }

    pub fn active_calls(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }

    fn next_id(&self) -> u64 {
        self.ids.fetch_add(1, Ordering::Relaxed)
    }

    fn rand(&self) -> u64 {
        let mut x = self.rng.load(Ordering::Relaxed);
        loop {
            let mut n = x;
            n ^= n << 13;
            n ^= n >> 7;
            n ^= n << 17;
            match self
                .rng
                .compare_exchange_weak(x, n, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return n,
                Err(c) => x = c,
            }
        }
    }

    /// Choose a backend for an edit and count the call as waiting there, in one step.
    fn pick_guard(&self) -> (Arc<Backend>, LoadGuard) {
        let _g = lock(&self.pick_lock);
        let loads: Vec<usize> = self
            .backends
            .iter()
            .map(|b| b.running.load(Ordering::Relaxed) + b.waiting.load(Ordering::Relaxed))
            .collect();
        let healthy: Vec<bool> = self.backends.iter().map(|b| b.is_healthy()).collect();
        let b = self.backends[choose(&loads, &healthy, self.rand(), true)].clone();
        let lg = LoadGuard::waiting(&b, false);
        (b, lg)
    }

    // ---------- scale ----------

    /// Heavy calls queued or running, plus, in mode all, the edits queued or running. In
    /// heavy-only mode an edit never uses an extra.
    pub fn demand(&self) -> usize {
        let edits = match self.cfg.mode {
            Mode::All => self.files.edit_demand(),
            Mode::HeavyOnly => 0,
        };
        self.queue.in_flight() + edits
    }

    /// Changes when work that counts as demand arrived.
    fn arrivals(&self) -> (u64, u64) {
        let edits = match self.cfg.mode {
            Mode::All => self.files.mark(),
            Mode::HeavyOnly => 0,
        };
        (edits, self.queue.issued())
    }

    pub fn desired_replicas(&self) -> usize {
        self.desired.load(Ordering::Relaxed)
    }

    async fn scale_loop(self: Arc<Self>) {
        let mut scaler = Scaler::new(self.cfg.scale.clone());
        let mut marks = self.arrivals();
        let mut tick = tokio::time::interval(SCALE_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let now_marks = self.arrivals();
            if now_marks != marks {
                marks = now_marks;
                scaler.touch();
            }
            let seen = Seen {
                demand: self.demand(),
                primary_mem: self.primary_mem.get(self.cfg.mem_poll),
                worker_mem: self.worker_mem.get(self.cfg.mem_poll),
                healthy_extras: self
                    .backends
                    .iter()
                    .skip(1)
                    .filter(|b| b.is_healthy())
                    .count(),
            };
            let level = scaler.step(Instant::now(), seen);
            let old = self.desired.swap(level, Ordering::Relaxed);
            if old != level {
                info!(
                    "wanted extras: {old} -> {level} (demand {}, primary mem {:?}, worker mem {:?})",
                    seen.demand, seen.primary_mem, seen.worker_mem
                );
                if level > old {
                    self.wake.notify_waiters();
                }
            }
        }
    }

    async fn query(&self, base: &str, query: &str) -> Option<f64> {
        let url = format!(
            "{}/api/v1/query?query={}",
            base.trim_end_matches('/'),
            encode(query)
        );
        let req = Request::builder().uri(url).body(empty()).ok()?;
        tokio::time::timeout(Duration::from_secs(5), async {
            let resp = self.client.request(req).await.ok()?;
            let body = Limited::new(resp.into_body(), 1 << 20)
                .collect()
                .await
                .ok()?;
            prom_value(&body.to_bytes())
        })
        .await
        .ok()?
    }

    async fn mem_loop(self: Arc<Self>) {
        let Some(base) = self.cfg.prom_url.clone() else {
            info!("PROM_URL is not set: memory rules are off");
            return;
        };
        let rules = [
            ("primary", &self.cfg.primary_mem_query, &self.primary_mem),
            ("worker", &self.cfg.worker_mem_query, &self.worker_mem),
        ];
        let mut known: [Option<bool>; 2] = [None, None];
        loop {
            for (i, (name, query, mem)) in rules.iter().enumerate() {
                let v = match query {
                    Some(q) => self.query(&base, q).await,
                    None => None,
                };
                if let Some(v) = v {
                    *lock(&mem.value) = Some((v, Instant::now()));
                } else {
                    *lock(&mem.value) = None;
                }
                if known[i] != Some(v.is_some()) {
                    known[i] = Some(v.is_some());
                    if v.is_some() {
                        info!("{name} memory ratio is available");
                    } else {
                        warn!("{name} memory ratio is missing: its rule is off");
                    }
                }
            }
            tokio::time::sleep(self.cfg.mem_poll).await;
        }
    }

    /// Text for GET /metrics.
    fn metrics_text(&self) -> String {
        let mut o = self
            .metrics
            .render(&self.backends, self.files.len(), self.queue.queued());
        let mut gauge = |name: &str, v: String| {
            o.push_str(&format!("# TYPE {name} gauge\n{name} {v}\n"));
        };
        gauge("paper_router_demand", self.demand().to_string());
        gauge(
            "paper_router_desired_replicas",
            self.desired_replicas().to_string(),
        );
        // An unknown ratio has no series.
        if let Some(v) = self.primary_mem.get(self.cfg.mem_poll) {
            gauge("paper_router_primary_mem_ratio", v.to_string());
        }
        if let Some(v) = self.worker_mem.get(self.cfg.mem_poll) {
            gauge("paper_router_worker_mem_ratio", v.to_string());
        }
        o
    }

    // ---------- serving ----------

    /// Accept until `shutdown` resolves, then wait for running tool calls.
    pub async fn run(self: &Arc<Self>, listener: TcpListener, shutdown: impl Future<Output = ()>) {
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                acc = listener.accept() => {
                    let Ok((stream, _)) = acc else { continue };
                    let _ = stream.set_nodelay(true);
                    let app = self.clone();
                    tokio::spawn(async move {
                        let svc = service_fn(move |req| app.clone().handle(req));
                        let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await;
                    });
                }
            }
        }
        drop(listener);
        info!("shutting down, running calls: {}", self.active_calls());
        let deadline = Instant::now() + self.cfg.drain_max;
        while self.active_calls() > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        info!("stopped, calls still running: {}", self.active_calls());
    }

    pub async fn run_metrics(self: Arc<Self>, listener: TcpListener) {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            let app = self.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let resp = if req.uri().path() == "/scale" {
                        json_resp(
                            json!({"replicas": app.desired_replicas(), "demand": app.demand()})
                                .to_string()
                                .into_bytes(),
                        )
                    } else {
                        Response::new(full(app.metrics_text()))
                    };
                    async move { Ok::<_, Infallible>(resp) }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    }

    /// Health probes for the extras, the scale signal and eviction of idle state.
    pub fn spawn_background(self: &Arc<Self>) {
        for (i, b) in self.backends.iter().enumerate().skip(1) {
            let app = self.clone();
            let b = b.clone();
            tokio::spawn(async move {
                loop {
                    let ok = app.probe(&b).await;
                    app.set_health(&b, ok);
                    if ok {
                        tokio::time::sleep(app.cfg.probe_every).await;
                        continue;
                    }
                    let every = if i <= app.desired_replicas() {
                        app.cfg.probe_every.min(WAKE_PROBE)
                    } else {
                        app.cfg.probe_every
                    };
                    tokio::select! {
                        _ = tokio::time::sleep(every) => {}
                        _ = app.wake.notified() => {}
                    }
                }
            });
        }
        tokio::spawn(self.clone().scale_loop());
        tokio::spawn(self.clone().mem_loop());
        let app = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                app.evict();
            }
        });
    }

    pub fn evict(self: &Arc<Self>) {
        self.files.evict(Duration::from_secs(60));
        for b in self.backends.iter().skip(1) {
            let gone = b.evict_sessions(Duration::from_secs(3600));
            self.close_sessions(b, gone);
        }
        let mut m = lock(&self.inits);
        m.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(6 * 3600));
        if m.len() > INITS_CAP {
            let mut ages: Vec<(String, Instant)> =
                m.iter().map(|(k, v)| (k.clone(), v.1)).collect();
            ages.sort_by_key(|a| a.1);
            for (k, _) in ages.into_iter().take(m.len() - INITS_CAP) {
                m.remove(&k);
            }
        }
    }

    /// Log only when the state changes. An extra that is absent stays quiet.
    pub fn set_health(self: &Arc<Self>, b: &Arc<Backend>, ok: bool) {
        let was = b.healthy.swap(ok, Ordering::Relaxed);
        if was != ok {
            if ok {
                info!("backend {} is healthy", b.name);
                // Waiting heavy calls take the new copy at once.
                self.queue.pump();
            } else {
                // Removing a copy that is not wanted is the normal way down.
                let wanted = self
                    .backends
                    .iter()
                    .position(|x| Arc::ptr_eq(x, b))
                    .is_some_and(|i| i <= self.desired_replicas());
                if wanted {
                    warn!("backend {} is unhealthy", b.name);
                } else {
                    info!("backend {} is gone", b.name);
                }
                let gone = b.clear_sessions();
                self.close_sessions(b, gone);
            }
        }
    }

    // ---------- plumbing ----------

    fn build_request(
        &self,
        b: &Backend,
        method: Method,
        pq: &str,
        headers: &HeaderMap,
        body: Body,
    ) -> Request<Body> {
        let mut req = Request::new(body);
        *req.method_mut() = method;
        *req.uri_mut() = format!("http://{}{}", b.authority(), pq)
            .parse::<Uri>()
            .unwrap_or_else(|_| Uri::from_static("/"));
        let named = conn_tokens(headers);
        let h = req.headers_mut();
        for (k, v) in headers {
            if is_hop(k)
                || named.iter().any(|n| n == k.as_str())
                || *k == HOST
                || *k == CONTENT_LENGTH
                || k.as_str() == TOKEN_HEADER
            {
                continue;
            }
            h.append(k.clone(), v.clone());
        }
        if let Ok(v) = HeaderValue::from_str(&b.authority()) {
            h.insert(HOST, v);
        }
        if b.auth {
            if let Ok(mut v) = HeaderValue::from_str(&self.cfg.token) {
                v.set_sensitive(true);
                h.insert(HeaderName::from_static(TOKEN_HEADER), v);
            }
        }
        req
    }

    fn wrap_response(resp: Response<Incoming>) -> Response<Body> {
        let (mut parts, body) = resp.into_parts();
        let named = conn_tokens(&parts.headers);
        let drop: Vec<HeaderName> = parts
            .headers
            .keys()
            .filter(|k| is_hop(k) || named.iter().any(|n| n == k.as_str()))
            .cloned()
            .collect();
        for k in drop {
            parts.headers.remove(k);
        }
        Response::from_parts(parts, body.map_err(|e| -> BoxErr { Box::new(e) }).boxed())
    }

    async fn passthrough(
        &self,
        b: &Backend,
        method: Method,
        pq: &str,
        headers: &HeaderMap,
        body: Body,
    ) -> Response<Body> {
        let req = self.build_request(b, method, pq, headers, body);
        match self.client.request(req).await {
            Ok(r) => Self::wrap_response(r),
            Err(e) => {
                warn!("primary request failed: {e}");
                text_resp(StatusCode::BAD_GATEWAY, "paper-router: primary unreachable")
            }
        }
    }

    pub async fn handle(
        self: Arc<Self>,
        req: Request<Incoming>,
    ) -> Result<Response<Body>, Infallible> {
        let (parts, body) = req.into_parts();
        let pq = parts
            .uri
            .path_and_query()
            .map(|p| p.as_str().to_string())
            .unwrap_or_else(|| "/".into());
        let sid = parts
            .headers
            .get(SESSION_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let primary = self.backends[0].clone();

        if parts.method != Method::POST {
            if parts.method == Method::DELETE {
                if let Some(s) = &sid {
                    self.forget_session(s);
                }
            }
            let body = body.map_err(|e| -> BoxErr { Box::new(e) }).boxed();
            self.metrics.call("other", "primary");
            return Ok(self
                .passthrough(&primary, parts.method.clone(), &pq, &parts.headers, body)
                .await);
        }

        let bytes = match Limited::new(body, self.cfg.max_body).collect().await {
            Ok(c) => c.to_bytes(),
            Err(e) if e.downcast_ref::<LengthLimitError>().is_some() => {
                return Ok(text_resp(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "paper-router: body too large",
                ));
            }
            Err(_) => {
                return Ok(text_resp(
                    StatusCode::BAD_REQUEST,
                    "paper-router: could not read body",
                ))
            }
        };

        Ok(match proto::parse(&bytes) {
            Parsed::ToolCall(call) if sid.is_some() => {
                self.tool_call(parts, pq, bytes, call, sid.unwrap_or_default())
                    .await
            }
            Parsed::Guarded(lock) => {
                let job = EditJob {
                    lock,
                    call: None,
                    sid: sid.unwrap_or_default(),
                };
                let active = ActiveGuard::new(&self.active);
                self.edit(parts, pq, bytes, job, Instant::now(), active)
                    .await
            }
            Parsed::Initialize => {
                let resp = self
                    .passthrough(
                        &primary,
                        Method::POST,
                        &pq,
                        &parts.headers,
                        full(bytes.clone()),
                    )
                    .await;
                if let Some(s) = resp
                    .headers()
                    .get(SESSION_HEADER)
                    .and_then(|v| v.to_str().ok())
                {
                    if let Some(p) = proto::params_of(&bytes) {
                        lock(&self.inits).insert(s.to_string(), (p, Instant::now()));
                    }
                }
                self.metrics.call("other", "primary");
                resp
            }
            _ => {
                self.metrics.call("other", "primary");
                self.passthrough(&primary, Method::POST, &pq, &parts.headers, full(bytes))
                    .await
            }
        })
    }

    fn forget_session(self: &Arc<Self>, sid: &str) {
        lock(&self.inits).remove(sid);
        for b in self.backends.iter().skip(1) {
            let slot = lock(&b.sessions).remove(sid);
            if let Some(slot) = slot {
                self.close_sessions(b, vec![slot]);
            }
        }
    }

    /// Send DELETE for sessions that were dropped, so the extra does not keep them.
    fn close_sessions(self: &Arc<Self>, b: &Arc<Backend>, slots: Vec<Arc<SessSlot>>) {
        for slot in slots {
            let app = self.clone();
            let b = b.clone();
            tokio::spawn(async move {
                let xs = slot.sid.lock().await.clone();
                if let Some(xs) = xs {
                    let mut h = HeaderMap::new();
                    if let Ok(v) = HeaderValue::from_str(&xs) {
                        h.insert(HeaderName::from_static(SESSION_HEADER), v);
                    }
                    let req = app.build_request(&b, Method::DELETE, EXTRA_PATH, &h, empty());
                    let _ =
                        tokio::time::timeout(Duration::from_secs(5), app.client.request(req)).await;
                }
            });
        }
    }

    // ---------- tool calls ----------

    async fn tool_call(
        self: Arc<Self>,
        parts: Parts,
        pq: String,
        bytes: Bytes,
        call: Call,
        sid: String,
    ) -> Response<Body> {
        let group = proto::tool_group(&call.name);
        let active = ActiveGuard::new(&self.active);
        let t0 = Instant::now();
        let all = self.cfg.mode == Mode::All;
        let settle = self.cfg.settle;
        // Edits registered after this point do not hold this call back.
        let cutoff = self.files.mark();

        match group {
            Group::Edit => {
                let lock = match &call.file_id {
                    Some(f) => Lock::file(f),
                    None => Lock::global(),
                };
                let job = EditJob {
                    lock,
                    call: Some(call),
                    sid,
                };
                self.edit(parts, pq, bytes, job, t0, active).await
            }
            Group::Read => {
                if all {
                    if let Some(f) = &call.file_id {
                        self.files
                            .gate_from(Some(f), cutoff, settle, self.cfg.gate_max)
                            .await;
                    }
                }
                let mut lg = LoadGuard::waiting(&self.backends[0], false);
                lg.start();
                self.primary_stream(&parts, &pq, bytes, group, t0, active, keep(lg))
                    .await
            }
            Group::Heavy => {
                self.heavy_call(parts, pq, bytes, call, sid, cutoff, t0, active)
                    .await
            }
        }
    }

    /// Wait in the router's queue for a free heavy slot, then run there. The wait is in
    /// this future, so a client that goes away gives its place up. A call that was sent
    /// runs in its own task and keeps the slot until the backend answers.
    #[allow(clippy::too_many_arguments)]
    async fn heavy_call(
        self: Arc<Self>,
        parts: Parts,
        pq: String,
        bytes: Bytes,
        call: Call,
        sid: String,
        cutoff: u64,
        t0: Instant,
        mut active: ActiveGuard,
    ) -> Response<Body> {
        let all = self.cfg.mode == Mode::All;
        let seq = self.queue.ticket();
        // Whether earlier edits ended in time; None while waiting for them.
        let mut gated: Option<bool> = None;
        let mut extra_failed = false;
        // The place taken again after a failure on an extra.
        let mut requeued: Option<Waiting> = None;
        let died = || {
            text_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                "paper-router: call task ended",
            )
        };
        loop {
            // The primary holds the document, so only mode all makes it wait for edits.
            let may = |gated: Option<bool>| May {
                primary: !all || gated.is_some(),
                extra: !extra_failed && gated == Some(true),
            };
            let slot: Slot = {
                let mut place = requeued
                    .take()
                    .unwrap_or_else(|| self.queue.enqueue(seq, may(gated)));
                let gate = self.files.gate_from(
                    call.file_id.as_deref(),
                    cutoff,
                    self.cfg.settle,
                    self.cfg.gate_max,
                );
                tokio::pin!(gate);
                loop {
                    tokio::select! {
                        s = &mut place.rx => match s {
                            Ok(s) => break s,
                            Err(_) => return died(),
                        },
                        ok = &mut gate, if gated.is_none() => {
                            gated = Some(ok);
                            if !ok && self.backends.iter().skip(1).any(|b| b.is_healthy()) {
                                self.metrics.failover("gate");
                            }
                            self.queue.allow(seq, may(gated));
                        }
                    }
                }
            };
            let app = self.clone();
            if slot.backend.is_primary {
                let (tx, rx) = oneshot::channel();
                tokio::spawn(async move {
                    let resp = app
                        .primary_stream(&parts, &pq, bytes, Group::Heavy, t0, active, keep(slot))
                        .await;
                    let _ = tx.send(resp);
                });
                return rx.await.unwrap_or_else(|_| died());
            }
            self.metrics.waited("heavy", t0.elapsed().as_secs_f64());
            let (tx, rx) = oneshot::channel();
            let (c, s, body) = (call.clone(), sid.clone(), bytes.clone());
            tokio::spawn(async move {
                let b = slot.backend.clone();
                match app.call_extra(&b, &s, &c, &body).await {
                    Ok(r) => {
                        app.metrics.call("heavy", &b.name);
                        // The reply body keeps the call counted until it is written.
                        let resp = with_keep(app.extra_response(r), vec![keep(active)]);
                        drop(slot);
                        let _ = tx.send(Ok(resp));
                    }
                    Err(f) => {
                        // Marked unhealthy before the slot is free, so no call follows.
                        app.extra_failed(&b, f);
                        // Queued again before the slot is free, for the primary only.
                        let only_primary = May {
                            primary: true,
                            extra: false,
                        };
                        let place = slot.requeue(seq, only_primary);
                        // A client that went away drops the place with the message.
                        let _ = tx.send(Err((active, place)));
                    }
                }
            });
            match rx.await {
                Ok(Ok(resp)) => return resp,
                Ok(Err((a, place))) => {
                    active = a;
                    requeued = Some(place);
                    extra_failed = true;
                }
                Err(_) => return died(),
            }
        }
    }

    /// Run an edit, or a body that may hold one. It is registered at once, so heavy calls
    /// that arrive later wait for it, also while it queues for its turn. The task owns the
    /// registration and the turn, so a client that goes away cannot end them early.
    async fn edit(
        self: Arc<Self>,
        parts: Parts,
        pq: String,
        bytes: Bytes,
        job: EditJob,
        t0: Instant,
        active: ActiveGuard,
    ) -> Response<Body> {
        let eg = self.files.register(&job.lock);
        let (tx, rx) = oneshot::channel();
        let app = self.clone();
        tokio::spawn(async move {
            app.edit_task(parts, pq, bytes, job, t0, active, eg, tx)
                .await
        });
        rx.await.unwrap_or_else(|_| {
            text_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                "paper-router: edit task ended",
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn edit_task(
        self: Arc<Self>,
        parts: Parts,
        pq: String,
        bytes: Bytes,
        job: EditJob,
        t0: Instant,
        active: ActiveGuard,
        eg: crate::state::EditGuard,
        tx: oneshot::Sender<Response<Body>>,
    ) {
        let all = self.cfg.mode == Mode::All;
        let turn = if all {
            match tokio::time::timeout(self.cfg.edit_wait, self.files.turn(&job.lock)).await {
                Ok(t) => Some(t),
                Err(_) => {
                    self.metrics.failover("busy");
                    let msg = "paper-router: another edit on this file is still running or is being held after a failure; nothing was sent, try again later";
                    let resp = match &job.call {
                        Some(c) => json_resp(proto::error_result(&c.id, msg)),
                        None => text_resp(StatusCode::SERVICE_UNAVAILABLE, msg),
                    };
                    let _ = tx.send(with_keep(resp, vec![keep(active)]));
                    return;
                }
            }
        } else {
            None
        };
        // Released after the settle time, also if this task panics.
        let mut hold = Hold::new(turn, if all { self.cfg.settle } else { Duration::ZERO });
        self.metrics.waited("edit", t0.elapsed().as_secs_f64());

        // Only a plain edit of a named file may leave the primary.
        let routable = all && job.lock.files.len() == 1 && !job.lock.global && job.call.is_some();
        let (b, mut lg) = if routable {
            self.pick_guard()
        } else {
            (
                self.backends[0].clone(),
                LoadGuard::waiting(&self.backends[0], false),
            )
        };
        lg.start();
        let mut used = b.name.clone();
        let mut early: Option<Response<Body>> = None;
        let mut via_primary = b.is_primary;
        let mut quarantine = false;
        if let (false, Some(call)) = (b.is_primary, &job.call) {
            match self.call_extra(&b, &job.sid, call, &bytes).await {
                Ok(r) => early = Some(self.extra_response(r)),
                Err(f) => {
                    self.extra_failed(&b, f);
                    if f.safe {
                        used = "primary".into();
                        via_primary = true;
                    } else {
                        // The edit may have run. Never repeat it, and keep the file closed
                        // for a while, because the backend may still be working.
                        quarantine = true;
                        early = Some(json_resp(proto::error_result(&call.id, "paper-router: the backend failed while running this edit; it may or may not have been applied, read the file before retrying")));
                    }
                }
            }
        }
        debug_assert!(early.is_some() || via_primary);
        self.metrics.call(Group::Edit.as_str(), &used);
        if let Some(resp) = early {
            let _ = tx.send(with_keep(resp, vec![keep(active)]));
        } else {
            self.primary_pump(&parts, &pq, bytes, tx, active).await;
        }
        drop(lg);
        if quarantine {
            warn!(
                "holding the file turn for {:?} after an unsafe failure on {}",
                self.cfg.quarantine, b.name
            );
            hold.extend(eg, self.cfg.quarantine);
        } else {
            drop(eg);
        }
    }

    fn extra_failed(self: &Arc<Self>, b: &Arc<Backend>, f: Fail) {
        if f.reason == "draining" {
            info!("backend {} is draining, call moved", b.name);
        } else {
            warn!(
                "call failed on {}: {} (safe to retry: {})",
                b.name, f.reason, f.safe
            );
        }
        self.metrics.failover(f.reason);
        self.set_health(b, false);
    }

    fn extra_response(&self, r: ExtraReply) -> Response<Body> {
        let mut resp = Response::new(full(r.body));
        *resp.status_mut() = r.status;
        if let Ok(v) = HeaderValue::from_str(&r.ctype) {
            resp.headers_mut().insert(CONTENT_TYPE, v);
        }
        resp
    }

    /// Run on the primary and stream the reply. Counters end when the body ends or is dropped.
    #[allow(clippy::too_many_arguments)]
    async fn primary_stream(
        &self,
        parts: &Parts,
        pq: &str,
        bytes: Bytes,
        group: Group,
        t0: Instant,
        active: ActiveGuard,
        load: Keep,
    ) -> Response<Body> {
        let b = self.backends[0].clone();
        self.metrics
            .waited(group.as_str(), t0.elapsed().as_secs_f64());
        self.metrics.call(group.as_str(), "primary");
        let req = self.build_request(&b, Method::POST, pq, &parts.headers, full(bytes));
        match self.client.request(req).await {
            Ok(r) => with_keep(Self::wrap_response(r), vec![load, keep(active)]),
            Err(e) => {
                warn!("primary request failed: {e}");
                text_resp(StatusCode::BAD_GATEWAY, "paper-router: primary unreachable")
            }
        }
    }

    /// Run on the primary and stream the reply, and keep reading it until the backend is
    /// done even if the client went away. The caller holds the turn until this returns.
    async fn primary_pump(
        &self,
        parts: &Parts,
        pq: &str,
        bytes: Bytes,
        tx: oneshot::Sender<Response<Body>>,
        active: ActiveGuard,
    ) {
        let b = self.backends[0].clone();
        let req = self.build_request(&b, Method::POST, pq, &parts.headers, full(bytes));
        match self.client.request(req).await {
            Ok(r) => {
                let (p, mut body) = Self::wrap_response(r).into_parts();
                let (ctx, crx) = mpsc::channel(16);
                let resp = Response::from_parts(
                    p,
                    Held {
                        inner: PumpBody(crx).boxed(),
                        _keep: vec![keep(active)],
                    }
                    .boxed(),
                );
                let _ = tx.send(resp);
                let mut open = true;
                while let Some(fr) = body.frame().await {
                    let broke = fr.is_err();
                    if open {
                        let sent = tokio::time::timeout(Duration::from_secs(5), ctx.send(fr));
                        if !matches!(sent.await, Ok(Ok(()))) {
                            open = false;
                        }
                    }
                    if broke {
                        warn!("primary reply broke off");
                        break;
                    }
                }
            }
            Err(e) => {
                warn!("primary request failed: {e}");
                let resp = text_resp(StatusCode::BAD_GATEWAY, "paper-router: primary unreachable");
                let _ = tx.send(with_keep(resp, vec![keep(active)]));
            }
        }
    }

    // ---------- extras ----------

    async fn post_extra(
        &self,
        b: &Backend,
        body: Vec<u8>,
        sid: Option<&str>,
    ) -> Result<Response<Incoming>, Fail> {
        let mut h = HeaderMap::new();
        h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        h.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        if let Some(s) = sid {
            if let Ok(v) = HeaderValue::from_str(s) {
                h.insert(HeaderName::from_static(SESSION_HEADER), v);
            }
        }
        let req = self.build_request(b, Method::POST, EXTRA_PATH, &h, full(body));
        self.client.request(req).await.map_err(|e| {
            if e.is_connect() {
                Fail {
                    safe: true,
                    reason: "connect",
                }
            } else {
                Fail {
                    safe: false,
                    reason: "io",
                }
            }
        })
    }

    fn init_params(&self, key: &str) -> Value {
        lock(&self.inits).get(key).map(|(p, _)| p.clone()).unwrap_or_else(|| {
            json!({"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"paper-router","version":"0.1"}})
        })
    }

    async fn ensure_session(&self, b: &Backend, key: &str) -> Result<String, Fail> {
        let slot = b.slot(key);
        let mut g = slot.sid.lock().await;
        if let Some(s) = &*g {
            return Ok(s.clone());
        }
        // Nothing of the client's call was sent yet, so any failure here is safe.
        let safe = |reason| Fail { safe: true, reason };
        let init = json!({"jsonrpc":"2.0","id":self.next_id(),"method":"initialize","params":self.init_params(key)});
        let resp = self
            .post_extra(b, init.to_string().into_bytes(), None)
            .await
            .map_err(|f| safe(f.reason))?;
        let status = resp.status();
        let sid = resp
            .headers()
            .get(SESSION_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let _ = resp.into_body().collect().await;
        let sid = match (status.is_success(), sid) {
            (true, Some(s)) => s,
            _ => return Err(safe("init")),
        };
        let note = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        let r = self
            .post_extra(b, note.to_string().into_bytes(), Some(&sid))
            .await
            .map_err(|f| safe(f.reason))?;
        let _ = r.into_body().collect().await;
        *g = Some(sid.clone());
        Ok(sid)
    }

    async fn drop_session(&self, b: &Backend, key: &str) {
        let slot = b.slot(key);
        *slot.sid.lock().await = None;
    }

    /// Run one tool call on an extra, with its own session and request id.
    async fn call_extra(
        &self,
        b: &Backend,
        key: &str,
        call: &Call,
        body: &[u8],
    ) -> Result<ExtraReply, Fail> {
        match tokio::time::timeout(
            self.cfg.extra_timeout,
            self.call_extra_inner(b, key, call, body),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => Err(Fail {
                safe: false,
                reason: "timeout",
            }),
        }
    }

    async fn call_extra_inner(
        &self,
        b: &Backend,
        key: &str,
        call: &Call,
        body: &[u8],
    ) -> Result<ExtraReply, Fail> {
        let mut msg: Value = serde_json::from_slice(body).map_err(|_| Fail {
            safe: true,
            reason: "body",
        })?;
        for attempt in 0..2 {
            let sid = self.ensure_session(b, key).await?;
            let my_id = self.next_id();
            msg["id"] = json!(my_id);
            let resp = self
                .post_extra(b, msg.to_string().into_bytes(), Some(&sid))
                .await?;
            let status = resp.status();
            let draining = resp
                .headers()
                .get("x-paper-guard")
                .is_some_and(|v| v == "draining");
            if draining {
                return Err(Fail {
                    safe: true,
                    reason: "draining",
                });
            }
            if matches!(status.as_u16(), 400 | 404) {
                let _ = resp.into_body().collect().await;
                self.drop_session(b, key).await;
                if attempt == 0 {
                    continue;
                }
                return Err(Fail {
                    safe: true,
                    reason: "session",
                });
            }
            if matches!(status.as_u16(), 401 | 403) {
                return Err(Fail {
                    safe: true,
                    reason: "auth",
                });
            }
            if status.is_server_error() {
                return Err(Fail {
                    safe: false,
                    reason: "5xx",
                });
            }
            let ctype = resp
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/json")
                .to_string();
            let raw = resp
                .into_body()
                .collect()
                .await
                .map_err(|_| Fail {
                    safe: false,
                    reason: "io",
                })?
                .to_bytes();
            let sse = proto::is_sse(&ctype);
            if let Some(v) = proto::find_response(&raw, sse) {
                if proto::is_error_result(&v) && proto::dead_text(&raw) {
                    return Err(Fail {
                        safe: false,
                        reason: "dead",
                    });
                }
            }
            let out = proto::rewrite_id(&raw, sse, &json!(my_id), &call.id);
            return Ok(ExtraReply {
                status,
                ctype,
                body: out,
            });
        }
        Err(Fail {
            safe: true,
            reason: "session",
        })
    }

    /// Cheap real Paper call: list_resources.
    async fn probe(&self, b: &Backend) -> bool {
        let call = Call {
            id: json!(0),
            name: "list_resources".into(),
            file_id: None,
        };
        let body = json!({"jsonrpc":"2.0","id":0,"method":"tools/call","params":{"name":"list_resources","arguments":{}}});
        let r = tokio::time::timeout(
            Duration::from_secs(10),
            self.call_extra_inner(b, "__probe__", &call, body.to_string().as_bytes()),
        )
        .await;
        match r {
            Ok(Ok(rep)) if rep.status.is_success() => {
                proto::find_response(&rep.body, proto::is_sse(&rep.ctype))
                    .is_some_and(|v| !proto::is_error_result(&v))
            }
            _ => false,
        }
    }
}
