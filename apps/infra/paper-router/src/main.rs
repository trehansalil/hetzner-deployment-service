#![forbid(unsafe_code)]

use paper_router::{App, Config};
use tokio::net::TcpListener;
use tokio::signal::unix::{signal, SignalKind};
use tracing::{error, info};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_target(false)
        .init();
    let cfg = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            error!("bad config: {e}");
            std::process::exit(2);
        }
    };
    let listener = match TcpListener::bind(&cfg.listen).await {
        Ok(l) => l,
        Err(e) => {
            error!("cannot listen on {}: {e}", cfg.listen);
            std::process::exit(1);
        }
    };
    let mlistener = match TcpListener::bind(&cfg.metrics_listen).await {
        Ok(l) => l,
        Err(e) => {
            error!("cannot listen on {}: {e}", cfg.metrics_listen);
            std::process::exit(1);
        }
    };
    info!(
        "listening on {}, mode {:?}, primary {}, {} extras",
        cfg.listen,
        cfg.mode,
        cfg.primary,
        cfg.extras.len()
    );
    let app = App::new(cfg);
    app.spawn_background();
    tokio::spawn(app.clone().run_metrics(mlistener));
    let mut term = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            error!("cannot watch SIGTERM: {e}");
            std::process::exit(1);
        }
    };
    let shutdown = async move {
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    };
    app.run(listener, shutdown).await;
}
