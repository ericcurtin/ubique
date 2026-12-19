//! Running the daemon in the foreground (also what the service managers start).

use crate::config::{Config, Mode};
use crate::node::Node;
use std::future::Future;

pub async fn run(cfg: Config, mode: Mode, stop: impl Future<Output = ()>) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    if mode == Mode::System {
        if let Some(msg) = crate::dbus::upstream_conflict().await {
            return Err(msg);
        }
    }
    let node = Node::start(cfg, mode).await.map_err(|e| {
        if e.contains("cannot listen on") && e.contains("27500") {
            format!("{e}\nAnother program is using the peer port. If the upstream passim daemon is installed, stop it first (systemctl stop passim); ubique does not take over its port.")
        } else {
            e
        }
    })?;
    crate::info!(
        "{} up: peers on https://{} , mirror on {} , control on http://{}",
        node.core.instance,
        node.peer_addr,
        node.mirror_addr
            .map(|a| format!("http://{a}"))
            .unwrap_or_else(|| "(disabled)".into()),
        node.control_addr
    );
    stop.await;
    crate::info!("shutting down");
    node.shutdown().await;
    Ok(())
}

/// Resolves on Ctrl-C or, on Unix, SIGTERM.
pub async fn termination() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
