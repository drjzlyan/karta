//! One module per wizard step.

pub mod browser;
pub mod firewall;
pub mod group;
pub mod link;
pub mod models;
pub mod profile;
pub mod provider;
pub mod seal;
pub mod service;
pub mod system;
pub mod tailscale;
pub mod team;
pub mod telegram;
pub mod verify;
pub mod workspace;

use std::io::Write;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::Onboard;
use crate::ui;

/// Every tool a team member can be given, sorted. A test in `karta-cli` checks
/// that this matches what the runtime registers.
pub const TOOL_NAMES: [&str; 35] = [
    "add_mcp_server",
    "browser_act",
    "browser_open",
    "browser_screenshot",
    "browser_snapshot",
    "cancel_scheduled",
    "delegate",
    "edit_file",
    "find_mcp_servers",
    "find_skills",
    "forget",
    "install_skill",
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
    "update_preview",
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

/// Set while a step has the service stopped.
static PAUSED: Mutex<Option<Onboard>> = Mutex::new(None);

/// From now on, Ctrl+C or closing the window starts a paused service again
/// before leaving. Without this the bots would stay silent until a reboot.
fn resume_when_interrupted() -> anyhow::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    static ONCE: std::sync::Once = std::sync::Once::new();
    let mut int = signal(SignalKind::interrupt())?;
    let mut hup = signal(SignalKind::hangup())?;
    let mut term = signal(SignalKind::terminate())?;
    // A task of its own: the wizard's thread may be waiting for a key.
    ONCE.call_once(|| {
        tokio::spawn(async move {
            tokio::select! { _ = int.recv() => {}, _ = hup.recv() => {}, _ = term.recv() => {} }
            let paused = PAUSED.lock().expect("lock").take();
            let mut note = String::new();
            if let Some(ob) = paused {
                note = match start_service(&ob).await {
                    Ok(()) => "Stopped. The karta service is running again.".into(),
                    Err(e) => {
                        format!("Could not start the service again ({e:#}): sudo systemctl start karta")
                    }
                };
            }
            // Not println, which panics when the window is gone. The code shows
            // the cursor, which a question may have hidden.
            let _ = writeln!(std::io::stdout(), "\x1b[?25h\n{note}");
            std::process::exit(130);
        });
    });
    Ok(())
}

async fn start_service(ob: &Onboard) -> anyhow::Result<()> {
    // First, or the service can't read what this step just saved as root.
    crate::hand_back(&ob.paths);
    ob.sys("sudo", &["systemctl", "start", "karta"], Duration::from_secs(30)).await?;
    Ok(())
}

pub(super) async fn restart_and_watch(ob: &Onboard) -> anyhow::Result<()> {
    restart(ob).await?;
    watch(ob).await
}

pub(super) async fn restart(ob: &Onboard) -> anyhow::Result<()> {
    crate::hand_back(&ob.paths);
    ob.sys("sudo", &["systemctl", "restart", "karta"], Duration::from_secs(60)).await.map(drop)
}

/// Look twice whether it stays up after a start.
pub(super) async fn watch(ob: &Onboard) -> anyhow::Result<()> {
    if ob.dry_run {
        return Ok(());
    }
    let mut first = None;
    // The second time after more than RestartSec: a service that keeps
    // failing looks fine for a moment after each start.
    for wait in ob.waits {
        tokio::time::sleep(wait).await;
        let show = ob.probe("systemctl", &["show", "karta", "--property=ActiveState,MainPID"]).await;
        let text = show.map(|o| o.stdout).unwrap_or_default();
        let pid = text.lines().find_map(|l| l.strip_prefix("MainPID=")).filter(|p| *p != "0");
        let up = text.lines().any(|l| l == "ActiveState=active");
        let Some(pid) = pid.filter(|_| up).map(String::from) else { anyhow::bail!("it stopped") };
        if *first.get_or_insert(pid.clone()) != pid {
            anyhow::bail!("it started again by itself");
        }
    }
    Ok(())
}

/// The gateway port is free. If not, it is most likely Karta in a terminal, and
/// only its owner can stop that one.
pub(crate) fn nobody_else_runs(ob: &Onboard) -> anyhow::Result<()> {
    let free = || std::net::TcpListener::bind(&ob.cfg.gateway.listen).is_ok();
    for tries in 0..3 {
        if ui::unattended() || free() {
            if tries > 0 {
                ob.by_hand.store(true, Ordering::Relaxed);
            }
            return Ok(());
        }
        ui::warn(&format!("Something uses {}.", ob.cfg.gateway.listen));
        ui::info("If that is Karta in a terminal, stop it there with Ctrl+C.");
        ui::pause("Press Enter when it has stopped")?;
    }
    anyhow::ensure!(
        free(),
        "{} is still in use. If it isn't Karta, `karta onboard system` chooses another port",
        ob.cfg.gateway.listen
    );
    ob.by_hand.store(true, Ordering::Relaxed);
    Ok(())
}

/// Telegram allows one poller per bot and the gateway port can only be bound
/// once, so steps that listen themselves stop the service first.
pub async fn pause_service(ob: &Onboard) -> anyhow::Result<bool> {
    if !service_active(ob).await {
        nobody_else_runs(ob)?;
        return Ok(false);
    }
    if ob.may_pause.load(Ordering::Relaxed) {
        ui::info("Stopping the karta service for this step too.");
    } else {
        ui::warn("The karta service is running; this step needs it stopped for a moment.");
        ui::info("Tasks in progress stop too.");
        if !ui::confirm("Stop it now (sudo systemctl stop karta)?", true)? {
            anyhow::bail!("can't continue while the service is running");
        }
        ob.may_pause.store(true, Ordering::Relaxed);
    }
    resume_when_interrupted()?;
    *PAUSED.lock().expect("lock") = Some(ob.clone());
    ob.sys("sudo", &["systemctl", "stop", "karta"], Duration::from_secs(30)).await?;
    Ok(true)
}

pub async fn resume_service(ob: &Onboard, was_running: bool) -> anyhow::Result<()> {
    if was_running {
        start_service(ob).await?;
        PAUSED.lock().expect("lock").take();
        ob.loaded_now().await;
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
    let previews = karta_gateway::PreviewManager::new(ob.cfg.gateway.clone(), ws);
    let gw = karta_gateway::Gateway::new(
        ob.cfg.gateway.clone(),
        vault,
        previews,
        ob.paths.state_dir(),
        karta_net::policy::Policy::new(Default::default()),
    );
    let listener = tokio::net::TcpListener::bind(&ob.cfg.gateway.listen)
        .await
        .map_err(|e| anyhow::anyhow!("gateway port {} busy: {e}. If Karta runs in a terminal (`karta run`), stop it, do this step again and start it afterwards", ob.cfg.gateway.listen))?;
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
