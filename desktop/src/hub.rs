//! The Hub behind the window: attach to a healthy loopback Hub of the owner's Hub home, or
//! serve one in-process (`swarm_app::AppService` + `build_router`), on the preferred port or
//! an ephemeral one. Either way the Hub's token is read back from `<hub_home>/hub.token`.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use swarm_app::desktop_support::{
    EmbeddedBindOutcome, loopback_base_url, resolve_embedded_endpoint,
};
use swarm_app::{
    AppService, HubHttpClient, bind_loopback, build_router, hub_serves_home, read_hub_token,
};
use swarm_engine::EngineOptions;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

/// Serves this folder's SPA build instead of the one compiled in (same as `swarm-runner hub`).
const UI_DIST_ENV: &str = "SWARM_UI_DIST_DIR";
const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// The owner's Hub home (`~/.swarm-runner`).
pub(crate) fn engine_options() -> Result<EngineOptions, String> {
    let opts =
        EngineOptions::default_home().map_err(|err| format!("cannot find the Hub home: {err}"))?;
    opts.root_runtime_scratch();
    Ok(opts)
}

/// The current token of the owner's Hub (re-read each time: an attached Hub may restart).
pub(crate) fn current_token() -> Option<String> {
    let opts = engine_options().ok()?;
    read_hub_token(&opts.hub_home).ok().flatten()
}

/// An authenticated client of the Hub at `base_url`.
pub(crate) fn hub_client(base_url: &str) -> Option<HubHttpClient> {
    Some(
        HubHttpClient::new(base_url)
            .ok()?
            .with_token(current_token()),
    )
}

/// Whether a healthy swarm-runner Hub of `hub_home` answers `GET /health` on
/// `127.0.0.1:<port>` (another Hub home on that port is not ours).
pub(crate) async fn hub_answers(port: u16, hub_home: &Path) -> bool {
    let base = loopback_base_url(port);
    tokio::time::timeout(HEALTH_PROBE_TIMEOUT, hub_serves_home(&base, hub_home))
        .await
        .unwrap_or(false)
}

/// Polls `port` until a healthy Hub of `hub_home` answers (its base URL) or `timeout` passes.
pub(crate) async fn wait_for_daemon_health(
    port: u16,
    hub_home: &Path,
    timeout: Duration,
    poll_interval: Duration,
) -> Option<String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if hub_answers(port, hub_home).await {
            return Some(loopback_base_url(port));
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return None;
        }
        tokio::time::sleep(poll_interval.min(deadline - now)).await;
    }
}

/// `127.0.0.1:<preferred_port>` when free, else an ephemeral loopback port.
pub(crate) async fn bind_embedded_listener(
    preferred_port: u16,
) -> Result<(TcpListener, EmbeddedBindOutcome), String> {
    if preferred_port != 0
        && let Ok(listener) = bind_loopback(preferred_port).await
        && let Some(outcome) = resolve_embedded_endpoint(preferred_port, true, 0)
    {
        return Ok((listener, outcome));
    }
    let fallback = bind_loopback(0)
        .await
        .map_err(|err| format!("cannot bind an ephemeral loopback port: {err}"))?;
    let port = fallback
        .local_addr()
        .map_err(|err| format!("cannot read the ephemeral listener address: {err}"))?
        .port();
    let outcome = resolve_embedded_endpoint(preferred_port, false, port)
        .ok_or_else(|| "the ephemeral loopback bind returned port 0".to_owned())?;
    Ok((fallback, outcome))
}

/// An in-process Hub: the service (holding `hub.lock`) and its HTTP server.
#[derive(Debug)]
pub(crate) struct EmbeddedHub {
    pub(crate) base_url: String,
    service: Arc<AppService>,
    shutdown_tx: watch::Sender<bool>,
    server: JoinHandle<()>,
}

impl EmbeddedHub {
    /// Opens the Hub home of `opts` and serves it on `preferred_port` (or an ephemeral port).
    pub(crate) async fn start(opts: EngineOptions, preferred_port: u16) -> Result<Self, String> {
        let (listener, endpoint) = bind_embedded_listener(preferred_port).await?;
        let ui = std::env::var_os(UI_DIST_ENV).map(Into::into);
        let service = AppService::open_live(opts)
            .await
            .map_err(|err| format!("cannot open the embedded Hub: {err}"))?;
        #[cfg(not(test))]
        let _ = swarm_app::warm_unsandboxed_sccache_daemon().await;
        if endpoint.used_fallback_port {
            warn!(
                preferred_port,
                actual_port = endpoint.actual_port,
                "preferred Hub port busy; embedded Hub on a fallback port"
            );
        }
        info!(base_url = %endpoint.base_url, "started embedded Hub");
        Ok(Self::serve(
            Arc::new(service.with_ui_dist_dir(ui)),
            listener,
            endpoint.base_url,
        ))
    }

    /// Serves `service` on `listener` until [`EmbeddedHub::shutdown`].
    pub(crate) fn serve(service: Arc<AppService>, listener: TcpListener, base_url: String) -> Self {
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let router = build_router(Arc::clone(&service));
        let server = tokio::spawn(async move {
            let stop = async move {
                let _ = shutdown_rx.wait_for(|stop| *stop).await;
            };
            if let Err(err) = axum::serve(listener, router)
                .with_graceful_shutdown(stop)
                .await
            {
                error!("embedded Hub server failed: {err}");
            }
        });
        Self {
            base_url,
            service,
            shutdown_tx,
            server,
        }
    }

    /// Stops the server (aborting connections still open after `grace`, such as `/ws`), then
    /// the service: runs stay resumable, and the port and `hub.lock` are free on return.
    pub(crate) async fn shutdown(self, grace: Duration) {
        let Self {
            service,
            shutdown_tx,
            mut server,
            ..
        } = self;
        shutdown_tx.send_replace(true);
        if tokio::time::timeout(grace, &mut server).await.is_err() {
            warn!("embedded Hub did not stop in time; closing its connections");
            server.abort();
            let _ = server.await;
        }
        service.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use swarm_app::desktop_support::loopback_base_url;
    use swarm_engine::EngineOptions;
    use tokio::net::{TcpListener, TcpStream};

    use super::{EmbeddedHub, bind_embedded_listener, hub_answers, wait_for_daemon_health};

    type Res<T> = Result<T, Box<dyn std::error::Error>>;

    fn options(home: &std::path::Path) -> EngineOptions {
        let mut opts = EngineOptions::new(home);
        // Never read the owner's real `~/.swarm-runner/config.toml`.
        opts.global_config_path = Some(home.join("config.toml"));
        opts
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn embedded_hub_serves_health_and_ui_then_frees_port_and_lock() -> Res<()> {
        let home = tempfile::tempdir()?;
        let hub = EmbeddedHub::start(options(home.path()), 0).await?;
        let port: u16 = hub.base_url.rsplit(':').next().ok_or("no port")?.parse()?;
        assert_eq!(hub.base_url, loopback_base_url(port));
        assert!(
            hub_answers(port, home.path()).await,
            "a swarm-runner Hub answers /health"
        );
        assert!(
            !hub_answers(port, std::path::Path::new("/elsewhere")).await,
            "another Hub home is not ours"
        );
        let page = http_get(port, "/").await?;
        assert!(page.to_ascii_lowercase().starts_with("<!doctype html>"));

        // An open socket (a WebView `/ws`, say) does not hold the shutdown up.
        let _open = TcpStream::connect(("127.0.0.1", port)).await?;
        hub.shutdown(Duration::from_millis(200)).await;
        drop(TcpListener::bind(("127.0.0.1", port)).await?);
        assert!(!hub_answers(port, home.path()).await);
        assert_eq!(
            wait_for_daemon_health(
                port,
                home.path(),
                Duration::from_millis(150),
                Duration::from_millis(40)
            )
            .await,
            None
        );

        // `hub.lock` is released: the `launchd` Hub can open the same home.
        let again = EmbeddedHub::start(options(home.path()), port).await?;
        assert_eq!(again.base_url, loopback_base_url(port), "port reused");
        assert_eq!(
            wait_for_daemon_health(
                port,
                home.path(),
                Duration::from_secs(2),
                Duration::from_millis(40)
            )
            .await,
            Some(loopback_base_url(port))
        );
        again.shutdown(Duration::from_secs(1)).await;
        Ok(())
    }

    #[tokio::test]
    async fn a_busy_preferred_port_falls_back_to_an_ephemeral_one() -> Res<()> {
        let busy = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = busy.local_addr()?.port();
        let (_listener, endpoint) = bind_embedded_listener(port).await?;
        assert!(endpoint.used_fallback_port);
        assert_ne!(endpoint.actual_port, port);
        assert_ne!(endpoint.actual_port, 0);
        let home = std::path::Path::new("/h");
        assert!(
            !hub_answers(port, home).await,
            "a bare listener is not a Hub"
        );
        Ok(())
    }

    /// `GET path` over a raw socket (the desktop crate has no HTTP client of its own).
    async fn http_get(port: u16, path: &str) -> Res<String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        let req =
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await?;
        let mut raw = String::new();
        stream.read_to_string(&mut raw).await?;
        let body = raw.split_once("\r\n\r\n").ok_or("no body")?.1;
        Ok(body.to_owned())
    }
}
