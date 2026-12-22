//! Process sandboxing for the shell tool.
//!
//! - Linux with `bwrap` on PATH: [`Bubblewrap`]. Commands run in fresh
//!   namespaces with a read-only system, the workspace as the only writable
//!   directory, and a private `/tmp`. `~/.karta` (vault, config) is not
//!   mounted, so commands can't see it. Network is shared so dev servers and
//!   package installs work.
//! - Anywhere else: [`Unconfined`]. It only sets the working directory, so
//!   the shell tool marks every command as needing approval.
//!
//! TODO (Phase 6 hardening): add a Landlock + seccomp profile on top of bwrap.

use std::path::Path;

use tokio::process::Command;

pub trait Sandbox: Send + Sync {
    fn name(&self) -> &'static str;
    /// True if the sandbox actually isolates the filesystem.
    fn isolated(&self) -> bool;
    /// Build a command that runs `script` with `/bin/sh -c` inside the sandbox.
    fn command(&self, script: &str, workspace: &Path, cwd: &Path) -> Command;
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

pub struct Bubblewrap {
    pub bwrap: std::path::PathBuf,
}

impl Bubblewrap {
    /// The bwrap arguments, separate so they can be tested on any OS.
    pub fn args(workspace: &Path, cwd: &Path) -> Vec<String> {
        let ws = workspace.display().to_string();
        let mut a: Vec<String> = [
            "--die-with-parent",
            "--new-session",
            "--unshare-all",
            "--share-net",
            "--ro-bind",
            "/usr",
            "/usr",
            "--ro-bind-try",
            "/lib",
            "/lib",
            "--ro-bind-try",
            "/lib64",
            "/lib64",
            "--ro-bind-try",
            "/bin",
            "/bin",
            "--ro-bind-try",
            "/sbin",
            "/sbin",
            "--ro-bind-try",
            "/etc/alternatives",
            "/etc/alternatives",
            "--ro-bind-try",
            "/etc/ssl",
            "/etc/ssl",
            "--ro-bind-try",
            "/etc/ca-certificates",
            "/etc/ca-certificates",
            "--ro-bind-try",
            "/etc/resolv.conf",
            "/etc/resolv.conf",
            "--ro-bind-try",
            "/etc/hosts",
            "/etc/hosts",
            "--ro-bind-try",
            "/etc/passwd",
            "/etc/passwd",
            "--ro-bind-try",
            "/etc/group",
            "/etc/group",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--tmpfs",
            "/tmp",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        a.extend(["--bind".into(), ws.clone(), ws.clone()]);
        a.extend(["--setenv".into(), "HOME".into(), ws]);
        a.extend(["--chdir".into(), cwd.display().to_string()]);
        a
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
        let mut c = Command::new(&self.bwrap);
        c.args(Self::args(workspace, cwd))
            .arg("--")
            .arg("/bin/sh")
            .arg("-c")
            .arg(script);
        c
    }
}

/// Use bubblewrap on Linux when it's installed; otherwise fall back to [`Unconfined`].
///
/// bwrap being on PATH isn't enough: Ubuntu's AppArmor rules for user
/// namespaces, or systemd hardening, can stop it from working. So it is run
/// once with the real arguments, and Karta only uses it if that run succeeds.
pub fn detect_sandbox() -> std::sync::Arc<dyn Sandbox> {
    #[cfg(target_os = "linux")]
    if let Some(bwrap) = which("bwrap") {
        match probe_bwrap(&bwrap) {
            Ok(()) => return std::sync::Arc::new(Bubblewrap { bwrap }),
            Err(e) => tracing::warn!(
                "bubblewrap found but not usable ({e}); shell commands will need approval"
            ),
        }
    }
    std::sync::Arc::new(Unconfined)
}

#[cfg(target_os = "linux")]
fn probe_bwrap(bwrap: &Path) -> anyhow::Result<()> {
    let dir = std::env::temp_dir();
    let out = std::process::Command::new(bwrap)
        .args(Bubblewrap::args(&dir, &dir))
        .args(["--", "/bin/true"])
        .output()?;
    if out.status.success() {
        Ok(())
    } else {
        anyhow::bail!("{}", String::from_utf8_lossy(&out.stderr).trim())
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn which(bin: &str) -> Option<std::path::PathBuf> {
    std::env::var_os("PATH")?
        .to_str()?
        .split(':')
        .map(|d| Path::new(d).join(bin))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bwrap_args_bind_only_workspace_rw() {
        let a = Bubblewrap::args(Path::new("/w"), Path::new("/w/p"));
        let joined = a.join(" ");
        assert!(joined.contains("--bind /w /w"));
        assert!(joined.contains("--chdir /w/p"));
        assert!(joined.contains("--unshare-all"));
        assert!(!joined.contains(".karta"));
    }
}
