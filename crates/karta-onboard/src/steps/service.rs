//! Step 12: install the always-on systemd service and (optionally) seal the
//! vault key with systemd-creds.

use std::time::Duration;

use super::which;
use crate::{Onboard, ui};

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

    // Binary.
    let current = std::env::current_exe()?.display().to_string();
    let mut exec = current.clone();
    if current != "/usr/local/bin/karta" && ui::allow("Install this binary to /usr/local/bin/karta?")? {
        ob.sys("sudo", &["install", "-m", "755", &current, "/usr/local/bin/karta"], Duration::from_secs(30))
            .await?;
        exec = "/usr/local/bin/karta".into();
    }

    // Key sealing.
    let key_file = ob.paths.home.join("vault.key");
    let mut sealed = std::path::Path::new(karta_vault::SEALED_KEY_PATH).exists();
    if !sealed && key_file.exists() && which("systemd-creds").is_some() {
        ui::info(
            "Right now the vault key is a plain file. Sealing it with systemd-creds (TPM-bound if available) means only the service can unlock the vault.",
        );
        ui::info(
            "Afterwards, add keys from the tailnet page (agents ask with request_secret) or with `sudo karta secret add`.",
        );
        if ui::allow_sealing("Seal the vault key now?")? {
            let key = key_file.display().to_string();
            let check = format!("{key}.check");
            ob.sys("sudo", &["mkdir", "-p", "/etc/karta"], Duration::from_secs(10)).await?;
            let enc =
                ["systemd-creds", "encrypt", "--name=karta-vault-key", &key, karta_vault::SEALED_KEY_PATH];
            let dec =
                ["systemd-creds", "decrypt", "--name=karta-vault-key", karta_vault::SEALED_KEY_PATH, &check];
            let t = Duration::from_secs(60);
            ob.sys("sudo", &enc, t).await?;
            // Losing the key loses every secret: prove the sealed copy opens
            // to the same bytes before deleting the plain one.
            let _ = std::fs::remove_file(&check);
            let opened = ob.sys_try("sudo", &dec, t).await?;
            let same = ob.sys_try("sudo", &["cmp", "--silent", &key, &check], t).await?;
            ob.sys_try("sudo", &["shred", "-u", &check], t).await?;
            if ob.dry_run {
                println!("  would run: shred -u {key}");
            } else if opened.success && same.success {
                ob.sys("shred", &["-u", &key], t).await?;
                sealed = true;
                ui::ok("vault key sealed; plaintext key removed");
            } else {
                ob.sys("sudo", &["rm", "-f", karta_vault::SEALED_KEY_PATH], t).await?;
                ui::warn("the sealed key did not open correctly, so the plain key file was kept");
            }
        }
    }

    // Unit.
    let text = unit(&user, &home, &workspace, &exec, sealed);
    let tmp = ob.paths.state_dir().join("karta.service");
    std::fs::create_dir_all(ob.paths.state_dir())?;
    std::fs::write(&tmp, &text)?;
    println!("\n{text}");
    if !ui::allow("Install and start this service?")? {
        ui::info(&format!("Unit saved at {}", tmp.display()));
        return Ok(());
    }
    let tmp_s = tmp.display().to_string();
    ob.sys(
        "sudo",
        &["install", "-m", "644", &tmp_s, "/etc/systemd/system/karta.service"],
        Duration::from_secs(10),
    )
    .await?;
    ob.sys("sudo", &["systemctl", "daemon-reload"], Duration::from_secs(30)).await?;
    ob.sys("sudo", &["systemctl", "enable", "karta"], Duration::from_secs(30)).await?;
    crate::hand_back(&ob.paths);
    ob.sys("sudo", &["systemctl", "restart", "karta"], Duration::from_secs(60)).await?;
    tokio::time::sleep(Duration::from_secs(3)).await;
    if super::service_active(ob).await || ob.dry_run {
        ui::ok("karta is running and will start on boot. Logs: journalctl -u karta -f");
    } else {
        ui::warn("the service didn't stay up; check `journalctl -u karta -e`");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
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
