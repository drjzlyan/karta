//! Process sandboxing for everything the model runs.
//!
//! - Linux with a working `bwrap`: [`Bubblewrap`]. Commands run in fresh
//!   namespaces with no capabilities, a read-only system, the workspace as the
//!   only writable directory, a private `/tmp`, and a seccomp filter that blocks
//!   kernel interfaces no build tool needs. `~/.karta` (vault, config) is not
//!   mounted, so commands can't see it. Network is shared so dev servers and
//!   package installs work; that means commands can also reach services on
//!   localhost.
//! - Anywhere else: [`Unconfined`]. It only sets the working directory, so
//!   callers must ask for approval before every command.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use tokio::process::Command;

pub trait Sandbox: Send + Sync {
    fn name(&self) -> &'static str;
    /// True if the sandbox actually isolates the filesystem.
    fn isolated(&self) -> bool;
    /// Build a command that runs `script` with `/bin/sh -c` inside the sandbox.
    fn command(&self, script: &str, workspace: &Path, cwd: &Path) -> Command;
}

/// Give a sandboxed command a clean environment: nothing from the daemon leaks in.
pub fn clean_env(cmd: &mut Command, home: &Path, env: &BTreeMap<String, String>) {
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into()))
        .env("HOME", home)
        .env("LANG", "C.UTF-8")
        .env("TERM", "dumb")
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
}

/// Run `script` to completion inside the sandbox.
pub async fn run(
    sandbox: &dyn Sandbox,
    script: &str,
    workspace: &Path,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    timeout: Duration,
) -> anyhow::Result<std::process::Output> {
    let ws = workspace.canonicalize()?;
    let mut cmd = sandbox.command(script, &ws, cwd);
    clean_env(&mut cmd, &ws, env);
    let child = cmd.spawn().with_context(|| format!("spawning via {}", sandbox.name()))?;
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(r) => Ok(r?),
        Err(_) => bail!("command timed out after {}s (it was killed)", timeout.as_secs()),
    }
}

pub struct Unconfined;

impl Sandbox for Unconfined {
    fn name(&self) -> &'static str {
        "none"
    }
    fn isolated(&self) -> bool {
        false
    }
    fn command(&self, script: &str, _workspace: &Path, cwd: &Path) -> Command {
        let mut c = Command::new("/bin/sh");
        c.arg("-c").arg(script).current_dir(cwd);
        c
    }
}

/// What a sandboxed command can reach.
#[derive(Debug, Clone, Default)]
pub enum Network {
    /// Everything this machine can reach.
    #[default]
    Shared,
    /// Only Karta, through `out.sock` in `sockets`.
    Private {
        /// The `karta` binary, which runs as the relay inside the sandbox.
        relay: PathBuf,
        /// A directory for this command alone: Karta listens on `out.sock`, the relay on `in.sock`.
        /// The command can replace `in.sock`, also with a link to another socket on this
        /// machine, so Karta must not simply connect to that path.
        sockets: PathBuf,
        /// The port of a server in the command that Karta may reach through `in.sock`.
        inbound: Option<u16>,
    },
}

const RELAY: &str = "/run/karta/relay";
/// Where `sockets` is inside the sandbox.
pub const SOCKETS: &str = "/run/karta/sockets";

#[derive(Debug, Clone, Default)]
pub struct Bubblewrap {
    pub bwrap: PathBuf,
    /// Extra read-only directories (e.g. skills, so their scripts can run).
    pub read_only: Vec<PathBuf>,
    /// Compiled seccomp filter, passed to bwrap on a file descriptor.
    pub seccomp: Option<PathBuf>,
    /// `--disable-userns` (bwrap 0.8+): no nested user namespaces.
    pub disable_userns: bool,
    pub network: Network,
}

impl Bubblewrap {
    /// The bwrap arguments, separate so they can be tested on any OS.
    pub fn args(&self, workspace: &Path, cwd: &Path) -> Vec<String> {
        let mut a = ["--die-with-parent", "--new-session", "--unshare-all"].map(String::from).to_vec();
        if matches!(self.network, Network::Shared) {
            a.push("--share-net".into());
        }
        a.extend(["--cap-drop", "ALL"].map(String::from));
        if self.disable_userns {
            a.extend(["--unshare-user".into(), "--disable-userns".into()]);
        }
        a.extend(["--ro-bind", "/usr", "/usr"].map(String::from));
        for p in [
            "/lib",
            "/lib64",
            "/bin",
            "/sbin",
            "/opt",
            "/etc/alternatives",
            "/etc/ssl",
            "/etc/ca-certificates",
            "/etc/pki",
            "/etc/fonts",
            "/etc/ld.so.cache",
            "/etc/localtime",
            "/etc/nsswitch.conf",
            "/etc/resolv.conf",
            "/etc/hosts",
            "/etc/passwd",
            "/etc/group",
        ] {
            a.extend(["--ro-bind-try".into(), p.into(), p.into()]);
        }
        a.extend(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"].map(String::from));
        for d in &self.read_only {
            let d = d.display().to_string();
            a.extend(["--ro-bind-try".into(), d.clone(), d]);
        }
        let ws = workspace.display().to_string();
        a.extend(["--bind".into(), ws.clone(), ws.clone()]);
        a.extend(["--setenv".into(), "HOME".into(), ws]);
        if let Network::Private { relay, sockets, .. } = &self.network {
            a.extend(["--ro-bind".into(), relay.display().to_string(), RELAY.into()]);
            a.extend(["--bind".into(), sockets.display().to_string(), SOCKETS.into()]);
            let proxy = format!("http://127.0.0.1:{}", karta_net::relay::PORT);
            for name in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
                a.extend(["--setenv".into(), name.into(), proxy.clone()]);
            }
            a.extend(["--setenv", "NODE_USE_ENV_PROXY", "1"].map(String::from));
            a.extend(["--setenv", "NO_PROXY", "localhost,127.0.0.1,::1"].map(String::from));
        }
        a.extend(["--chdir".into(), cwd.display().to_string()]);
        a
    }

    /// Program and arguments that run `argv` inside the sandbox.
    fn argv(&self, workspace: &Path, cwd: &Path, argv: &[&str]) -> (PathBuf, Vec<String>) {
        let mut inner = self.args(workspace, cwd);
        inner.push("--".into());
        if let Network::Private { inbound, .. } = &self.network {
            inner.extend([RELAY, "sandbox-relay"].map(String::from));
            if let Some(port) = inbound {
                inner.extend(["--inbound".into(), port.to_string()]);
            }
            inner.push("--".into());
        }
        inner.extend(argv.iter().map(|s| s.to_string()));
        let Some(filter) = &self.seccomp else {
            return (self.bwrap.clone(), inner);
        };
        // bwrap reads the filter from an inherited fd; a tiny shell opens it.
        let mut full: Vec<String> = vec![
            "-c".into(),
            r#"exec 9<"$0" && exec "$@""#.into(),
            filter.display().to_string(),
            self.bwrap.display().to_string(),
            "--seccomp".into(),
            "9".into(),
        ];
        full.append(&mut inner);
        ("/bin/sh".into(), full)
    }

    #[cfg(target_os = "linux")]
    fn probe(&self) -> anyhow::Result<()> {
        let dir = std::env::temp_dir();
        let (prog, args) = self.argv(&dir, &dir, &["/bin/true"]);
        let out = std::process::Command::new(prog).args(args).output()?;
        if !out.status.success() {
            bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }
}

impl Sandbox for Bubblewrap {
    fn name(&self) -> &'static str {
        "bubblewrap"
    }
    fn isolated(&self) -> bool {
        true
    }
    fn command(&self, script: &str, workspace: &Path, cwd: &Path) -> Command {
        let (prog, args) = self.argv(workspace, cwd, &["/bin/sh", "-c", script]);
        let mut c = Command::new(prog);
        c.args(args);
        c
    }
}

/// Use bubblewrap on Linux when it works; otherwise fall back to [`Unconfined`].
///
/// bwrap being on PATH isn't enough: Ubuntu's AppArmor rules for user
/// namespaces, or systemd hardening, can stop it from working. So it is run
/// once with the real arguments, dropping optional hardening that this
/// version or kernel doesn't support.
///
/// `state_dir` is where the compiled seccomp filter is written.
#[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
pub fn detect_sandbox(state_dir: &Path, read_only: &[PathBuf]) -> Arc<dyn Sandbox> {
    #[cfg(target_os = "linux")]
    if let Some(bwrap) = which("bwrap") {
        let seccomp = match crate::seccomp::write_filter(&state_dir.join("seccomp.bpf")) {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::warn!("no seccomp filter: {e:#}");
                None
            }
        };
        let full = Bubblewrap {
            bwrap,
            read_only: read_only.to_vec(),
            seccomp,
            disable_userns: true,
            network: Network::Shared,
        };
        let candidates = [
            full.clone(),
            Bubblewrap { disable_userns: false, ..full.clone() },
            Bubblewrap { disable_userns: false, seccomp: None, ..full },
        ];
        let mut last = String::new();
        for c in candidates {
            match c.probe() {
                Ok(()) => {
                    if c.seccomp.is_none() {
                        tracing::warn!("sandbox runs without a seccomp filter: {last}");
                    }
                    return Arc::new(c);
                }
                Err(e) => last = e.to_string(),
            }
        }
        tracing::warn!("bubblewrap found but not usable ({last}); shell commands will need approval");
    }
    Arc::new(Unconfined)
}

pub fn which(bin: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(bin)).find(|p| p.is_file())
}

/// Chrome or Chromium, preferring builds that work inside the service (a snap doesn't).
pub fn find_browser() -> Option<PathBuf> {
    let mac = PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome");
    ["google-chrome-stable", "google-chrome", "chromium", "chromium-browser"]
        .iter()
        .find_map(|b| which(b))
        .or_else(|| mac.is_file().then_some(mac))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bwrap_binds_only_the_workspace_writable() {
        let b = Bubblewrap {
            bwrap: "/usr/bin/bwrap".into(),
            read_only: vec!["/w/skills".into()],
            seccomp: Some("/s/f.bpf".into()),
            disable_userns: true,
            ..Default::default()
        };
        let a = b.args(Path::new("/w/projects"), Path::new("/w/projects/p")).join(" ");
        assert_eq!(a.matches("--bind ").count(), 1);
        assert!(a.contains("--bind /w/projects /w/projects"));
        assert!(a.contains("--ro-bind-try /w/skills /w/skills"));
        assert!(a.contains("--chdir /w/projects/p") && a.contains("--unshare-all"));
        let (prog, argv) = b.argv(Path::new("/w"), Path::new("/w"), &["/bin/true"]);
        assert_eq!(prog, Path::new("/bin/sh"));
        assert_eq!(argv[2], "/s/f.bpf");
        assert_eq!(argv.last().unwrap(), "/bin/true");
    }

    #[test]
    fn a_private_network_starts_the_relay() {
        let b = Bubblewrap {
            bwrap: "/usr/bin/bwrap".into(),
            network: Network::Private {
                relay: "/opt/karta".into(),
                sockets: "/s/run1".into(),
                inbound: Some(5173),
            },
            ..Default::default()
        };
        let (_, argv) = b.argv(Path::new("/w"), Path::new("/w"), &["/bin/true"]);
        let a = argv.join(" ");
        assert!(!a.contains("--share-net"));
        assert!(a.contains("--ro-bind /opt/karta /run/karta/relay"));
        assert!(a.contains("--bind /s/run1 /run/karta/sockets"));
        assert!(a.contains("--setenv HTTPS_PROXY http://127.0.0.1:61080"));
        assert!(a.ends_with("-- /run/karta/relay sandbox-relay --inbound 5173 -- /bin/true"));
    }

    /// Runs only where bubblewrap works (the Linux CI container, your server).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn sandbox_hides_everything_but_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let (ws, home) = (dir.path().join("ws"), dir.path().join("home"));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("vault.key"), "k").unwrap();
        let sb = detect_sandbox(&home, &[]);
        if !sb.isolated() {
            assert!(std::env::var_os("KARTA_REQUIRE_SANDBOX").is_none(), "bubblewrap must work here");
            return;
        }
        let sh = async |script: String| {
            let o = run(
                sb.as_ref(),
                &script,
                &ws,
                &ws.canonicalize().unwrap(),
                &BTreeMap::new(),
                Duration::from_secs(20),
            )
            .await
            .unwrap();
            (
                o.status.success(),
                format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)),
            )
        };
        assert!(sh("echo hi > f && cat f".into()).await.0);
        assert!(ws.join("f").is_file());
        assert!(!sh(format!("cat {}/vault.key", home.display())).await.0);
        assert!(!sh("touch /usr/x".into()).await.0);
        assert!(!sh("ls /root /home/* ".into()).await.0);
        // seccomp: kernel keyring is refused, ordinary process creation isn't.
        let (ok, out) = sh("grep Seccomp: /proc/self/status; (echo child) | cat".into()).await;
        assert!(ok && out.contains("child"), "{out}");
        assert!(out.contains("Seccomp:\t2"), "{out}");
    }
}
