//! Dev-server previews, diffs and screenshots.
//!
//! A server preview runs the agent's dev command inside the sandbox, on a
//! port bound to localhost. It then gets its own tailnet HTTPS port
//! (`tailscale serve --https=<8081..8099> http://127.0.0.1:<dev port>`).
//! Tailscale proxies everything, WebSockets and hot reload included, and the
//! app runs at `/`, so Vite or Next don't break under a path prefix.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use async_trait::async_trait;
use karta_core::config::GatewayConfig;
use karta_tailscale::{Runner, Tailscale};
use karta_tools::Sandbox;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Child;
use tokio::sync::Mutex;

use crate::web::esc;

const LOG_LINES: usize = 500;

/// Adds and removes tailnet routes (Tailscale in production, a fake in tests).
#[async_trait]
pub trait ServeControl: Send + Sync {
    async fn add(&self, port: u16, target: &str) -> anyhow::Result<()>;
    async fn remove(&self, port: u16) -> anyhow::Result<()>;
    /// Ports already served on the tailnet (by anyone).
    async fn used_ports(&self) -> anyhow::Result<Vec<u16>>;
}

#[async_trait]
impl<R: Runner> ServeControl for Tailscale<R> {
    async fn add(&self, port: u16, target: &str) -> anyhow::Result<()> {
        self.serve_add(port, target).await
    }
    async fn remove(&self, port: u16) -> anyhow::Result<()> {
        self.serve_remove(port).await
    }
    async fn used_ports(&self) -> anyhow::Result<Vec<u16>> {
        Ok(self.serve_status().await?.routes().into_iter().map(|r| r.port).collect())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PreviewInfo {
    pub id: String,
    pub title: String,
    pub command: String,
    pub dev_port: u16,
    pub public_port: Option<u16>,
    /// What the owner opens.
    pub url: String,
    /// What the machine itself can reach (used for screenshots).
    pub local_url: String,
}

struct Running {
    info: PreviewInfo,
    child: Child,
    logs: Arc<Mutex<VecDeque<String>>>,
    started: Instant,
}

#[derive(Serialize, Deserialize, Default)]
struct Owned {
    /// Tailnet ports Karta added routes for, so stale ones can be removed after a crash.
    ports: Vec<u16>,
}

pub struct PreviewManager {
    cfg: GatewayConfig,
    state_dir: PathBuf,
    workspace: PathBuf,
    serve: Option<Arc<dyn ServeControl>>,
    running: Mutex<HashMap<String, Running>>,
}

impl PreviewManager {
    pub fn new(
        cfg: GatewayConfig,
        state_dir: PathBuf,
        workspace: PathBuf,
        serve: Option<Arc<dyn ServeControl>>,
    ) -> Self {
        Self { cfg, state_dir, workspace, serve, running: Mutex::new(HashMap::new()) }
    }

    fn owned_path(&self) -> PathBuf {
        self.state_dir.join("previews.json")
    }

    fn load_owned(&self) -> Owned {
        std::fs::read_to_string(self.owned_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save_owned(&self, o: &Owned) {
        let _ = std::fs::create_dir_all(&self.state_dir);
        let _ = std::fs::write(self.owned_path(), serde_json::to_string(o).unwrap_or_default());
    }

    /// Remove tailnet routes left behind by a previous run.
    pub async fn cleanup_stale(&self) {
        let Some(serve) = &self.serve else { return };
        let owned = self.load_owned();
        for port in &owned.ports {
            if let Err(e) = serve.remove(*port).await {
                tracing::warn!(port, "could not remove stale preview route: {e}");
            }
        }
        self.save_owned(&Owned::default());
    }

    pub async fn list(&self) -> Vec<PreviewInfo> {
        self.running.lock().await.values().map(|r| r.info.clone()).collect()
    }

    pub async fn logs(&self, id: &str) -> Option<Vec<String>> {
        let running = self.running.lock().await;
        let r = running.get(id)?;
        Some(r.logs.lock().await.iter().cloned().collect())
    }

    async fn pick_public_port(&self) -> anyhow::Result<u16> {
        let serve = self.serve.as_ref().context("no tailscale")?;
        let used = serve.used_ports().await.unwrap_or_default();
        let mine: Vec<u16> = self.running.lock().await.values().filter_map(|r| r.info.public_port).collect();
        (self.cfg.preview_ports.0..=self.cfg.preview_ports.1)
            .find(|p| !used.contains(p) && !mine.contains(p) && *p != self.cfg.public_port)
            .context("all preview ports are in use; stop a preview first")
    }

    /// Start (or restart, if `id` exists) a dev server and publish it.
    pub async fn start(
        &self,
        id: &str,
        title: &str,
        command: &str,
        cwd: &Path,
        dev_port: u16,
        sandbox: &dyn Sandbox,
    ) -> anyhow::Result<PreviewInfo> {
        self.stop(id).await.ok();
        // Otherwise the readiness check below would find whatever is already
        // there and publish some unrelated local service on the tailnet.
        if tokio::net::TcpStream::connect(("127.0.0.1", dev_port)).await.is_ok() {
            bail!("port {dev_port} is already in use on this machine; pick another");
        }

        let ws = self.workspace.canonicalize()?;
        let mut cmd = sandbox.command(command, &ws, cwd);
        let env = [
            ("PORT".to_string(), dev_port.to_string()),
            ("HOST".to_string(), "127.0.0.1".to_string()),
            ("BROWSER".to_string(), "none".to_string()),
        ];
        karta_tools::sandbox::clean_env(&mut cmd, &ws, &env.into());
        let mut child = cmd.spawn().with_context(|| format!("starting `{command}`"))?;

        let logs = Arc::new(Mutex::new(VecDeque::with_capacity(LOG_LINES)));
        for stream in [
            child.stdout.take().map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
            child.stderr.take().map(|s| Box::new(s) as _),
        ]
        .into_iter()
        .flatten()
        {
            let logs = logs.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stream).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let mut l = logs.lock().await;
                    if l.len() == LOG_LINES {
                        l.pop_front();
                    }
                    l.push_back(line);
                }
            });
        }

        // Wait for the port to accept connections (or the process to die).
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if tokio::net::TcpStream::connect(("127.0.0.1", dev_port)).await.is_ok() {
                break;
            }
            if let Some(status) = child.try_wait()? {
                let tail: Vec<String> = logs.lock().await.iter().rev().take(20).rev().cloned().collect();
                bail!(
                    "`{command}` exited ({status}) before listening on {dev_port}. Last output:\n{}",
                    tail.join("\n")
                );
            }
            if Instant::now() > deadline {
                bail!("`{command}` did not start listening on 127.0.0.1:{dev_port} within 90s");
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        let local_url = format!("http://127.0.0.1:{dev_port}/");
        let (public_port, url) = match (&self.serve, &self.cfg.public_host) {
            (Some(serve), Some(host)) if !host.is_empty() => {
                let port = self.pick_public_port().await?;
                serve.add(port, &format!("http://127.0.0.1:{dev_port}")).await?;
                let mut owned = self.load_owned();
                owned.ports.push(port);
                self.save_owned(&owned);
                (Some(port), format!("https://{host}:{port}/"))
            }
            _ => (None, local_url.clone()),
        };
        let info = PreviewInfo {
            id: id.into(),
            title: title.into(),
            command: command.into(),
            dev_port,
            public_port,
            url,
            local_url,
        };
        self.running
            .lock()
            .await
            .insert(id.into(), Running { info: info.clone(), child, logs, started: Instant::now() });
        Ok(info)
    }

    pub async fn stop(&self, id: &str) -> anyhow::Result<()> {
        let Some(mut r) = self.running.lock().await.remove(id) else { bail!("no preview `{id}`") };
        let _ = r.child.kill().await;
        if let (Some(serve), Some(port)) = (&self.serve, r.info.public_port) {
            serve.remove(port).await?;
            let mut owned = self.load_owned();
            owned.ports.retain(|p| *p != port);
            self.save_owned(&owned);
        }
        Ok(())
    }

    /// Stop previews older than `max_age`. Returns the ids stopped.
    pub async fn reap(&self, max_age: Duration) -> Vec<String> {
        let old: Vec<String> = self
            .running
            .lock()
            .await
            .iter()
            .filter(|(_, r)| r.started.elapsed() > max_age)
            .map(|(k, _)| k.clone())
            .collect();
        for id in &old {
            let _ = self.stop(id).await;
        }
        old
    }

    pub async fn stop_all(&self) {
        let ids: Vec<String> = self.running.lock().await.keys().cloned().collect();
        for id in ids {
            let _ = self.stop(&id).await;
        }
    }
}

// ---- diffs --------------------------------------------------------------

pub struct Diff {
    pub html: String,
    pub summary: String,
}

/// Run git inside the sandbox: a repository's own config can make git run
/// programs (fsmonitor, filters, external diffs), and agents can write it.
async fn git(sandbox: &dyn Sandbox, ws: &Path, dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let quoted: Vec<String> = args.iter().map(|a| format!("'{}'", a.replace('\'', "'\\''"))).collect();
    let script = format!("git -c core.fsmonitor=false -c safe.directory='*' {}", quoted.join(" "));
    let out =
        karta_tools::sandbox::run(sandbox, &script, ws, dir, &Default::default(), Duration::from_secs(60))
            .await?;
    if !out.status.success() {
        bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Render the working-tree changes of `dir` against `base` (default `HEAD`).
pub async fn render_diff(
    sandbox: &dyn Sandbox,
    ws: &Path,
    dir: &Path,
    base: &str,
    title: &str,
) -> anyhow::Result<Diff> {
    if base.starts_with('-') {
        bail!("`{base}` is not a git ref");
    }
    let git = async |args: &[&str]| git(sandbox, ws, dir, args).await;
    if git(&["rev-parse", "--is-inside-work-tree"]).await.is_err() {
        bail!(
            "{} is not a git repository; run `git init && git add -A && git commit -m start` before making changes",
            dir.display()
        );
    }
    let has_base = git(&["rev-parse", "--verify", "--quiet", base]).await.is_ok();
    let diff = if has_base {
        git(&["diff", "--no-color", "--no-ext-diff", "--no-textconv", base]).await?
    } else {
        String::new()
    };
    let stat =
        if has_base { git(&["diff", "--no-ext-diff", "--shortstat", base]).await? } else { String::new() };
    let untracked = git(&["ls-files", "--others", "--exclude-standard"]).await?;
    let untracked: Vec<&str> = untracked.lines().filter(|l| !l.is_empty()).collect();

    let mut body = format!(
        "<h2>{}</h2><p class=muted>Changes vs <code>{}</code>: {}</p>",
        esc(title),
        esc(base),
        esc(stat.trim())
    );
    if !untracked.is_empty() {
        body.push_str("<h3>New files</h3><ul>");
        for f in &untracked {
            body.push_str(&format!("<li><code>{}</code></li>", esc(f)));
        }
        body.push_str("</ul>");
    }
    body.push_str("<pre>");
    for line in diff.lines() {
        let class = if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff ") {
            ""
        } else if line.starts_with('+') {
            "add"
        } else if line.starts_with('-') {
            "del"
        } else if line.starts_with("@@") {
            "hunk"
        } else {
            ""
        };
        body.push_str(&format!("<span class='{class}'>{}</span>\n", esc(line)));
    }
    body.push_str("</pre>");
    let summary = match (stat.trim(), untracked.len()) {
        ("", 0) => "no changes".to_string(),
        (s, 0) => s.to_string(),
        ("", n) => format!("{n} new file(s)"),
        (s, n) => format!("{s}, {n} new file(s)"),
    };
    Ok(Diff { html: crate::web::page(title, &body).0, summary })
}

// ---- screenshots --------------------------------------------------------

/// Best-effort PNG screenshot with headless Chromium/Chrome. `None` if no
/// browser is installed or it fails (e.g. snap confinement under systemd).
pub async fn screenshot(url: &str) -> Option<Vec<u8>> {
    let bin = karta_tools::find_browser()?;
    let dir = std::env::temp_dir().join(format!("karta-shot-{}", crate::short_id()));
    let out = dir.join("shot.png");
    let run = tokio::process::Command::new(bin)
        .args([
            "--headless=new",
            "--disable-gpu",
            "--hide-scrollbars",
            "--no-first-run",
            "--window-size=1280,800",
            "--virtual-time-budget=4000",
        ])
        .arg(format!("--user-data-dir={}", dir.join("profile").display()))
        .arg(format!("--screenshot={}", out.display()))
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status();
    let _ = tokio::time::timeout(Duration::from_secs(30), run).await;
    let bytes = tokio::fs::read(&out).await.ok();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn diff_lists_changes_and_new_files() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let run =
            |args: &[&str]| std::process::Command::new("git").arg("-C").arg(d).args(args).output().unwrap();
        run(&["init", "-q"]);
        run(&["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "start"]);
        std::fs::write(d.join("a.txt"), "one\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "-m", "a"]);
        std::fs::write(d.join("a.txt"), "two\n").unwrap();
        std::fs::write(d.join("new.txt"), "x").unwrap();
        let diff = render_diff(&karta_tools::sandbox::Unconfined, d, d, "HEAD", "test").await.unwrap();
        assert!(diff.html.contains("<span class='add'>+two</span>"), "{}", diff.html);
        assert!(diff.html.contains("new.txt"));
        assert!(diff.summary.contains("1 new file"), "{}", diff.summary);

        let nogit = tempfile::tempdir().unwrap();
        assert!(
            render_diff(&karta_tools::sandbox::Unconfined, nogit.path(), nogit.path(), "HEAD", "x")
                .await
                .is_err()
        );
    }

    struct FakeServe(Mutex<Vec<String>>);
    #[async_trait]
    impl ServeControl for FakeServe {
        async fn add(&self, port: u16, target: &str) -> anyhow::Result<()> {
            self.0.lock().await.push(format!("add {port} {target}"));
            Ok(())
        }
        async fn remove(&self, port: u16) -> anyhow::Result<()> {
            self.0.lock().await.push(format!("rm {port}"));
            Ok(())
        }
        async fn used_ports(&self) -> anyhow::Result<Vec<u16>> {
            Ok(vec![8080, 8081])
        }
    }

    #[tokio::test]
    async fn server_preview_gets_own_tailnet_port_and_is_cleaned_up() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        // Find a free local port for the "dev server".
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        // A program another test is just starting can hold on to it for a moment.
        for _ in 0..100 {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let serve = Arc::new(FakeServe(Mutex::new(vec![])));
        let cfg = GatewayConfig { public_host: Some("box.tail1.ts.net".into()), ..Default::default() };
        let pm = PreviewManager::new(cfg, dir.path().join("state"), ws.clone(), Some(serve.clone()));
        let cmd = format!("python3 -m http.server {port} --bind 127.0.0.1");
        let info = pm
            .start("app", "App", &cmd, &ws.canonicalize().unwrap(), port, &karta_tools::sandbox::Unconfined)
            .await
            .unwrap();
        assert_eq!(info.public_port, Some(8082)); // 8080/8081 taken
        assert_eq!(info.url, "https://box.tail1.ts.net:8082/");
        assert_eq!(pm.list().await.len(), 1);
        // A second preview must not adopt a port something else is using.
        let e = pm
            .start("b", "B", "true", &ws.canonicalize().unwrap(), port, &karta_tools::sandbox::Unconfined)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("already in use"));
        pm.stop("app").await.unwrap();
        assert_eq!(
            *serve.0.lock().await,
            vec![format!("add 8082 http://127.0.0.1:{port}"), "rm 8082".to_string()]
        );
        assert!(pm.list().await.is_empty());
    }
}
