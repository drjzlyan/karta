//! Dev-server previews and diffs.
//!
//! A server preview runs the agent's dev command inside the sandbox, on a
//! port bound to localhost. The gateway passes it on (see `proxy`), so no other
//! port has to be reachable.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use karta_core::config::GatewayConfig;
use karta_net::command::{Asked, Connection};
use karta_net::policy::Previews;
use karta_tools::Sandbox;
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Child;
use tokio::sync::Mutex;

use crate::proxy::Cookies;
use crate::web::esc;

const LOG_LINES: usize = 500;

#[derive(Debug, Clone, Serialize)]
pub struct PreviewInfo {
    pub id: String,
    pub title: String,
    pub command: String,
    pub dev_port: u16,
    /// What the owner opens.
    pub url: String,
}

struct Running {
    info: PreviewInfo,
    child: Child,
    logs: Arc<Mutex<VecDeque<String>>>,
    started: Instant,
    cookies: Cookies,
    /// Its sockets; `None` where commands share this machine's network.
    connection: Option<Connection>,
}

/// Older versions gave every preview a tailnet port of its own. Close those a
/// crash left behind.
pub async fn remove_old_routes(state_dir: &Path) {
    let file = state_dir.join("previews.json");
    let Ok(text) = std::fs::read_to_string(&file) else { return };
    let old: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    for port in old["ports"].as_array().into_iter().flatten().filter_map(|p| u16::try_from(p.as_u64()?).ok())
    {
        if let Err(e) = karta_tailscale::Tailscale::system().serve_remove(port).await {
            tracing::warn!(port, "could not remove an old preview route: {e}");
        }
    }
    let _ = std::fs::remove_file(file);
}

pub struct PreviewManager {
    cfg: GatewayConfig,
    workspace: PathBuf,
    running: Mutex<HashMap<String, Running>>,
    /// Ports of the running ones, for the agents' browser.
    pub ports: Previews,
}

impl PreviewManager {
    pub fn new(cfg: GatewayConfig, workspace: PathBuf) -> Self {
        Self { cfg, workspace, running: Mutex::new(HashMap::new()), ports: Previews::default() }
    }

    /// Pretend something already listening is a preview.
    #[cfg(test)]
    pub(crate) async fn adopt(&self, id: &str, dev_port: u16) {
        let child = tokio::process::Command::new("sleep").arg("60").kill_on_drop(true).spawn().unwrap();
        let info = PreviewInfo {
            id: id.into(),
            title: id.into(),
            command: String::new(),
            dev_port,
            url: String::new(),
        };
        let r = Running {
            info,
            child,
            logs: Default::default(),
            started: Instant::now(),
            cookies: Cookies::default(),
            connection: None,
        };
        self.running.lock().await.insert(id.into(), r);
    }

    /// Where a running preview listens on this machine, and its cookies.
    pub(crate) async fn address(&self, id: &str) -> Option<(u16, Cookies)> {
        self.running.lock().await.get(id).map(|r| (r.info.dev_port, r.cookies.clone()))
    }

    pub async fn list(&self) -> Vec<PreviewInfo> {
        self.running.lock().await.values().map(|r| r.info.clone()).collect()
    }

    pub async fn logs(&self, id: &str) -> Option<Vec<String>> {
        let running = self.running.lock().await;
        let r = running.get(id)?;
        Some(r.logs.lock().await.iter().cloned().collect())
    }

    /// Start (or restart, if `id` exists) a dev server and publish it.
    #[allow(clippy::too_many_arguments)]
    pub async fn start(
        &self,
        id: &str,
        title: &str,
        command: &str,
        cwd: &Path,
        dev_port: u16,
        sandbox: &dyn Sandbox,
        asked: &Asked,
    ) -> anyhow::Result<PreviewInfo> {
        self.stop(id).await.ok();
        // Otherwise the readiness check below would find whatever is already
        // there and publish some unrelated local service on the tailnet.
        // A program that Karta is just starting can hold on to a closed port for
        // a moment, so look again before giving up.
        let since = Instant::now();
        while tokio::net::TcpStream::connect(("127.0.0.1", dev_port)).await.is_ok() {
            if since.elapsed() < Duration::from_secs(1) {
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            }
            bail!("port {dev_port} is already in use on this machine; pick another");
        }

        let ws = self.workspace.canonicalize()?;
        let env = [
            ("PORT".to_string(), dev_port.to_string()),
            ("HOST".to_string(), "127.0.0.1".to_string()),
            ("BROWSER".to_string(), "none".to_string()),
        ];
        let mut job = karta_tools::sandbox::prepare(
            sandbox,
            command,
            &ws,
            cwd,
            &env.into(),
            Some(asked),
            Some(dev_port),
        )
        .await?;
        let mut child = job.command.spawn().with_context(|| format!("starting `{command}`"))?;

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
        let listening = async || match &job.connection {
            Some(c) => c.ready().await,
            None => tokio::net::TcpStream::connect(("127.0.0.1", dev_port)).await.is_ok(),
        };
        let mut left = Duration::from_secs(90);
        loop {
            let since = Instant::now();
            if listening().await {
                break;
            }
            if let Some(status) = child.try_wait()? {
                let tail: Vec<String> = logs.lock().await.iter().rev().take(20).rev().cloned().collect();
                bail!(
                    "`{command}` exited ({status}) before listening on {dev_port}. Last output:\n{}",
                    tail.join("\n")
                );
            }
            if left.is_zero() {
                bail!("`{command}` did not start listening on 127.0.0.1:{dev_port} within 90s");
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            // The time the owner takes to answer doesn't count.
            if !asked.waiting() {
                left = left.saturating_sub(since.elapsed());
            }
        }

        // Without Tailscale, only this machine can open it anyway.
        let url = match self.cfg.tailnet_host() {
            Some(_) => format!("{}/p/{id}/", self.cfg.public_base()),
            _ => format!("http://127.0.0.1:{dev_port}/"),
        };
        let info = PreviewInfo { id: id.into(), title: title.into(), command: command.into(), dev_port, url };
        self.ports.add(dev_port);
        self.running.lock().await.insert(
            id.into(),
            Running {
                info: info.clone(),
                child,
                logs,
                started: Instant::now(),
                cookies: Cookies::default(),
                connection: job.connection,
            },
        );
        Ok(info)
    }

    pub async fn stop(&self, id: &str) -> anyhow::Result<()> {
        let Some(mut r) = self.running.lock().await.remove(id) else { bail!("no preview `{id}`") };
        self.ports.remove(r.info.dev_port);
        let _ = r.child.kill().await;
        // Its port must be free again when this returns: a restart takes the same one.
        if let Some(c) = r.connection.take() {
            c.close().await;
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
    let out = karta_tools::sandbox::run(
        sandbox,
        &script,
        ws,
        dir,
        &Default::default(),
        Duration::from_secs(60),
        None,
    )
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

#[cfg(test)]
mod tests {
    use super::*;
    use karta_net::command::Caller;
    use karta_net::policy::Policy;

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

    #[tokio::test]
    async fn one_port_for_everything() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().canonicalize().unwrap();
        // A port for the "dev server" that is only free a moment later.
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = held.local_addr().unwrap().port();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(held);
        });
        let cfg = GatewayConfig { public_host: Some("box.tail1.ts.net".into()), ..Default::default() };
        let pm = PreviewManager::new(cfg, ws.clone());
        let cmd = format!("python3 -m http.server {port} --bind 127.0.0.1");
        let sandbox = karta_tools::sandbox::Unconfined;
        let caller = Caller {
            guard: Arc::new(karta_core::guard::AllowAll),
            agent: "a".into(),
            server: None,
            why: String::new(),
        };
        let asked = Asked::new(Policy::new(Arc::default()), caller);
        let info = pm.start("app", "App", &cmd, &ws, port, &sandbox, &asked).await.unwrap();
        assert_eq!(info.url, "https://box.tail1.ts.net:8080/p/app/");
        assert_eq!(pm.address("app").await.unwrap().0, port);
        // A second preview must not adopt a port something else is using.
        let e = pm.start("b", "B", "true", &ws, port, &sandbox, &asked).await.unwrap_err();
        assert!(e.to_string().contains("already in use"));
        pm.stop("app").await.unwrap();
        assert!(pm.list().await.is_empty() && pm.address("app").await.is_none());
    }
}
