//! Install the always-on systemd service.

use std::sync::atomic::Ordering;
use std::time::Duration;

use super::which;
use crate::status::NotWanted;
use crate::{Onboard, ui};

/// Where the service is installed.
pub const UNIT_PATH: &str = "/etc/systemd/system/karta.service";
const PROGRAM: &str = "/usr/local/bin/karta";

pub fn unit(user: &str, home: &str, workspace: &str, exec: &str, sealed: bool) -> String {
    // One path if the workspace is the Karta folder or really in it.
    let real = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| p.into());
    let beside = !real(workspace).starts_with(real(home));
    let more = if beside { format!(" -{workspace}") } else { String::new() };
    format!(
        "[Unit]\nDescription=Karta always-on agent\nAfter=network-online.target tailscaled.service\nWants=network-online.target\n\n\
         [Service]\nUser={user}\nEnvironment=KARTA_HOME={home}\n{cred}ExecStart={exec} run\nRestart=always\nRestartSec=5\nTimeoutStopSec=30\n\
         NoNewPrivileges=yes\nProtectSystem=strict\nReadWritePaths={home}{more}\nPrivateTmp=yes\nUMask=0077\n\n\
         [Install]\nWantedBy=multi-user.target\n",
        cred = if sealed {
            format!("LoadCredentialEncrypted=karta-vault-key:{}\n", karta_vault::SEALED_KEY_PATH)
        } else {
            String::new()
        }
    )
}

pub async fn run(ob: &mut Onboard) -> anyhow::Result<()> {
    if !cfg!(target_os = "linux") || which("systemctl").is_none() {
        ui::info("No systemd here. Run `karta run` in a terminal (or use launchd on macOS).");
        return Ok(());
    }
    let user = ob.whoami();
    let home = ob.paths.home.display().to_string();
    let workspace = ob.cfg.workspace_dir().display().to_string();

    // While the plain key is there it opens the vault, and the sealed one may be
    // another vault's.
    let sealed = std::path::Path::new(karta_vault::SEALED_KEY_PATH).exists()
        && !ob.paths.home.join("vault.key").exists();

    // Unit.
    let text = unit(&user, &home, &workspace, PROGRAM, sealed);
    ui::info(&format!("Then Karta runs all the time, also after a restart. It is copied to {PROGRAM}, and"));
    ui::info(&format!("the service is {UNIT_PATH}."));
    let yes = ui::allow("Install and start Karta as a service (sudo)?")?;
    let runs = super::service_active(ob).await;
    if !yes && runs {
        ui::info("OK, the service stays as it is.");
        return Ok(());
    }
    if !ui::unattended() {
        NotWanted::load(&ob.paths).set(&ob.paths, "service", !yes)?;
    }
    if !yes {
        ui::info(&format!("Not installed. What it would be is in {}", save_unit(ob, &text)?.display()));
        return Ok(());
    }
    if !runs {
        super::nobody_else_runs(ob)?;
    }
    let current = std::env::current_exe()?.display().to_string();
    if current != PROGRAM {
        ob.sys("sudo", &["install", "-m", "755", &current, PROGRAM], Duration::from_secs(30)).await?;
    }
    install_unit(ob, std::path::Path::new(UNIT_PATH), &text).await?;
    ob.sys("sudo", &["systemctl", "enable", "karta"], Duration::from_secs(30)).await?;
    start(ob).await
}

/// Karta is only said to run if it still does after a while.
async fn start(ob: &Onboard) -> anyhow::Result<()> {
    ui::info("Checking for a few seconds that it stays up…");
    super::restart(ob).await?;
    ob.loaded_now().await;
    match super::watch(ob).await {
        Ok(()) => {
            // Not by hand anymore.
            ob.by_hand.store(false, Ordering::Relaxed);
            ui::ok("karta is running and will start on boot. Logs: journalctl -u karta -f");
        }
        // An answer file may leave out the bots, and then Karta can't run yet.
        Err(_) if ui::unattended() => ui::warn("the service didn't stay up; check `journalctl -u karta -e`"),
        Err(e) => {
            ui::warn(&format!("Karta didn't stay up ({e:#}). Its last lines:"));
            let args = ["journalctl", "-u", "karta", "-n", "15", "--no-pager", "-o", "cat"];
            if let Ok(log) = ob.sys_try("sudo", &args, Duration::from_secs(15)).await {
                log.stdout.lines().for_each(|l| println!("      {l}"));
            }
            anyhow::bail!("the service doesn't stay up");
        }
    }
    Ok(())
}

fn save_unit(ob: &Onboard, text: &str) -> anyhow::Result<std::path::PathBuf> {
    let tmp = ob.paths.state_dir().join("karta.service");
    std::fs::create_dir_all(ob.paths.state_dir())?;
    std::fs::write(&tmp, text)?;
    Ok(tmp)
}

pub(super) async fn install_unit(ob: &Onboard, to: &std::path::Path, text: &str) -> anyhow::Result<()> {
    let from = save_unit(ob, text)?.display().to_string();
    let to = to.display().to_string();
    ob.sys("sudo", &["install", "-m", "644", &from, &to], Duration::from_secs(10)).await?;
    ob.sys("sudo", &["systemctl", "daemon-reload"], Duration::from_secs(30)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use karta_core::config::KartaPaths;
    use karta_tailscale::{Output, Runner};

    use super::*;

    /// Karta is up at the first look, and gone at the second.
    #[derive(Default)]
    struct Stops(Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl Runner for Stops {
        async fn run(&self, program: &str, args: &[String], _: Duration) -> anyhow::Result<Output> {
            let mut done = self.0.lock().unwrap();
            done.push(format!("{program} {}", args.join(" ")));
            let looks = done.iter().filter(|l| l.contains("systemctl show")).count();
            let pid = if looks == 1 { 7 } else { 0 };
            let state = if looks == 1 { "active" } else { "activating" };
            let stdout = format!("MainPID={pid}\nActiveState={state}\n");
            Ok(Output { success: true, stdout, stderr: String::new() })
        }
    }

    /// sudo says no.
    struct Refuses;

    #[async_trait::async_trait]
    impl Runner for Refuses {
        async fn run(&self, _: &str, _: &[String], _: Duration) -> anyhow::Result<Output> {
            Ok(Output { success: false, stdout: String::new(), stderr: "not allowed".into() })
        }
    }

    #[tokio::test]
    async fn a_restart_that_fails_is_not_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let mut ob = Onboard::new(KartaPaths::at(dir.path()), false).unwrap();
        (ob.runner, ob.reader, ob.waits) = (Arc::new(Refuses), Arc::new(Refuses), [Duration::ZERO; 2]);
        let mark = ob.paths.state_dir().join("restart-needed");
        std::fs::create_dir_all(ob.paths.state_dir()).unwrap();
        std::fs::write(&mark, "").unwrap();
        let e = start(&ob).await.unwrap_err().to_string();
        assert!(e.contains("not allowed") && mark.exists(), "{e}");
    }

    #[tokio::test]
    async fn a_service_that_stops_is_not_called_running() {
        let dir = tempfile::tempdir().unwrap();
        let mut ob = Onboard::new(KartaPaths::at(dir.path()), false).unwrap();
        let machine = Arc::new(Stops::default());
        (ob.runner, ob.reader, ob.waits) = (machine.clone(), machine.clone(), [Duration::ZERO; 2]);
        let e = start(&ob).await.unwrap_err().to_string();
        assert!(e.contains("doesn't stay up"), "{e}");
        assert!(machine.0.lock().unwrap().iter().any(|l| l.starts_with("sudo journalctl -u karta")));
    }

    #[test]
    fn a_workspace_that_only_looks_inside_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let (home, other) = (dir.path().join("home"), dir.path().join("other"));
        for d in [&home, &other, &home.join("in")] {
            std::fs::create_dir(d).unwrap();
        }
        std::os::unix::fs::symlink(&other, home.join("work")).unwrap();
        let named = |ws: &str| {
            let (home, ws) = (home.display().to_string(), home.join(ws).display().to_string());
            super::unit("kim", &home, &ws, "/k", false).contains(&format!(" -{ws}\n"))
        };
        assert!(named("work") && named("../other") && !named("in"));
    }

    #[test]
    fn unit_has_credential_only_when_sealed() {
        let u = super::unit("kim", "/home/d/.karta", "/home/d/karta-workspace", "/usr/local/bin/karta", true);
        assert!(u.contains("LoadCredentialEncrypted=karta-vault-key:/etc/karta/vault-key.cred"));
        assert!(u.contains("ReadWritePaths=/home/d/.karta -/home/d/karta-workspace"));
        for ws in ["/home/d/.karta", "/home/d/.karta/work"] {
            assert!(
                super::unit("d", "/home/d/.karta", ws, "/k", false)
                    .contains("ReadWritePaths=/home/d/.karta\n")
            );
        }
        assert!(!super::unit("d", "/h", "/w", "/k", false).contains("LoadCredential"));
    }
}
