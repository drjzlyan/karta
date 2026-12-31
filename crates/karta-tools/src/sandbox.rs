//! Process sandboxing for everything the model runs.
//!
//! - Linux with a working `bwrap`: [`Bubblewrap`]. Commands run in fresh
//!   namespaces with no capabilities, a read-only system, the workspace as the
//!   only writable directory, a private `/tmp`, and a seccomp filter that blocks
//!   kernel interfaces no build tool needs. Of `~/.karta`, only `projects/` and
//!   `skills/` are mounted, so commands can't see the vault or the config. They
//!   have no network of their own: all they reach is Karta's proxy, which asks
//!   the owner about new sites.
//! - Anywhere else: [`Unconfined`]. It only sets the working directory, so
//!   callers must ask for approval before every command.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use karta_core::config::{Commands, NetworkConfig};
use karta_core::guard::{Action, Decision, Guard};
use karta_net::command::{Asked, Caller, Connection, within};
use karta_net::policy::Policy;
use tokio::process::Command;

pub trait Sandbox: Send + Sync {
    fn name(&self) -> &'static str;
    /// True if the sandbox actually isolates the filesystem.
    fn isolated(&self) -> bool;
    /// Where to put the sockets of commands, if those have no network of their own.
    fn sockets(&self) -> Option<&Path> {
        None
    }
    /// Build a command that runs `script` with `/bin/sh -c` inside the sandbox.
    fn command(&self, script: &str, workspace: &Path, cwd: &Path, link: Option<&Link>) -> Command;
}

/// A command's only way out of a sandbox without a network.
#[derive(Debug, Clone)]
pub struct Link {
    /// A folder for this command alone, where Karta listens (see `karta_net::command`).
    pub sockets: PathBuf,
    /// The port of a server in the command that Karta passes visitors to.
    pub inbound: Option<u16>,
}

/// A command ready to start. Keep `connection` for as long as it runs.
pub struct Job {
    pub command: Command,
    pub connection: Option<Connection>,
}

/// Prepare `script`. `asked` decides what it may reach; without it, nothing.
/// (Where commands share this machine's network, that can't be enforced.)
pub async fn prepare(
    sandbox: &dyn Sandbox,
    script: &str,
    workspace: &Path,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    asked: Option<&Asked>,
    inbound: Option<u16>,
) -> anyhow::Result<Job> {
    let connection = match (sandbox.sockets(), asked) {
        (Some(base), Some(asked)) => Some(Connection::open(base, asked.clone(), inbound).await?),
        _ => None,
    };
    let link = connection.as_ref().map(|c| Link { sockets: c.dir().into(), inbound });
    let mut command = sandbox.command(script, workspace, cwd, link.as_ref());
    clean_env(&mut command, workspace, env);
    Ok(Job { command, connection })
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

/// Run `script` to completion inside the sandbox. Time the owner takes to answer
/// a question about a site doesn't count.
pub async fn run(
    sandbox: &dyn Sandbox,
    script: &str,
    workspace: &Path,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    timeout: Duration,
    asked: Option<&Asked>,
) -> anyhow::Result<std::process::Output> {
    let ws = workspace.canonicalize()?;
    let mut job = prepare(sandbox, script, &ws, cwd, env, asked, None).await?;
    let child = job.command.spawn().with_context(|| format!("spawning via {}", sandbox.name()))?;
    match within(timeout, asked, child.wait_with_output()).await {
        Some(r) => Ok(r?),
        None => bail!("command timed out after {}s (it was killed)", timeout.as_secs()),
    }
}

/// Try to get out of the sandbox, for `karta doctor`. Returns what a command can
/// reach besides Karta's proxy; empty is good. Needs `sockets()`.
pub async fn find_ways_out(sandbox: &dyn Sandbox) -> anyhow::Result<Vec<String>> {
    struct No;
    #[async_trait::async_trait]
    impl Guard for No {
        async fn check(&self, _: &Action) -> Decision {
            Decision::Deny("this is only a test".into())
        }
    }
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = server.local_addr()?.port();
    let caller = Caller { guard: Arc::new(No), agent: "doctor".into(), server: None, why: String::new() };
    let asked = Asked::new(Policy::new(Arc::default()), caller);
    let dir = std::env::temp_dir().join(format!("karta-doctor-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir(&dir)?;
    // `.invalid` never exists, and the answer is no before anyone looks it up.
    let script = format!(
        r#"exec bash -c '
v6() {{ [ -r /proc/net/ipv6_route ] && while read -r _ _ _ _ _ _ _ _ _ dev; do echo $dev; done < /proc/net/ipv6_route; }}
echo "routes:" $( (tail -n +2 /proc/net/route | cut -f1; v6) | sort -u)
try() {{ timeout 3 bash -c "exec 3<>/dev/tcp/$1/$2" 2>/dev/null && echo "reached: $3"; }}
try 127.0.0.1 {port} "this machine"
try 1.1.1.1 443 "the internet"
exec 3<>/dev/tcp/127.0.0.1/{RELAY_PORT} && printf "CONNECT karta.invalid:443 HTTP/1.1\r\nHost: karta.invalid:443\r\n\r\n" >&3
read -r -t 5 answer <&3; echo "proxy: $answer"'"#,
        RELAY_PORT = karta_net::relay::PORT,
    );
    let out = run(
        sandbox,
        &script,
        &dir,
        &dir.canonicalize()?,
        &BTreeMap::new(),
        Duration::from_secs(20),
        Some(&asked),
    )
    .await;
    let _ = std::fs::remove_dir_all(&dir);
    let out = out?;
    let visited = tokio::time::timeout(Duration::from_millis(50), server.accept()).await.is_ok();
    ways_out(&String::from_utf8_lossy(&out.stdout), visited)
}

/// `visited`: something reached the server on this machine.
fn ways_out(report: &str, visited: bool) -> anyhow::Result<Vec<String>> {
    let line = |start: &'static str| report.lines().filter_map(move |l| l.strip_prefix(start)).map(str::trim);
    // Not the devices: Linux puts unused tunnels (`tunl0`, `sit0`) in every new network.
    let routes = line("routes:").next().context("the test command didn't run")?;
    let mut found: Vec<String> = line("reached:").map(String::from).collect();
    if visited && !found.iter().any(|f| f == "this machine") {
        found.push("this machine".into());
    }
    let other: Vec<&str> = routes.split(' ').filter(|n| !n.is_empty() && *n != "lo").collect();
    if !other.is_empty() {
        found.push(format!("the network ({})", other.join(", ")));
    }
    // Otherwise a sandbox in which nothing works would look safe.
    if found.is_empty() && !line("proxy:").any(|a| a.contains(" 403")) {
        bail!("commands can't reach Karta's proxy either");
    }
    Ok(found)
}

pub struct Unconfined;

impl Sandbox for Unconfined {
    fn name(&self) -> &'static str {
        "none"
    }
    fn isolated(&self) -> bool {
        false
    }
    fn command(&self, script: &str, _workspace: &Path, cwd: &Path, _link: Option<&Link>) -> Command {
        let mut c = Command::new("/bin/sh");
        c.arg("-c").arg(script).current_dir(cwd);
        c
    }
}

/// What a sandboxed command can reach.
#[derive(Debug, Clone, Default)]
pub enum Network {
    /// Only what the owner approves, through Karta. Holds the `karta` binary,
    /// which runs as the relay inside the sandbox.
    Approved { relay: PathBuf },
    /// Everything this machine can reach (`commands = "open"` in config.toml).
    #[default]
    Shared,
}

impl Network {
    pub fn from_config(cfg: &NetworkConfig) -> anyhow::Result<Self> {
        Ok(match cfg.commands {
            Commands::Approved => Self::Approved { relay: std::env::current_exe()? },
            Commands::Open => Self::Shared,
        })
    }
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
    /// Where commands' sockets go.
    pub sockets: PathBuf,
}

impl Bubblewrap {
    /// The bwrap arguments, separate so they can be tested on any OS.
    pub fn args(&self, workspace: &Path, cwd: &Path, link: Option<&Link>) -> Vec<String> {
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
        if let (Network::Approved { relay }, Some(link)) = (&self.network, link) {
            a.extend(["--ro-bind".into(), relay.display().to_string(), RELAY.into()]);
            // Read-only, or the command could put a link to another program's socket there.
            a.extend(["--ro-bind".into(), link.sockets.display().to_string(), SOCKETS.into()]);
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
    fn argv(
        &self,
        workspace: &Path,
        cwd: &Path,
        argv: &[&str],
        link: Option<&Link>,
    ) -> (PathBuf, Vec<String>) {
        let mut inner = self.args(workspace, cwd, link);
        inner.push("--".into());
        if let (Network::Approved { .. }, Some(link)) = (&self.network, link) {
            inner.extend([RELAY, "sandbox-relay"].map(String::from));
            if let Some(port) = link.inbound {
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
        // With the relay too: it is part of what has to work.
        std::fs::create_dir_all(&self.sockets)?;
        let link = Link { sockets: self.sockets.clone(), inbound: None };
        let (prog, args) = self.argv(&dir, &dir, &["/bin/true"], Some(&link));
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
    fn sockets(&self) -> Option<&Path> {
        matches!(self.network, Network::Approved { .. }).then_some(&self.sockets)
    }
    fn command(&self, script: &str, workspace: &Path, cwd: &Path, link: Option<&Link>) -> Command {
        let (prog, args) = self.argv(workspace, cwd, &["/bin/sh", "-c", script], link);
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
/// `state_dir` is where the compiled seccomp filter and commands' sockets go.
/// If `network` can't be set up there is no sandbox at all: falling back to a
/// shared network would open every site without anyone noticing.
#[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
pub fn detect_sandbox(state_dir: &Path, read_only: &[PathBuf], network: Network) -> Arc<dyn Sandbox> {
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
            network,
            sockets: state_dir.join("net").join(std::process::id().to_string()),
        };
        remove_old_sockets(&state_dir.join("net"));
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

/// Folders of processes that are gone. `karta doctor` runs next to the service,
/// so each process has its own.
#[cfg(target_os = "linux")]
fn remove_old_sockets(all: &Path) {
    for dir in std::fs::read_dir(all).into_iter().flatten().flatten() {
        if !Path::new("/proc").join(dir.file_name()).exists() {
            let _ = std::fs::remove_dir_all(dir.path());
        }
    }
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
    fn the_doctor_reads_the_test_command() {
        let good = "routes: lo\nproxy: HTTP/1.1 403 Forbidden\r\n";
        assert!(ways_out(good, false).unwrap().is_empty());
        assert_eq!(ways_out(good, true).unwrap(), ["this machine"]);
        let open = "routes: eth0 lo tailscale0\nreached: this machine\nreached: the internet\nproxy: \n";
        let found = ways_out(open, true).unwrap();
        assert_eq!(found, ["this machine", "the internet", "the network (eth0, tailscale0)"]);
        // Nothing works, or it didn't run: not a pass.
        assert!(ways_out("routes:\nproxy: \n", false).is_err());
        assert!(ways_out("", false).is_err());
    }

    #[test]
    fn bwrap_binds_only_the_workspace_writable() {
        let b = Bubblewrap {
            bwrap: "/usr/bin/bwrap".into(),
            read_only: vec!["/w/skills".into()],
            seccomp: Some("/s/f.bpf".into()),
            disable_userns: true,
            ..Default::default()
        };
        let a = b.args(Path::new("/w/projects"), Path::new("/w/projects/p"), None).join(" ");
        assert_eq!(a.matches("--bind ").count(), 1);
        assert!(a.contains("--bind /w/projects /w/projects"));
        assert!(a.contains("--ro-bind-try /w/skills /w/skills"));
        assert!(a.contains("--chdir /w/projects/p") && a.contains("--unshare-all"));
        let (prog, argv) = b.argv(Path::new("/w"), Path::new("/w"), &["/bin/true"], None);
        assert_eq!(prog, Path::new("/bin/sh"));
        assert_eq!(argv[2], "/s/f.bpf");
        assert_eq!(argv.last().unwrap(), "/bin/true");
    }

    #[test]
    fn the_relay_is_the_only_way_out() {
        let b = Bubblewrap {
            bwrap: "/usr/bin/bwrap".into(),
            network: Network::Approved { relay: "/opt/karta".into() },
            ..Default::default()
        };
        let line = |b: &Bubblewrap, link: Option<&Link>| {
            b.argv(Path::new("/w"), Path::new("/w"), &["/bin/true"], link).1.join(" ")
        };
        let link = Link { sockets: "/s/run1".into(), inbound: Some(5173) };
        let a = line(&b, Some(&link));
        assert!(!a.contains("--share-net"));
        assert!(a.contains("--ro-bind /opt/karta /run/karta/relay"));
        assert!(a.contains("--ro-bind /s/run1 /run/karta/sockets"));
        assert!(a.contains("--setenv HTTPS_PROXY http://127.0.0.1:61080"));
        assert!(a.ends_with("-- /run/karta/relay sandbox-relay --inbound 5173 -- /bin/true"));
        // No link: nothing to reach at all. Shared: only when the owner chose it.
        let a = line(&b, None);
        assert!(!a.contains("--share-net") && !a.contains("relay"));
        assert!(line(&Bubblewrap::default(), None).contains("--share-net"));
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
        let sb = detect_sandbox(&home, &[], Network::Shared);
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
                None,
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

    /// A new install has the vault, the agents and their projects in one folder.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn one_folder_hides_the_vault_too() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap().join(".karta");
        let (ws, skills) = (home.join("projects"), home.join("skills"));
        let hidden = ["vault.key", "config.toml", "sites.toml", "agents/main/SOUL.md"];
        for f in hidden.into_iter().chain(["skills/s/SKILL.md", "projects/p/a.txt"]) {
            std::fs::create_dir_all(home.join(f).parent().unwrap()).unwrap();
            std::fs::write(home.join(f), "k").unwrap();
        }
        let sb = detect_sandbox(&home.join("state"), std::slice::from_ref(&skills), Network::Shared);
        if !sb.isolated() {
            assert!(std::env::var_os("KARTA_REQUIRE_SANDBOX").is_none(), "bubblewrap must work here");
            return;
        }
        let works = async |script: String| {
            let limit = Duration::from_secs(20);
            run(sb.as_ref(), &script, &ws, &ws, &BTreeMap::new(), limit, None).await.unwrap().status.success()
        };
        for f in hidden {
            assert!(!works(format!("cat {}/{f}", home.display())).await, "{f}");
            assert!(!works(format!("cat ../{f}")).await, "../{f}");
        }
        assert!(works("cat p/a.txt ../skills/s/SKILL.md && touch p/b.txt".into()).await);
        assert!(!works("touch ../skills/s/x".into()).await);
    }
}
