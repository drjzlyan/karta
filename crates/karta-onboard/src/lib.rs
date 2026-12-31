//! `karta onboard`: one wizard for everything, and `karta doctor`.
//!
//! Every step follows the same pattern: detect → show what was found → fix it
//! (asking first) or explain exactly what to do → check again. Steps can be run
//! on their own (`karta onboard tailscale`), and `--dry-run` prints system
//! commands (sudo, tailscale, systemctl) instead of running them.

pub mod bots;
pub mod change;
pub mod doctor;
pub mod first_days;
pub mod guide;
pub mod loaded;
pub mod status;
pub mod steps;
pub mod team;
pub mod ui;
pub mod unattended;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use karta_core::SecretStore;
use karta_core::config::{KartaConfig, KartaPaths};
use karta_core::secret::parse_handle;
use karta_providers::Backend;
use karta_tailscale::{DryRunner, Output, Runner, SystemRunner, Tailscale};
use karta_vault::FileVault;
use secrecy::SecretString;

/// Wizard steps, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    System,
    Browser,
    Workspace,
    Provider,
    Models,
    Profile,
    Team,
    Tailscale,
    Telegram,
    Group,
    Link,
    Verify,
    Service,
    /// Last: afterwards everything that needs the vault needs sudo.
    Seal,
}

impl Step {
    pub const ALL: [Step; 14] = [
        Step::System,
        Step::Browser,
        Step::Workspace,
        Step::Provider,
        Step::Models,
        Step::Profile,
        Step::Team,
        Step::Tailscale,
        Step::Telegram,
        Step::Group,
        Step::Link,
        Step::Verify,
        Step::Service,
        Step::Seal,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Step::System => "system",
            Step::Browser => "browser",
            Step::Workspace => "workspace",
            Step::Provider => "provider",
            Step::Models => "models",
            Step::Profile => "profile",
            Step::Team => "team",
            Step::Tailscale => "tailscale",
            Step::Telegram => "telegram",
            Step::Group => "group",
            Step::Link => "link",
            Step::Verify => "verify",
            Step::Service => "service",
            Step::Seal => "seal",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Step::System => "System checks",
            Step::Browser => "Chrome for screenshots",
            Step::Workspace => "Home, vault and workspace",
            Step::Provider => "AI provider",
            Step::Models => "Choose models",
            Step::Profile => "About you",
            Step::Team => "Your agent or team",
            Step::Tailscale => "Tailscale",
            Step::Telegram => "Telegram bots",
            Step::Group => "Telegram group for the team (optional)",
            Step::Link => "Link your phone",
            Step::Verify => "End-to-end test",
            Step::Service => "Always-on service",
            Step::Seal => "Seal the vault key",
        }
    }

    /// Steps that read or save keys.
    fn needs_vault(self) -> bool {
        !matches!(
            self,
            Step::System | Step::Browser | Step::Profile | Step::Tailscale | Step::Service | Step::Seal
        )
    }

    pub fn parse(s: &str) -> Option<Step> {
        // Its name while Synthetic was the only one.
        let s = if s == "synthetic" { "provider" } else { s };
        Step::ALL.into_iter().find(|st| st.name() == s)
    }
}

#[derive(Clone)]
pub struct Onboard {
    pub paths: KartaPaths,
    pub cfg: KartaConfig,
    pub dry_run: bool,
    /// Logs in to Tailscale when nobody can open the link.
    pub auth_key: Option<SecretString>,
    /// Changes this machine.
    pub runner: Arc<dyn Runner>,
    /// Only looks, so it is real in a dry run too.
    pub reader: Arc<dyn Runner>,
    /// How long a started service gets before it is looked at, and looked at
    /// again. Together more than its RestartSec.
    waits: [Duration; 2],
    /// What the running service has read; `None` if there is none.
    loaded: Arc<Mutex<Option<loaded::Loaded>>>,
    /// The owner agreed to stopping the service for a moment.
    may_pause: Arc<AtomicBool>,
    /// Karta ran in a terminal, and the owner stopped it for a step.
    by_hand: Arc<AtomicBool>,
    /// Karta leads through the steps, so there is no "keep it or change it?".
    pub guided: bool,
}

impl Onboard {
    pub fn new(paths: KartaPaths, dry_run: bool) -> anyhow::Result<Self> {
        let cfg = if paths.config_file().exists() {
            KartaConfig::load(&paths.config_file())?
        } else {
            KartaConfig::new(&paths.home)
        };
        let runner: Arc<dyn Runner> = if dry_run { Arc::new(DryRunner) } else { Arc::new(SystemRunner) };
        Ok(Self {
            paths,
            cfg,
            dry_run,
            auth_key: None,
            runner,
            reader: Arc::new(SystemRunner),
            waits: [Duration::from_secs(3), Duration::from_secs(10)],
            loaded: Default::default(),
            may_pause: Default::default(),
            by_hand: Default::default(),
            guided: false,
        })
    }

    /// Take config.toml as it is now. The console may have changed it, and a
    /// step that failed may have left something here that isn't saved.
    pub(crate) fn reload(&mut self) {
        if let Ok(cfg) = KartaConfig::load(&self.paths.config_file()) {
            self.cfg = cfg;
        }
    }

    pub fn save(&self) -> anyhow::Result<()> {
        self.cfg.save(&self.paths.config_file())
    }

    /// Run a system command (printed instead in dry-run mode); fails if it does.
    pub async fn sys(&self, program: &str, args: &[&str], timeout: Duration) -> anyhow::Result<Output> {
        let out = self.sys_try(program, args, timeout).await?;
        if !out.success {
            anyhow::bail!("`{program} {}` failed: {}", args.join(" "), out.stderr.trim());
        }
        Ok(out)
    }

    /// Like [`Self::sys`], but the caller handles a non-zero exit.
    pub async fn sys_try(&self, program: &str, args: &[&str], timeout: Duration) -> anyhow::Result<Output> {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        self.runner.run(program, &args, timeout).await
    }

    /// Read-only commands always run for real, even in dry-run mode.
    pub async fn probe(&self, program: &str, args: &[&str]) -> Option<Output> {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        self.reader.run(program, &args, Duration::from_secs(15)).await.ok()
    }

    /// Tailscale wrapper for read-only queries (always real).
    pub fn ts_read(&self) -> Tailscale<Arc<dyn Runner>> {
        Tailscale::with_runner(self.reader.clone())
    }

    /// Tailscale wrapper for changes (dry-run aware).
    pub fn ts_write(&self, sudo: bool) -> Tailscale<Arc<dyn Runner>> {
        let mut t = Tailscale::with_runner(self.runner.clone());
        t.sudo = sudo;
        t
    }

    pub fn vault(&self) -> anyhow::Result<FileVault> {
        Ok(FileVault::open_in(&self.paths.home, false)?.0)
    }

    /// The chosen provider, with its stored key.
    pub async fn provider(&self) -> anyhow::Result<Backend> {
        let vault = self.vault()?;
        let name = parse_handle(&self.cfg.provider.api_key).unwrap_or("synthetic");
        let key = vault
            .resolve(name, "provider")
            .await
            .context("no provider key yet (run `karta onboard provider`)")?;
        Backend::from_config(&self.cfg, key)
    }

    pub fn whoami(&self) -> String {
        std::env::var("SUDO_USER").or_else(|_| std::env::var("USER")).unwrap_or_else(|_| "karta".into())
    }
}

/// After running with sudo, give files made by root back to the user, or the
/// service (which runs as that user) could not change them. Never what is in
/// `projects/`: agents write there, and could swap a folder for a link to one
/// of root's at any moment.
pub fn hand_back(paths: &KartaPaths) {
    let ws = KartaConfig::load(&paths.config_file()).ok().map(|cfg| cfg.workspace_dir());
    hand_over(&to_hand_back(&paths.home, ws.as_deref()));
}

/// Give these to the user who ran sudo. Only for places agents can't write to.
fn hand_over(files: &[PathBuf]) {
    let id = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u32>().ok()).filter(|n| *n != 0);
    let (Some(uid), Some(gid)) = (id("SUDO_UID"), id("SUDO_GID")) else { return };
    for p in files {
        give(p, uid, gid);
    }
}

/// Put a folder with one page into `projects/`. It is made next to it, where
/// agents can't write, and then moved, so root never works in their folder.
pub(crate) fn put_page(workspace: &Path, name: &str, html: &str) -> anyhow::Result<PathBuf> {
    let (made, dir) = (workspace.join(format!(".{name}")), workspace.join("projects").join(name));
    let _ = std::fs::remove_dir_all(&made);
    std::fs::create_dir_all(&made)?;
    std::fs::write(made.join("index.html"), html)?;
    std::fs::create_dir_all(workspace.join("projects"))?;
    hand_over(&[made.join("index.html"), made.clone(), workspace.join("projects")]);
    // A link is removed itself, not what it leads to.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::rename(&made, &dir)
        .with_context(|| format!("moving {} to {}", made.display(), dir.display()))?;
    Ok(dir)
}

/// `workspace` is `None` if config.toml can't be read. It may be `home` itself,
/// or inside it.
fn to_hand_back(home: &Path, workspace: Option<&Path>) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut folders = vec![home.to_path_buf()];
    let mut skip = Vec::new();
    if let Some(ws) = workspace {
        found.extend(["", "projects", "mcp.toml", "team.toml"].map(|f| ws.join(f)));
        folders.extend(["agents", "retired-agents", "skills", "memory"].map(|d| ws.join(d)));
        skip.extend([ws, home].iter().filter_map(|d| d.join("projects").canonicalize().ok()));
    }
    while let Some(p) = folders.pop() {
        let Ok(dir) = std::fs::read_dir(&p) else { continue };
        found.push(p);
        for e in dir.flatten() {
            let path = e.path();
            // `file_type` doesn't follow links, so this stays inside.
            let inside = e.file_type().is_ok_and(|t| t.is_dir())
                && match workspace {
                    Some(_) => !path.canonicalize().is_ok_and(|p| skip.contains(&p)),
                    None => e.file_name() != "projects",
                };
            if inside { folders.push(path) } else { found.push(path) }
        }
    }
    found
}

/// Change the owner of one root-owned file. Links are not followed, and a file
/// with a second name elsewhere is left alone.
fn give(p: &Path, uid: u32, gid: u32) {
    use std::os::unix::fs::MetadataExt;
    let Ok(m) = std::fs::symlink_metadata(p) else { return };
    if m.uid() == 0
        && (m.is_dir() || m.nlink() == 1)
        && let Err(e) = std::os::unix::fs::lchown(p, Some(uid), Some(gid))
    {
        ui::warn(&format!("could not hand {} back to you: {e}", p.display()));
    }
}

/// Start over with sudo: once the vault key is sealed, only root can open it.
/// Returns only if that is declined or fails.
pub(crate) fn rerun_with_sudo(steps: &[Step], dry_run: bool, go_on: bool) -> anyhow::Result<()> {
    use std::os::unix::process::CommandExt;
    let mut args: Vec<String> = vec!["onboard".into()];
    args.extend(steps.iter().map(|s| s.name().to_string()));
    if dry_run {
        args.push("--dry-run".into());
    }
    let shown = args.join(" ");
    if go_on {
        args.push("--go-on".into());
    }
    ui::info("Your keys are sealed, so this needs sudo.");
    if !ui::confirm(&format!("Run `sudo karta {shown}` now?"), true)? {
        anyhow::bail!("nothing was changed");
    }
    let mut cmd = std::process::Command::new("sudo");
    // sudo drops the environment, and may not have this program on its PATH.
    if let Some(home) = std::env::var_os("KARTA_HOME") {
        let mut v = std::ffi::OsString::from("KARTA_HOME=");
        v.push(home);
        cmd.arg("env").arg(v);
    }
    Err(cmd.arg(std::env::current_exe()?).args(args).exec()).context("starting sudo")
}

/// Run the wizard: what is open, or just the named steps. With `go_on`, those
/// without the questions that make no sense when Karta leads.
pub async fn run(paths: KartaPaths, only: Vec<Step>, dry_run: bool, go_on: bool) -> anyhow::Result<()> {
    if karta_vault::needs_sudo(&paths.home) && only.iter().any(|s| s.needs_vault()) {
        return rerun_with_sudo(&only, dry_run, go_on);
    }
    let mut ob = Onboard::new(paths, dry_run)?;
    ob.guided = go_on;
    if steps::service_active(&ob).await {
        ob.note_what_runs().await;
    }
    println!(
        "Karta onboarding{}. You can stop at any time: `karta onboard` goes on where you stopped, and `karta onboard <step>` repeats one step.",
        if dry_run {
            " (dry run: system commands are printed, not run; your answers are still saved to config and vault)"
        } else {
            ""
        }
    );
    let all = only.is_empty();
    let result = if all { guide::run(&mut ob).await } else { walk(&mut ob, only).await };
    // Also after a failure: what the steps before it saved is saved.
    let restart = ob.restart_if_needed().await;
    if ob.by_hand.load(Ordering::Relaxed) && !steps::service_active(&ob).await {
        println!("\nStart Karta again: `karta run`");
    }
    result?;
    restart?;
    if go_on {
        println!("\nDone. More: `karta onboard`");
    } else if !all {
        println!("\nDone. Run `karta doctor` any time to re-check the setup.");
    }
    Ok(())
}

/// One step, and what has to follow each.
pub(crate) async fn do_step(ob: &mut Onboard, step: Step) -> anyhow::Result<()> {
    let r = match step {
        Step::System => steps::system::run(ob).await,
        Step::Browser => steps::browser::run(ob).await,
        Step::Workspace => steps::workspace::run(ob).await,
        Step::Provider => steps::provider::run(ob).await,
        Step::Models => steps::models::run(ob).await,
        Step::Profile => steps::profile::run(ob).await,
        // These need models; the others can be done first.
        Step::Team | Step::Verify | Step::Service | Step::Seal if ob.cfg.models.ready().is_err() => {
            ob.cfg.models.ready()
        }
        Step::Team => steps::team::run(ob).await,
        Step::Tailscale => steps::tailscale::run(ob).await,
        Step::Telegram => steps::telegram::run(ob).await,
        Step::Group => steps::group::run(ob).await,
        Step::Link => steps::link::run(ob).await,
        Step::Verify => steps::verify::run(ob).await,
        Step::Service => steps::service::run(ob).await,
        Step::Seal => steps::seal::run(ob).await,
    };
    let r = match r {
        Ok(()) if ob.guided => guide::finished(ob, step).await,
        r => r,
    };
    ob.mark_if_needed().await;
    hand_back(&ob.paths);
    r
}

pub(crate) async fn walk(ob: &mut Onboard, mut steps: Vec<Step>) -> anyhow::Result<()> {
    let mut i = 0;
    while let Some(&step) = steps.get(i) {
        let total = steps.len();
        ui::heading(i + 1, total, step.title());
        if let Err(e) = do_step(ob, step).await {
            ui::warn(&format!("{} step failed: {e:#}", step.name()));
            // Choosing models can't be skipped.
            let must = ob.guided || step == Step::Models && ob.cfg.models.ready().is_err();
            if must || i + 1 == total || !ui::confirm("Continue with the next step?", true)? {
                anyhow::bail!(
                    "stopped at step `{}`; re-run with `karta onboard {}`",
                    step.name(),
                    step.name()
                );
            }
        } else if step == Step::Provider
            && !steps[i..].contains(&Step::Models)
            && !ob.cfg.models.missing().is_empty()
        {
            // Nothing works until the owner has chosen.
            steps.insert(i + 1, Step::Models);
        }
        i += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let fill = |ws: &Path| {
            for f in ["agents/main/agent.toml", "projects/shop/index.html"] {
                std::fs::create_dir_all(ws.join(f).parent().unwrap()).unwrap();
                std::fs::write(ws.join(f), "x").unwrap();
            }
        };
        let (inside, beside, link) = (home.join("work"), root.join("ws"), root.join("link"));
        for ws in [&home, &inside, &beside] {
            fill(ws);
        }
        std::os::unix::fs::symlink(&home, &link).unwrap();
        std::fs::write(home.join("config.toml"), "").unwrap();

        for ws in [&home, &inside, &beside, &link] {
            let all = to_hand_back(&home, Some(ws));
            let has = |p: PathBuf| {
                all.iter().any(|a| a.canonicalize().is_ok_and(|a| a == p.canonicalize().unwrap()))
            };
            assert!(has(home.join("config.toml")));
            for f in ["", "agents/main/agent.toml", "projects"] {
                assert!(has(ws.join(f)), "{} has no {f:?}: {all:?}", ws.display());
            }
            assert!(!has(ws.join("projects/shop")), "{}: {all:?}", ws.display());
        }

        // config.toml can't be read: it isn't known which folder it is.
        let all = to_hand_back(&home, None);
        assert!(all.contains(&home.join("config.toml")) && all.contains(&home.join("projects")));
        assert!(!all.iter().any(|p| p.ends_with("shop")), "{all:?}");
    }

    #[test]
    fn the_test_page_is_not_put_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let (ws, etc) = (dir.path().join("ws"), dir.path().join("etc"));
        std::fs::create_dir_all(ws.join("projects")).unwrap();
        std::fs::create_dir(&etc).unwrap();
        std::fs::write(etc.join("index.html"), "root's").unwrap();
        std::os::unix::fs::symlink(&etc, ws.join("projects/karta-hello")).unwrap();
        for _ in 0..2 {
            let page = put_page(&ws, "karta-hello", "hello").unwrap();
            assert!(page.symlink_metadata().unwrap().is_dir());
            assert_eq!(std::fs::read_to_string(page.join("index.html")).unwrap(), "hello");
        }
        assert_eq!(std::fs::read_to_string(etc.join("index.html")).unwrap(), "root's");
        assert!(!ws.join(".karta-hello").exists());
    }

    #[test]
    fn names_of_steps_keep_working() {
        for (name, step) in [("browser", Step::Browser), ("seal", Step::Seal), ("synthetic", Step::Provider)]
        {
            assert_eq!(Step::parse(name), Some(step));
        }
        assert!(Step::ALL.iter().all(|s| Step::parse(s.name()) == Some(*s)));
        assert_eq!(Step::ALL.last(), Some(&Step::Seal), "later steps would need sudo");
    }
}
