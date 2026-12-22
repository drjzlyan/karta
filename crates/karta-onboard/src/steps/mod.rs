//! One module per wizard step.

pub mod firewall;
pub mod group;
pub mod link;
pub mod models;
pub mod service;
pub mod synthetic;
pub mod system;
pub mod tailscale;
pub mod team;
pub mod telegram;
pub mod verify;
pub mod workspace;

use std::sync::Arc;
use std::time::Duration;

use crate::Onboard;
use crate::ui;

/// Every tool a team member can be given, sorted. A test in `karta-cli` checks
/// that this matches what the runtime registers.
pub const TOOL_NAMES: [&str; 31] = [
    "add_mcp_server",
    "browser_act",
    "browser_open",
    "browser_screenshot",
    "browser_snapshot",
    "cancel_scheduled",
    "delegate",
    "edit_file",
    "forget",
    "list_dir",
    "list_scheduled",
    "list_secrets",
    "look_at_image",
    "mcp_api",
    "read_file",
    "recall",
    "remember",
    "request_secret",
    "revoke_secret",
    "run_code",
    "save_skill",
    "schedule_task",
    "send_message",
    "shell",
    "show_preview",
    "stop_preview",
    "update_profile",
    "use_skill",
    "web_fetch",
    "web_search",
    "write_file",
];

pub use karta_tools::sandbox::which;

/// True if the systemd service is running.
pub async fn service_active(ob: &Onboard) -> bool {
    ob.probe("systemctl", &["is-active", "--quiet", "karta"]).await.is_some_and(|o| o.success)
}

/// Telegram allows one poller per bot and the gateway port can only be bound
/// once, so steps that listen themselves stop the service first.
pub async fn pause_service(ob: &Onboard) -> anyhow::Result<bool> {
    if !service_active(ob).await {
        return Ok(false);
    }
    ui::warn("The karta service is running; this step needs it stopped for a moment.");
    if !ui::confirm("Stop it now (sudo systemctl stop karta)?", true)? {
        anyhow::bail!("can't continue while the service is running");
    }
    ob.sys("sudo", &["systemctl", "stop", "karta"], Duration::from_secs(30)).await?;
    Ok(true)
}

pub async fn resume_service(ob: &Onboard, was_running: bool) -> anyhow::Result<()> {
    if was_running {
        // First, or the service can't read what this step just saved as root.
        crate::hand_back(&ob.paths);
        ob.sys("sudo", &["systemctl", "start", "karta"], Duration::from_secs(30)).await?;
        ui::ok("service started again");
    }
    Ok(())
}

/// Run `f` with the service paused, and start it again whatever happens.
pub async fn with_service_paused<T>(
    ob: &mut Onboard,
    f: impl AsyncFnOnce(&mut Onboard) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let was_running = pause_service(ob).await?;
    let result = f(ob).await;
    if let Err(e) = resume_service(ob, was_running).await {
        ui::warn(&format!("could not start the service again: {e:#}"));
    }
    result
}

/// Start a gateway inside the wizard (used by `link` and `verify`).
pub async fn local_gateway(ob: &Onboard) -> anyhow::Result<LocalGateway> {
    let vault: Arc<dyn karta_core::SecretStore> = Arc::new(ob.vault()?);
    let ws = ob.cfg.workspace_dir().join("projects");
    std::fs::create_dir_all(&ws)?;
    let previews = karta_gateway::PreviewManager::new(ob.cfg.gateway.clone(), ob.paths.state_dir(), ws, None);
    let gw = karta_gateway::Gateway::new(ob.cfg.gateway.clone(), vault, previews, ob.paths.state_dir());
    let listener = tokio::net::TcpListener::bind(&ob.cfg.gateway.listen)
        .await
        .map_err(|e| anyhow::anyhow!("gateway port {} busy: {e}", ob.cfg.gateway.listen))?;
    let router = karta_gateway::web::router(gw.clone());
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    Ok(LocalGateway { gw, task })
}

/// Frees the port again when the step is done, so the next step can bind it.
pub struct LocalGateway {
    pub gw: Arc<karta_gateway::Gateway>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for LocalGateway {
    fn drop(&mut self) {
        self.task.abort();
    }
}
