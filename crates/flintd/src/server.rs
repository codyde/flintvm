//! Unix-socket HTTP server and daemon entry point.

use std::future::IntoFuture;
use std::path::PathBuf;
use std::sync::Arc;

use axum::serve::Listener;
use tokio::net::UnixListener;

use crate::config::Config;
use crate::error::DResult;
use crate::manager::Daemon;

struct SocketListener {
    inner: UnixListener,
    path: PathBuf,
}

impl Listener for SocketListener {
    type Io = tokio::net::UnixStream;
    type Addr = PathBuf;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.inner.accept().await {
                Ok((stream, _)) => return (stream, self.path.clone()),
                Err(e) => {
                    // EMFILE and friends: back off instead of spinning.
                    tracing::warn!("accept on unix socket failed: {e}");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(self.path.clone())
    }
}

/// Run the daemon until it is asked to stop.
pub async fn serve(cfg: Config) -> DResult<()> {
    let daemon = Daemon::new(cfg.clone())?;
    daemon.reconcile().await?;

    // Idle VMs: pause after their timeout (default off unless config or the VM
    // sets one). Next guest request/console/port use resumes them.
    let idle_daemon = Arc::clone(&daemon);
    let mut idle_shutdown = daemon.shutdown_rx();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(500));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if idle_daemon.is_shutting_down() {
                        break;
                    }
                    idle_daemon.idle_tick().await;
                }
                _ = idle_shutdown.changed() => {
                    if *idle_shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    });

    // Refuse to double-start; clear a stale socket left by a crash.
    if cfg.socket.exists() {
        match tokio::net::UnixStream::connect(&cfg.socket).await {
            Ok(_) => {
                return Err(crate::error::DaemonError::conflict(format!(
                    "flintvmd is already listening on {}",
                    cfg.socket.display()
                )));
            }
            // Nobody listening on a socket file: a crash left it behind.
            Err(e)
                if e.kind() == std::io::ErrorKind::ConnectionRefused
                    && std::fs::symlink_metadata(&cfg.socket).is_ok_and(|m| {
                        use std::os::unix::fs::FileTypeExt as _;
                        m.file_type().is_socket()
                    }) =>
            {
                let _ = std::fs::remove_file(&cfg.socket);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            // Anything else (a timeout, a permission error) may be a live
            // daemon: never take its socket.
            Err(e) => {
                return Err(crate::error::DaemonError::conflict(format!(
                    "{} exists and may belong to a running flintvmd ({e}); not replacing it",
                    cfg.socket.display()
                )));
            }
        }
    }
    if let Some(dir) = cfg.socket.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let listener = UnixListener::bind(&cfg.socket)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&cfg.socket, std::fs::Permissions::from_mode(0o600));
    }
    let pid_file = cfg.data_dir.join("flintvmd.pid");
    let _ = std::fs::write(&pid_file, format!("{}\n", std::process::id()));
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        backend = daemon.backend.name(),
        socket = %cfg.socket.display(),
        "flintvmd listening"
    );

    // The restricted listener for plugin daemon clients (PROTOCOL.md §7).
    let restricted = crate::scoped::socket_path(&cfg.socket);
    {
        let d = Arc::clone(&daemon);
        let path = restricted.clone();
        tokio::spawn(async move {
            if let Err(e) = crate::scoped::serve(d, path).await {
                tracing::warn!("restricted plugin listener failed: {e}");
            }
        });
    }

    let app = crate::api::router(Arc::clone(&daemon));
    let shutdown_daemon = Arc::clone(&daemon);
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let shutdown = async move {
        let mut term =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = shutdown_daemon.wait_for_shutdown() => tracing::info!("shutdown requested via API"),
            _ = tokio::signal::ctrl_c() => tracing::info!("shutdown requested via SIGINT"),
            _ = async {
                if let Some(sig) = term.as_mut() {
                    sig.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => tracing::info!("shutdown requested via SIGTERM"),
        }
        let _ = shutdown_tx.send(true);
    };

    let listener = SocketListener {
        inner: listener,
        path: cfg.socket.clone(),
    };
    let served = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .into_future();
    tokio::pin!(served);
    // Wait for the shutdown signal, then drain for at most 3 s. Streaming
    // handlers end on their own when they see the flag; this is a backstop.
    let result = tokio::select! {
        r = &mut served => r,
        _ = shutdown_rx.wait_for(|v| *v) => {
            match tokio::time::timeout(std::time::Duration::from_secs(3), &mut served).await {
                Ok(r) => r,
                Err(_) => {
                    tracing::warn!("graceful shutdown timed out; dropping streaming connections");
                    Ok(())
                }
            }
        }
    };
    let _ = std::fs::remove_file(&cfg.socket);
    let _ = std::fs::remove_file(&restricted);
    let _ = std::fs::remove_file(&pid_file);
    result.map_err(|e| crate::error::DaemonError::internal(format!("server error: {e}")))?;
    Ok(())
}
