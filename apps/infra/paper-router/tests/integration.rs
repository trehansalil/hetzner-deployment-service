//! Integration tests with fake MCP backends.
use std::collections::HashSet;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use paper_router::{App, Config, Mode};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

type RBody = BoxBody<Bytes, Infallible>;

struct ChanBody(mpsc::Receiver<Bytes>);

impl hyper::body::Body for ChanBody {
    type Data = Bytes;
    type Error = Infallible;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        self.0.poll_recv(cx).map(|o| o.map(|b| Ok(Frame::data(b))))
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Behave {
    Ok,
    Err500,
    Hang,
    Dead,
    MultiLine,
}

#[derive(Clone, Debug)]
struct Rec {
    verb: String,
    sid: Option<String>,
    body: Value,
    has_token: bool,
    at: Instant,
    done: Option<Instant>,
}

struct Fake {
    addr: std::net::SocketAddr,
    log: Arc<Mutex<Vec<Rec>>>,
    behave: Arc<Mutex<Behave>>,
    /// milliseconds of delay per tool name
    delay: Arc<Mutex<Vec<(String, u64)>>>,
    valid: Arc<Mutex<HashSet<String>>>,
    forget_next: Arc<AtomicUsize>,
    stop: watch::Sender<bool>,
}

impl Fake {
    async fn start(label: &'static str) -> Fake {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        Fake::start_on(l, label).await
    }

    async fn start_on(l: TcpListener, label: &'static str) -> Fake {
        let addr = l.local_addr().unwrap();
        let f = Fake {
            addr,
            log: Default::default(),
            behave: Arc::new(Mutex::new(Behave::Ok)),
            delay: Default::default(),
            valid: Default::default(),
            forget_next: Arc::new(AtomicUsize::new(0)),
            stop: watch::channel(false).0,
        };
        let (log, behave, delay, valid, forget) = (
            f.log.clone(),
            f.behave.clone(),
            f.delay.clone(),
            f.valid.clone(),
            f.forget_next.clone(),
        );
        let n = Arc::new(AtomicUsize::new(0));
        let mut stop = f.stop.subscribe();
        tokio::spawn(async move {
            loop {
                let (s, _) =
                    tokio::select! { a = l.accept() => a.unwrap(), _ = stop.changed() => return };
                let (log, behave, delay, valid, forget, n) = (
                    log.clone(),
                    behave.clone(),
                    delay.clone(),
                    valid.clone(),
                    forget.clone(),
                    n.clone(),
                );
                let mut stop2 = stop.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |req| {
                        handle(
                            req,
                            label,
                            log.clone(),
                            behave.clone(),
                            delay.clone(),
                            valid.clone(),
                            forget.clone(),
                            n.clone(),
                        )
                    });
                    let conn = http1::Builder::new().serve_connection(TokioIo::new(s), svc);
                    tokio::select! { _ = conn => {}, _ = stop2.changed() => {} }
                });
            }
        });
        f
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn calls(&self, tool: &str) -> Vec<Rec> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.body["method"] == "tools/call" && r.body["params"]["name"] == tool)
            .cloned()
            .collect()
    }

    fn count_verb(&self, v: &str) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.verb == v)
            .count()
    }

    fn batches(&self) -> Vec<Rec> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.body.is_array())
            .cloned()
            .collect()
    }

    fn count_method(&self, m: &str) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.body["method"] == m)
            .count()
    }

    fn set_delay(&self, tool: &str, ms: u64) {
        self.delay.lock().unwrap().push((tool.into(), ms));
    }

    fn stop(&self) {
        let _ = self.stop.send(true);
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle(
    req: Request<Incoming>,
    label: &'static str,
    log: Arc<Mutex<Vec<Rec>>>,
    behave: Arc<Mutex<Behave>>,
    delay: Arc<Mutex<Vec<(String, u64)>>>,
    valid: Arc<Mutex<HashSet<String>>>,
    forget: Arc<AtomicUsize>,
    n: Arc<AtomicUsize>,
) -> Result<Response<RBody>, Infallible> {
    let (parts, body) = req.into_parts();
    let bytes = body
        .collect()
        .await
        .map(|c| c.to_bytes())
        .unwrap_or_default();
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let sid = parts
        .headers
        .get("mcp-session-id")
        .and_then(|h| h.to_str().ok())
        .map(String::from);
    let has_token = parts.headers.contains_key("x-paper-router-token");
    let idx = {
        let mut l = log.lock().unwrap();
        l.push(Rec {
            verb: parts.method.to_string(),
            sid: sid.clone(),
            body: v.clone(),
            has_token,
            at: Instant::now(),
            done: None,
        });
        l.len() - 1
    };
    let finish = |log: &Arc<Mutex<Vec<Rec>>>| log.lock().unwrap()[idx].done = Some(Instant::now());
    let ok = |b: Vec<u8>, ct: &str| {
        Response::builder()
            .header("content-type", ct)
            .body(Full::new(Bytes::from(b)).boxed())
            .unwrap()
    };
    if parts.method == Method::GET {
        let (tx, rx) = mpsc::channel(4);
        tokio::spawn(async move {
            let _ = tx.send(Bytes::from_static(b"data: one\n\n")).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            let _ = tx.send(Bytes::from_static(b"data: two\n\n")).await;
        });
        return Ok(Response::builder()
            .header("content-type", "text/event-stream")
            .body(ChanBody(rx).boxed())
            .unwrap());
    }
    if parts.method == Method::DELETE {
        return Ok(ok(vec![], "text/plain"));
    }
    if let Some(items) = v.as_array() {
        let ms = items
            .iter()
            .filter_map(|m| m["params"]["name"].as_str())
            .filter_map(|n| {
                delay
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(t, _)| t == n)
                    .map(|(_, m)| *m)
            })
            .max()
            .unwrap_or(0);
        tokio::time::sleep(Duration::from_millis(ms)).await;
        finish(&log);
        let out: Vec<Value> = items
            .iter()
            .map(|m| json!({"jsonrpc":"2.0","id":m["id"],"result":{"content":[{"type":"text","text":"ok:batch"}]}}))
            .collect();
        return Ok(ok(
            Value::Array(out).to_string().into_bytes(),
            "application/json",
        ));
    }
    match v["method"].as_str() {
        Some("initialize") => {
            let s = format!("{label}-{}", n.fetch_add(1, Ordering::SeqCst));
            valid.lock().unwrap().insert(s.clone());
            let out = json!({"jsonrpc":"2.0","id":v["id"],"result":{"protocolVersion":"2025-03-26","serverInfo":{"name":label}}});
            let mut r = ok(out.to_string().into_bytes(), "application/json");
            r.headers_mut().insert("mcp-session-id", s.parse().unwrap());
            Ok(r)
        }
        Some("tools/call") => {
            let name = v["params"]["name"].as_str().unwrap_or("").to_string();
            if forget.load(Ordering::SeqCst) > 0 {
                forget.fetch_sub(1, Ordering::SeqCst);
                valid.lock().unwrap().clear();
            }
            if !sid
                .as_ref()
                .is_some_and(|s| valid.lock().unwrap().contains(s))
            {
                finish(&log);
                return Ok(Response::builder()
                    .status(404)
                    .body(Full::new(Bytes::from("no session")).boxed())
                    .unwrap());
            }
            let ms = delay
                .lock()
                .unwrap()
                .iter()
                .find(|(t, _)| *t == name)
                .map(|(_, m)| *m)
                .unwrap_or(0);
            if ms > 0 {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
            let b = *behave.lock().unwrap();
            finish(&log);
            match b {
                Behave::Err500 => {
                    return Ok(Response::builder()
                        .status(500)
                        .body(Full::new(Bytes::from("boom")).boxed())
                        .unwrap())
                }
                Behave::Hang => {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
                Behave::Dead => {
                    let out = json!({"jsonrpc":"2.0","id":v["id"],"result":{"isError":true,"content":[{"type":"text","text":"Could not find Paper window"}]}});
                    return Ok(ok(
                        format!("event: message\ndata: {out}\n\n").into_bytes(),
                        "text/event-stream",
                    ));
                }
                Behave::MultiLine => {
                    let out = json!({"jsonrpc":"2.0","id":v["id"],"result":{"content":[{"type":"text","text":format!("ok:{name}:{label}")}]}});
                    let pretty = serde_json::to_string_pretty(&out).unwrap();
                    let mut body = String::from("event: message\n");
                    for l in pretty.lines() {
                        body.push_str(&format!("data: {l}\n"));
                    }
                    body.push('\n');
                    return Ok(ok(body.into_bytes(), "text/event-stream"));
                }
                Behave::Ok => {}
            }
            let out = json!({"jsonrpc":"2.0","id":v["id"],"result":{"content":[{"type":"text","text":format!("ok:{name}:{label}")}]}});
            Ok(ok(
                format!("event: message\ndata: {out}\n\n").into_bytes(),
                "text/event-stream",
            ))
        }
        _ => {
            let mut r = ok(vec![], "text/plain");
            *r.status_mut() = hyper::StatusCode::ACCEPTED;
            Ok(r)
        }
    }
}

type C = Client<HttpConnector, Full<Bytes>>;

fn client() -> C {
    Client::builder(TokioExecutor::new()).build(HttpConnector::new())
}

struct Router {
    addr: std::net::SocketAddr,
    app: Arc<App>,
    client: C,
    shutdown: Option<oneshot::Sender<()>>,
    done: Option<tokio::task::JoinHandle<()>>,
    next: AtomicUsize,
}

impl Router {
    async fn start(
        primary: &Fake,
        extras: &[&Fake],
        mode: Mode,
        tweak: impl FnOnce(&mut Config),
    ) -> Router {
        let urls: Vec<String> = extras.iter().map(|f| f.url()).collect();
        let mut cfg = Config::for_test(&primary.url(), &urls, mode);
        cfg.probe_every = Duration::from_secs(600);
        tweak(&mut cfg);
        let app = App::new(cfg);
        app.spawn_background();
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let (tx, rx) = oneshot::channel::<()>();
        let a2 = app.clone();
        let done = tokio::spawn(async move {
            a2.run(l, async {
                let _ = rx.await;
            })
            .await
        });
        let r = Router {
            addr,
            app,
            client: client(),
            shutdown: Some(tx),
            done: Some(done),
            next: AtomicUsize::new(1000),
        };
        for _ in 0..100 {
            if r.app.backends.iter().all(|b| b.is_healthy()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        r
    }

    async fn post(&self, sid: Option<&str>, body: Value) -> (u16, Bytes) {
        let mut b = Request::builder()
            .method("POST")
            .uri(format!("http://{}/mcp", self.addr))
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        if let Some(s) = sid {
            b = b.header("mcp-session-id", s);
        }
        let resp = self
            .client
            .request(b.body(Full::new(Bytes::from(body.to_string()))).unwrap())
            .await
            .unwrap();
        let st = resp.status().as_u16();
        (st, resp.into_body().collect().await.unwrap().to_bytes())
    }

    async fn post_raw(&self, sid: &str, body: String) -> (u16, String) {
        let req = Request::builder()
            .method("POST")
            .uri(format!("http://{}/mcp", self.addr))
            .header("content-type", "application/json")
            .header("mcp-session-id", sid)
            .body(Full::new(Bytes::from(body)))
            .unwrap();
        let resp = self.client.request(req).await.unwrap();
        let st = resp.status().as_u16();
        let b = resp.into_body().collect().await.unwrap().to_bytes();
        (st, String::from_utf8_lossy(&b).to_string())
    }

    /// Call with a client id written exactly as given (for example a string or a huge number).
    async fn call_id(&self, sid: &str, tool: &str, id: &str) -> String {
        let body = format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"{tool}","arguments":{{"fileId":"F"}}}}}}"#
        );
        let (st, text) = self.post_raw(sid, body).await;
        assert_eq!(st, 200, "{text}");
        text
    }

    async fn init(&self) -> String {
        let b = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"1"}}});
        let req = Request::builder()
            .method("POST")
            .uri(format!("http://{}/mcp", self.addr))
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(b.to_string())))
            .unwrap();
        let resp = self.client.request(req).await.unwrap();
        let sid = resp.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_string();
        let _ = resp.into_body().collect().await;
        self.post(
            Some(&sid),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await;
        sid
    }

    async fn call(&self, sid: &str, tool: &str, args: Value) -> Value {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (st, body) = self
            .post(Some(sid), json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":tool,"arguments":args}}))
            .await;
        assert_eq!(st, 200, "{}", String::from_utf8_lossy(&body));
        let text = String::from_utf8_lossy(&body).to_string();
        let js = text
            .lines()
            .find_map(|l| l.strip_prefix("data:"))
            .map(str::trim)
            .unwrap_or(text.trim());
        let v: Value = serde_json::from_str(js).unwrap_or_else(|_| panic!("bad reply: {text}"));
        assert_eq!(v["id"], json!(id), "id not restored: {text}");
        v
    }
}

fn reply_text(v: &Value) -> String {
    v["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .to_string()
}

#[tokio::test]
async fn transparent_without_extras_and_streams() {
    let p = Fake::start("primary").await;
    let r = Router::start(&p, &[], Mode::HeavyOnly, |_| {}).await;
    let sid = r.init().await;
    assert!(sid.starts_with("primary-"));
    for tool in ["list_resources", "write_jsx", "get_screenshot", "export"] {
        let v = r.call(&sid, tool, json!({"fileId":"F"})).await;
        assert_eq!(reply_text(&v), format!("ok:{tool}:primary"));
    }
    // the client's session id reached the primary unchanged, no token leaked
    let calls = p.calls("export");
    assert_eq!(calls[0].sid.as_deref(), Some(sid.as_str()));
    assert!(!calls[0].has_token);
    // GET stream: the first chunk must arrive before the second is produced
    let req = Request::builder()
        .method("GET")
        .uri(format!("http://{}/mcp", r.addr))
        .header("mcp-session-id", &sid)
        .body(Full::new(Bytes::new()))
        .unwrap();
    let t = Instant::now();
    let resp = r.client.request(req).await.unwrap();
    let mut body = resp.into_body();
    let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(&first[..], b"data: one\n\n");
    assert!(
        t.elapsed() < Duration::from_millis(300),
        "stream was buffered: {:?}",
        t.elapsed()
    );
    let second = body.frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(&second[..], b"data: two\n\n");
    // DELETE passes through
    let req = Request::builder()
        .method("DELETE")
        .uri(format!("http://{}/mcp", r.addr))
        .header("mcp-session-id", &sid)
        .body(Full::new(Bytes::new()))
        .unwrap();
    assert_eq!(r.client.request(req).await.unwrap().status(), 200);
}

#[tokio::test]
async fn heavy_goes_to_extra_when_primary_busy() {
    let p = Fake::start("primary").await;
    let e = Fake::start("extra").await;
    p.set_delay("get_screenshot", 400);
    let r = Router::start(&p, &[&e], Mode::HeavyOnly, |_| {}).await;
    let sid = r.init().await;
    let (a, b) = tokio::join!(
        r.call(&sid, "get_screenshot", json!({"fileId":"F"})),
        async {
            tokio::time::sleep(Duration::from_millis(60)).await;
            r.call(&sid, "get_screenshot", json!({"fileId":"F"})).await
        }
    );
    let mut who = [reply_text(&a), reply_text(&b)];
    who.sort();
    assert_eq!(
        who,
        ["ok:get_screenshot:extra", "ok:get_screenshot:primary"]
    );
    let ec = e.calls("get_screenshot");
    assert_eq!(ec.len(), 1);
    assert!(ec[0].has_token, "extras must get the token");
    assert_ne!(
        ec[0].sid.as_deref(),
        Some(sid.as_str()),
        "extra uses its own session"
    );
    assert_ne!(ec[0].body["id"], json!(1000));
    // a batch never leaves the primary
    let (st, _) = r
        .post(Some(&sid), json!([{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"export","arguments":{"fileId":"F"}}}]))
        .await;
    assert_eq!(st, 200); // the fake answers batches with an array
    assert_eq!(e.calls("export").len(), 0);
    let batches = p
        .log
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.body.is_array())
        .count();
    assert_eq!(batches, 1);
    assert!(e.log.lock().unwrap().iter().all(|r| !r.body.is_array()));
}

#[tokio::test]
async fn edits_and_reads_stay_on_primary_in_heavy_only() {
    let p = Fake::start("primary").await;
    let e = Fake::start("extra").await;
    p.set_delay("get_screenshot", 300);
    let r = Router::start(&p, &[&e], Mode::HeavyOnly, |_| {}).await;
    let sid = r.init().await;
    let shot = r.call(&sid, "get_screenshot", json!({"fileId":"F"}));
    let others = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        for i in 0..6 {
            let t = if i % 2 == 0 {
                "write_jsx"
            } else {
                "get_node_info"
            };
            r.call(&sid, t, json!({"fileId":"F"})).await;
        }
    };
    tokio::join!(shot, others);
    assert_eq!(e.calls("write_jsx").len(), 0);
    assert_eq!(e.calls("get_node_info").len(), 0);
    assert_eq!(p.calls("write_jsx").len(), 3);
}

#[tokio::test]
async fn extra_404_reinitializes_once() {
    let p = Fake::start("primary").await;
    let e = Fake::start("extra").await;
    p.set_delay("get_screenshot", 300);
    let r = Router::start(&p, &[&e], Mode::HeavyOnly, |_| {}).await;
    let sid = r.init().await;
    e.forget_next.store(1, Ordering::SeqCst);
    let inits_before = e.count_method("initialize");
    let (a, b) = tokio::join!(
        r.call(&sid, "get_screenshot", json!({"fileId":"F"})),
        async {
            tokio::time::sleep(Duration::from_millis(60)).await;
            r.call(&sid, "get_screenshot", json!({"fileId":"F"})).await
        }
    );
    let mut who = [reply_text(&a), reply_text(&b)];
    who.sort();
    assert_eq!(
        who,
        ["ok:get_screenshot:extra", "ok:get_screenshot:primary"]
    );
    // one to create the client's session on the extra, one after the 404
    assert_eq!(
        e.count_method("initialize"),
        inits_before + 2,
        "exactly one re-initialize"
    );
    assert!(r.app.backends[1].is_healthy());
}

#[tokio::test]
async fn extra_5xx_falls_back_to_primary() {
    let p = Fake::start("primary").await;
    let e = Fake::start("extra").await;
    p.set_delay("get_screenshot", 300);
    let r = Router::start(&p, &[&e], Mode::HeavyOnly, |_| {}).await;
    let sid = r.init().await;
    *e.behave.lock().unwrap() = Behave::Err500;
    let (a, b) = tokio::join!(
        r.call(&sid, "get_screenshot", json!({"fileId":"F"})),
        async {
            tokio::time::sleep(Duration::from_millis(60)).await;
            r.call(&sid, "get_screenshot", json!({"fileId":"F"})).await
        }
    );
    assert_eq!(reply_text(&a), "ok:get_screenshot:primary");
    assert_eq!(reply_text(&b), "ok:get_screenshot:primary");
    assert!(!r.app.backends[1].is_healthy());
    assert!(r.app.metrics.failover_total() >= 1);
}

#[tokio::test]
async fn extra_dead_paper_text_falls_back() {
    let p = Fake::start("primary").await;
    let e = Fake::start("extra").await;
    p.set_delay("export", 300);
    let r = Router::start(&p, &[&e], Mode::HeavyOnly, |_| {}).await;
    let sid = r.init().await;
    *e.behave.lock().unwrap() = Behave::Dead;
    let (a, b) = tokio::join!(r.call(&sid, "export", json!({"fileId":"F"})), async {
        tokio::time::sleep(Duration::from_millis(60)).await;
        r.call(&sid, "export", json!({"fileId":"F"})).await
    });
    assert_eq!(reply_text(&a), "ok:export:primary");
    assert_eq!(reply_text(&b), "ok:export:primary");
    assert!(!r.app.backends[1].is_healthy());
}

#[tokio::test]
async fn extra_timeout_falls_back() {
    let p = Fake::start("primary").await;
    let e = Fake::start("extra").await;
    p.set_delay("get_screenshot", 1500);
    let r = Router::start(&p, &[&e], Mode::HeavyOnly, |c| {
        c.extra_timeout = Duration::from_millis(500)
    })
    .await;
    let sid = r.init().await;
    *e.behave.lock().unwrap() = Behave::Hang;
    let t = Instant::now();
    let (_a, b) = tokio::join!(
        r.call(&sid, "get_screenshot", json!({"fileId":"F"})),
        async {
            tokio::time::sleep(Duration::from_millis(60)).await;
            r.call(&sid, "get_screenshot", json!({"fileId":"F"})).await
        }
    );
    assert_eq!(reply_text(&b), "ok:get_screenshot:primary");
    assert!(t.elapsed() >= Duration::from_millis(500));
    assert!(!r.app.backends[1].is_healthy());
}

#[tokio::test]
async fn edit_is_not_repeated_after_unsafe_failure_in_mode_all() {
    let p = Fake::start("primary").await;
    let e = Fake::start("extra").await;
    p.set_delay("get_node_info", 600);
    let r = Router::start(&p, &[&e], Mode::All, |_| {}).await;
    let sid = r.init().await;
    *e.behave.lock().unwrap() = Behave::Err500;
    // a slow read keeps the primary busy so the edit picks the extra
    let (_, edit) = tokio::join!(
        r.call(&sid, "get_node_info", json!({"fileId":"F"})),
        async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            r.call(&sid, "write_jsx", json!({"fileId":"F"})).await
        }
    );
    assert_eq!(edit["result"]["isError"], json!(true), "{edit}");
    assert_eq!(e.calls("write_jsx").len(), 1);
    assert_eq!(
        p.calls("write_jsx").len(),
        0,
        "the edit must not be repeated on the primary"
    );
}

#[tokio::test]
async fn edit_retried_on_primary_when_extra_refuses_connection() {
    let p = Fake::start("primary").await;
    let e = Fake::start("extra").await;
    p.set_delay("get_node_info", 600);
    let r = Router::start(&p, &[&e], Mode::All, |_| {}).await;
    let sid = r.init().await;
    e.stop();
    tokio::time::sleep(Duration::from_millis(100)).await;
    // the extra is gone but still marked healthy; a new client session has no pooled connection
    let sid2 = r.init().await;
    let (_, edit) = tokio::join!(
        r.call(&sid, "get_node_info", json!({"fileId":"F"})),
        async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            r.call(&sid2, "write_jsx", json!({"fileId":"F"})).await
        }
    );
    assert_eq!(reply_text(&edit), "ok:write_jsx:primary", "{edit}");
    assert_eq!(p.calls("write_jsx").len(), 1);
}

#[tokio::test]
async fn client_drop_during_edit_keeps_the_file_turn() {
    let p = Fake::start("primary").await;
    p.set_delay("write_jsx", 500);
    let r = Router::start(&p, &[], Mode::HeavyOnly, |_| {}).await;
    let sid = r.init().await;
    let t = Instant::now();
    // the client gives up after 100 ms
    let _ = tokio::time::timeout(
        Duration::from_millis(100),
        r.call(&sid, "write_jsx", json!({"fileId":"F"})),
    )
    .await;
    assert!(t.elapsed() < Duration::from_millis(300));
    let ok = r
        .app
        .files
        .gate("F", Duration::from_millis(100), Duration::from_secs(3))
        .await;
    assert!(ok);
    assert!(
        t.elapsed() >= Duration::from_millis(590),
        "gate opened too early: {:?}",
        t.elapsed()
    );
    assert_eq!(p.calls("write_jsx").len(), 1);
}

#[tokio::test]
async fn heavy_on_extra_waits_for_running_edit_and_settle() {
    let p = Fake::start("primary").await;
    let e = Fake::start("extra").await;
    p.set_delay("get_screenshot", 1200);
    p.set_delay("write_jsx", 400);
    let r = Router::start(&p, &[&e], Mode::HeavyOnly, |_| {}).await;
    let sid = r.init().await;
    let (_a, _edit, b) = tokio::join!(
        r.call(&sid, "get_screenshot", json!({"fileId":"OTHER"})), // keeps the primary busy
        async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            r.call(&sid, "write_jsx", json!({"fileId":"F"})).await
        },
        async {
            tokio::time::sleep(Duration::from_millis(120)).await;
            r.call(&sid, "get_screenshot", json!({"fileId":"F"})).await
        }
    );
    assert_eq!(reply_text(&b), "ok:get_screenshot:extra");
    let edit_done = p.calls("write_jsx")[0].done.unwrap();
    let heavy_at = e.calls("get_screenshot")[0].at;
    assert!(
        heavy_at >= edit_done + Duration::from_millis(90),
        "heavy reached the extra {:?} after the edit ended",
        heavy_at.checked_duration_since(edit_done)
    );
}

#[tokio::test]
async fn shutdown_lets_running_calls_finish() {
    let p = Fake::start("primary").await;
    p.set_delay("write_jsx", 600);
    let mut r = Router::start(&p, &[], Mode::HeavyOnly, |_| {}).await;
    let sid = r.init().await;
    let t = Instant::now();
    let tx = r.shutdown.take().unwrap();
    let done = r.done.take().unwrap();
    let (v, _) = tokio::join!(r.call(&sid, "write_jsx", json!({"fileId":"F"})), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = tx.send(());
        done.await.unwrap();
        assert!(
            t.elapsed() >= Duration::from_millis(550),
            "stopped before the call ended"
        );
    });
    assert_eq!(reply_text(&v), "ok:write_jsx:primary");
}

#[tokio::test]
async fn absent_extra_is_quiet_and_unhealthy() {
    let p = Fake::start("primary").await;
    // an address nobody listens on
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead = format!("http://{}", l.local_addr().unwrap());
    drop(l);
    let mut cfg = Config::for_test(&p.url(), &[dead], Mode::HeavyOnly);
    cfg.probe_every = Duration::from_millis(50);
    let app = App::new(cfg);
    app.spawn_background();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!app.backends[1].is_healthy());
    assert!(app.backends[0].is_healthy());
    // probe failures are not failovers
    assert_eq!(app.metrics.failover_total(), 0);
}

/// Two calls at once, the second after `gap` ms.
async fn pair(
    r: &Router,
    sid: &str,
    a: (&str, Value),
    b: (&str, Value),
    gap: u64,
) -> (Value, Value) {
    tokio::join!(r.call(sid, a.0, a.1), async {
        tokio::time::sleep(Duration::from_millis(gap)).await;
        r.call(sid, b.0, b.1).await
    })
}

#[tokio::test]
async fn two_edits_on_one_file_do_not_overlap_in_mode_all() {
    let p = Fake::start("primary").await;
    let e = Fake::start("extra").await;
    p.set_delay("write_jsx", 300);
    e.set_delay("write_jsx", 300);
    let r = Router::start(&p, &[&e], Mode::All, |_| {}).await;
    let sid = r.init().await;
    pair(
        &r,
        &sid,
        ("write_jsx", json!({"fileId":"F"})),
        ("write_jsx", json!({"fileId":"F"})),
        30,
    )
    .await;
    let mut all = p.calls("write_jsx");
    all.extend(e.calls("write_jsx"));
    all.sort_by_key(|c| c.at);
    assert_eq!(all.len(), 2);
    assert!(all[1].at >= all[0].done.unwrap(), "edits overlapped");
}

#[tokio::test]
async fn turn_is_held_after_an_extra_times_out() {
    let p = Fake::start("primary").await;
    let e = Fake::start("extra").await;
    p.set_delay("get_node_info", 600);
    let r = Router::start(&p, &[&e], Mode::All, |c| {
        c.extra_timeout = Duration::from_millis(300);
        c.quarantine = Duration::from_millis(800);
    })
    .await;
    let sid = r.init().await;
    *e.behave.lock().unwrap() = Behave::Hang;
    let (_, (a, b)) = (
        (),
        tokio::join!(
            r.call(&sid, "get_node_info", json!({"fileId":"F"})),
            async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let a = r.call(&sid, "write_jsx", json!({"fileId":"F"}));
                let b = async {
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    r.call(&sid, "write_jsx", json!({"fileId":"F"})).await
                };
                tokio::join!(a, b)
            }
        )
        .1,
    );
    assert_eq!(a["result"]["isError"], json!(true), "{a}");
    assert_eq!(reply_text(&b), "ok:write_jsx:primary", "{b}");
    let ea = e.calls("write_jsx");
    assert_eq!(ea.len(), 1, "the edit must be sent once");
    let pb = p.calls("write_jsx");
    assert_eq!(pb.len(), 1);
    assert!(
        pb[0].at >= ea[0].at + Duration::from_millis(1050),
        "turn was released early: {:?}",
        pb[0].at.checked_duration_since(ea[0].at)
    );
    assert!(!r.app.backends[1].is_healthy());
}

#[tokio::test]
async fn waiting_edit_gets_a_clear_error_after_a_bounded_wait() {
    let p = Fake::start("primary").await;
    p.set_delay("write_jsx", 800);
    let r = Router::start(&p, &[], Mode::All, |c| {
        c.edit_wait = Duration::from_millis(200)
    })
    .await;
    let sid = r.init().await;
    let (_, b) = pair(
        &r,
        &sid,
        ("write_jsx", json!({"fileId":"F"})),
        ("write_jsx", json!({"fileId":"F"})),
        50,
    )
    .await;
    assert_eq!(b["result"]["isError"], json!(true), "{b}");
    assert_eq!(p.calls("write_jsx").len(), 1);
}

#[tokio::test]
async fn a_batch_with_an_edit_takes_the_file_turn() {
    let p = Fake::start("primary").await;
    p.set_delay("write_jsx", 400);
    let r = Router::start(&p, &[], Mode::All, |_| {}).await;
    let sid = r.init().await;
    let batch = json!([
        {"jsonrpc":"2.0","id":7001,"method":"tools/call","params":{"name":"write_jsx","arguments":{"fileId":"F"}}},
        {"jsonrpc":"2.0","id":7002,"method":"tools/call","params":{"name":"get_node_info","arguments":{"fileId":"F"}}}
    ]);
    let (_, single) = tokio::join!(r.post(Some(&sid), batch), async {
        tokio::time::sleep(Duration::from_millis(60)).await;
        r.call(&sid, "write_jsx", json!({"fileId":"F"})).await
    });
    assert_eq!(reply_text(&single), "ok:write_jsx:primary");
    let b = p.batches();
    assert_eq!(b.len(), 1);
    assert!(
        p.calls("write_jsx")[0].at >= b[0].done.unwrap(),
        "edit ran inside the batch"
    );
}

#[tokio::test]
async fn an_edit_without_a_file_excludes_every_other_edit() {
    for first_is_global in [true, false] {
        let p = Fake::start("primary").await;
        p.set_delay("write_jsx", 400);
        p.set_delay("set_text_content", 400);
        let r = Router::start(&p, &[], Mode::All, |_| {}).await;
        let sid = r.init().await;
        let named = ("write_jsx", json!({"fileId":"F"}));
        let global = ("set_text_content", json!({}));
        if first_is_global {
            pair(&r, &sid, global, named, 60).await;
        } else {
            pair(&r, &sid, named, global, 60).await;
        }
        let mut all = p.calls("write_jsx");
        all.extend(p.calls("set_text_content"));
        all.sort_by_key(|c| c.at);
        assert_eq!(all.len(), 2);
        assert!(
            all[1].at >= all[0].done.unwrap(),
            "edits overlapped (global first: {first_is_global})"
        );
    }
}

#[tokio::test]
async fn client_ids_come_back_exactly() {
    let p = Fake::start("primary").await;
    let e = Fake::start("extra").await;
    p.set_delay("get_screenshot", 1500);
    let r = Router::start(&p, &[&e], Mode::HeavyOnly, |_| {}).await;
    let sid = r.init().await;
    // the first heavy call keeps the primary busy, so the next ones go to the extra
    let hold = r.call(&sid, "get_screenshot", json!({"fileId":"F"}));
    let checks = async {
        tokio::time::sleep(Duration::from_millis(80)).await;
        let t = r.call_id(&sid, "get_screenshot", "\"abc-1\"").await;
        assert!(t.contains("\"id\":\"abc-1\""), "{t}");
        let t = r
            .call_id(&sid, "get_screenshot", "123456789012345678901234567890")
            .await;
        assert!(t.contains("123456789012345678901234567890"), "{t}");
        *e.behave.lock().unwrap() = Behave::MultiLine;
        let t = r
            .call_id(&sid, "get_screenshot", "123456789012345678901234567891")
            .await;
        assert!(t.contains("123456789012345678901234567891"), "{t}");
        assert!(t.contains("ok:get_screenshot:extra"), "{t}");
    };
    tokio::join!(hold, checks);
    assert!(e.calls("get_screenshot").len() >= 3);
}

#[tokio::test]
async fn a_32_mb_chunked_body_passes() {
    let p = Fake::start("primary").await;
    let r = Router::start(&p, &[], Mode::HeavyOnly, |_| {}).await;
    let sid = r.init().await;
    let (tx, rx) = mpsc::channel::<Bytes>(4);
    let feeder = tokio::spawn(async move {
        let _ = tx.send(Bytes::from_static(br#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"list_resources","arguments":{"pad":""#)).await;
        let chunk = Bytes::from(vec![b'a'; 1 << 20]);
        for _ in 0..32 {
            let _ = tx.send(chunk.clone()).await;
        }
        let _ = tx.send(Bytes::from_static(br#""}}}"#)).await;
    });
    let c: Client<HttpConnector, RBody> =
        Client::builder(TokioExecutor::new()).build(HttpConnector::new());
    let body: RBody = ChanBody(rx).boxed();
    let req = Request::builder()
        .method("POST")
        .uri(format!("http://{}/mcp", r.addr))
        .header("content-type", "application/json")
        .header("mcp-session-id", &sid)
        .body(body)
        .unwrap();
    let resp = c.request(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    let text =
        String::from_utf8_lossy(&resp.into_body().collect().await.unwrap().to_bytes()).to_string();
    assert!(
        text.contains("ok:list_resources:primary"),
        "{}",
        &text[..text.len().min(200)]
    );
    feeder.await.unwrap();
}

#[tokio::test]
async fn dropped_extra_sessions_are_closed() {
    let p = Fake::start("primary").await;
    let e = Fake::start("extra").await;
    p.set_delay("get_screenshot", 600);
    let r = Router::start(&p, &[&e], Mode::HeavyOnly, |_| {}).await;
    let sid = r.init().await;
    *e.behave.lock().unwrap() = Behave::Err500;
    let _ = pair(
        &r,
        &sid,
        ("get_screenshot", json!({"fileId":"F"})),
        ("get_screenshot", json!({"fileId":"F"})),
        60,
    )
    .await;
    assert!(!r.app.backends[1].is_healthy());
    for _ in 0..50 {
        if e.count_verb("DELETE") >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(e.count_verb("DELETE") >= 1, "no DELETE reached the extra");
}

/// An address with nothing on it, for a copy that does not exist yet.
async fn free_addr() -> std::net::SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
}

async fn wait_until(mut ok: impl FnMut() -> bool) {
    for _ in 0..300 {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition never became true");
}

#[tokio::test]
async fn backlog_moves_to_a_copy_that_appears_later_and_leaves_quietly() {
    let p = Fake::start("primary").await;
    p.set_delay("get_screenshot", 400);
    let addr = free_addr().await;
    let r = Router::start(&p, &[], Mode::All, |c| {
        c.extras = vec![format!("http://{addr}")];
        c.token = "t".into();
        c.probe_every = Duration::from_millis(50);
    })
    .await;
    let sid = r.init().await;
    let shot = || r.call(&sid, "get_screenshot", json!({"fileId":"F"}));
    let late = async {
        wait_until(|| r.app.demand() == 4).await;
        let l = TcpListener::bind(addr).await.unwrap();
        Fake::start_on(l, "extra").await
    };
    let t = Instant::now();
    let (a, b, c, d, e) = tokio::join!(shot(), shot(), shot(), shot(), late);
    let on_extra = [&a, &b, &c, &d]
        .iter()
        .filter(|v| reply_text(v).ends_with(":extra"))
        .count();
    assert!(on_extra >= 1, "the backlog stayed on the primary");
    assert!(
        t.elapsed() < Duration::from_millis(1600),
        "{:?}",
        t.elapsed()
    );
    assert_eq!(p.calls("get_screenshot").len() + on_extra, 4);
    assert_eq!(e.calls("get_screenshot").len(), on_extra);
    assert_eq!(r.app.demand(), 0);

    // the copy is removed: no error reaches the client, and no edit is lost or doubled
    e.stop();
    tokio::time::sleep(Duration::from_millis(30)).await;
    for f in ["a", "b", "c", "d"] {
        let v = r.call(&sid, "write_html", json!({"fileId":f})).await;
        assert_eq!(reply_text(&v), "ok:write_html:primary");
    }
    let (a, b) = tokio::join!(shot(), shot());
    assert_eq!(reply_text(&a), "ok:get_screenshot:primary");
    assert_eq!(reply_text(&b), "ok:get_screenshot:primary");
    assert_eq!(p.calls("write_html").len(), 4);
}

#[tokio::test]
async fn a_queued_heavy_call_that_is_cancelled_never_runs() {
    let p = Fake::start("primary").await;
    p.set_delay("get_screenshot", 300);
    let r = Router::start(&p, &[], Mode::HeavyOnly, |_| {}).await;
    let sid = r.init().await;
    let first = r.call(&sid, "get_screenshot", json!({"fileId":"F"}));
    let gone = async {
        wait_until(|| r.app.demand() == 1).await;
        let body = json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"export","arguments":{"fileId":"F"}}});
        let call = r.post(Some(&sid), body);
        let _ = tokio::time::timeout(Duration::from_millis(100), call).await;
    };
    tokio::join!(first, gone);
    wait_until(|| r.app.demand() == 0).await;
    assert_eq!(p.calls("export").len(), 0);
}

#[tokio::test]
async fn demand_counts_edits_that_wait_for_a_turn() {
    let p = Fake::start("primary").await;
    p.set_delay("write_html", 300);
    let r = Router::start(&p, &[], Mode::All, |_| {}).await;
    let sid = r.init().await;
    let edit = |f: &'static str| r.call(&sid, "write_html", json!({"fileId":f}));
    let look = async {
        // two edits of one file count once, the other file once
        wait_until(|| r.app.demand() == 2).await;
        r.app.demand()
    };
    let (_, _, _, n) = tokio::join!(edit("a"), edit("a"), edit("b"), look);
    assert_eq!(n, 2);
    assert_eq!(p.calls("write_html").len(), 3);
    wait_until(|| r.app.demand() == 0).await;
}

#[tokio::test]
async fn scale_endpoint_reports_the_level() {
    let p = Fake::start("primary").await;
    p.set_delay("get_screenshot", 1500);
    let prom = Fake::start("prom").await; // answers nothing useful: memory is unknown
    let r = Router::start(&p, &[], Mode::All, |c| {
        c.scale.sustain = Duration::from_millis(200);
        c.prom_url = Some(prom.url());
        c.primary_mem_query = Some("up".into());
    })
    .await;
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(r.app.clone().run_metrics(l));
    let get = |path: &'static str| {
        let c = client();
        async move {
            let req = Request::builder()
                .uri(format!("http://{addr}{path}"))
                .body(Full::new(Bytes::new()))
                .unwrap();
            let resp = c.request(req).await.unwrap();
            let b = resp.into_body().collect().await.unwrap().to_bytes();
            String::from_utf8(b.to_vec()).unwrap()
        }
    };
    let idle: Value = serde_json::from_str(&get("/scale").await).unwrap();
    assert_eq!(idle, json!({"replicas":0,"demand":0}));
    let sid = r.init().await;
    let shot = || r.call(&sid, "get_screenshot", json!({"fileId":"F"}));
    let look = async {
        wait_until(|| r.app.desired_replicas() == 1).await;
        (get("/scale").await, get("/metrics").await)
    };
    let (_, _, (scale, metrics)) = tokio::join!(shot(), shot(), look);
    let v: Value = serde_json::from_str(&scale).unwrap();
    assert_eq!(v, json!({"replicas":1,"demand":2}));
    assert!(metrics.contains("paper_router_demand 2"), "{metrics}");
    assert!(metrics.contains("paper_router_desired_replicas 1"));
    assert!(metrics.contains("paper_router_waiting{backend=\"queue\"} 1"));
    assert!(!metrics.contains("paper_router_primary_mem_ratio"));
}

#[tokio::test]
async fn edits_are_not_demand_in_heavy_only_mode() {
    let p = Fake::start("primary").await;
    p.set_delay("write_html", 300);
    let r = Router::start(&p, &[], Mode::HeavyOnly, |_| {}).await;
    let sid = r.init().await;
    let look = async {
        wait_until(|| p.calls("write_html").len() == 1).await;
        r.app.demand()
    };
    let (_, n) = tokio::join!(r.call(&sid, "write_html", json!({"fileId":"a"})), look);
    assert_eq!(n, 0);
}
