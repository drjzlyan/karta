//! Seal the vault key with systemd-creds, so only the service and root can open
//! the vault. Losing the key loses every secret: the plain file goes last, once
//! the service has shown that it runs with the sealed one.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, bail};

use karta_core::config::KartaPaths;
use karta_vault::{KeySource, load_key};

use super::which;
use crate::{Onboard, ui};

/// Where things are on this machine.
struct Places {
    credential: PathBuf,
    unit: PathBuf,
}

impl Default for Places {
    fn default() -> Self {
        Self { credential: karta_vault::SEALED_KEY_PATH.into(), unit: super::service::UNIT_PATH.into() }
    }
}

/// Where the service writes which key it opened the vault with.
fn record(paths: &KartaPaths) -> PathBuf {
    paths.state_dir().join("vault-key-from")
}

/// For the service, at each start. That it runs doesn't tell: in some
/// containers systemd starts it without the sealed key, and says nothing.
pub fn record_key_source(paths: &KartaPaths) {
    let sealed = matches!(load_key(&paths.home, false), Ok((_, KeySource::SystemdCredential(_))));
    let _ = std::fs::create_dir_all(paths.state_dir())
        .and_then(|()| std::fs::write(record(paths), if sealed { "sealed" } else { "file" }));
}

const QUICK: Duration = Duration::from_secs(30);

pub async fn run(ob: &mut Onboard) -> anyhow::Result<()> {
    let at = Places::default();
    if !cfg!(target_os = "linux") || which("systemctl").is_none() || which("systemd-creds").is_none() {
        ui::info("Sealing the vault key needs systemd 250 or newer, which this machine doesn't have.");
        return Ok(());
    }
    if at.credential.exists() && !key_file(ob).exists() {
        ui::ok("the vault key is sealed already");
        return Ok(());
    }
    if !key_file(ob).exists() {
        bail!("there is no vault key yet (`karta onboard workspace`)");
    }
    if ui::unattended() && !ui::allow_sealing("")? {
        ui::info("The vault key stays a plain file (seal_vault_key is off).");
        return Ok(());
    }
    if !at.unit.exists() && !ui::unattended() && !ob.dry_run {
        ui::info("Sealing needs the service: without it, only root could open the vault.");
        ui::info("`karta onboard service seal` does both.");
        return Ok(());
    }
    ui::info(
        "Right now the vault key is a plain file. Sealing it with systemd-creds (TPM-bound if available) means only the service can unlock the vault.",
    );
    ui::info(
        "Afterwards, add keys from the tailnet page (agents ask with request_secret) or with `sudo karta secret add`.",
    );
    if ui::allow_sealing("Seal the vault key now? Karta restarts, which stops tasks in progress.")? {
        seal(ob, &at).await?;
    }
    Ok(())
}

fn key_file(ob: &Onboard) -> PathBuf {
    ob.paths.home.join("vault.key")
}

async fn seal(ob: &Onboard, at: &Places) -> anyhow::Result<()> {
    let key = key_file(ob).display().to_string();
    let credential = at.credential.display().to_string();
    let home = ob.paths.home.display().to_string();
    let old = match std::fs::read_to_string(&at.unit) {
        Ok(text) => text,
        // The step before only printed what it would install.
        Err(_) if ob.dry_run => super::service::unit(&ob.whoami(), &home, &home, "karta", false),
        Err(e) => {
            return Err(e).context(
                "install the service first (`karta onboard service`); without it, only root could open the vault",
            );
        }
    };
    let real = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| p.into());
    let of = old.lines().find_map(|l| l.strip_prefix("Environment=KARTA_HOME="));
    if of.is_none_or(|of| real(of) != real(&home)) {
        bail!("the karta service on this machine is for another folder; nothing was changed");
    }
    let new = with_credential(&old, &credential)?;

    // Asked as root: a folder that this user can't look into may hide it.
    let there = !ob.dry_run && ob.sys_try("sudo", &["test", "-e", &credential], QUICK).await?.success;
    if there {
        // From a run that was stopped in the middle, or another vault's key.
        if !opens(ob, &credential).await? {
            bail!(
                "{credential} can't be opened on this machine; nothing was changed. If no other Karta uses it, delete it and seal again"
            );
        }
        if !same_key(ob, &credential, &key).await? {
            bail!("{credential} is the key of another vault; nothing was changed");
        }
    } else {
        let dir = at.credential.parent().context("no folder")?.display().to_string();
        ob.sys("sudo", &["install", "-d", "-m", "755", &dir], QUICK).await?;
        let args = ["systemd-creds", "encrypt", "--name=karta-vault-key", &key, &credential];
        let made = ob.sys("sudo", &args, Duration::from_secs(60)).await;
        let opens = made.is_ok() && same_key(ob, &credential, &key).await.unwrap_or(false);
        if !opens {
            ob.sys("sudo", &["rm", "-f", &credential], QUICK).await?;
            made?;
            bail!("the sealed key did not open correctly, so the plain key file was kept");
        }
    }

    ui::info("Checking for a few seconds that Karta runs with the sealed key…");
    if let Err(e) = start_with(ob, at, &new).await {
        // As it was before, step by step: the unit must never name a file that is gone.
        let back = async {
            // Without the line even if it was there: a run stopped in the middle
            // leaves it, and the plain key is enough.
            install_unit(ob, at, &without_credential(&old)).await?;
            if !there {
                ob.sys("sudo", &["rm", "-f", &credential], QUICK).await?;
            }
            restart_and_watch(ob).await
        };
        if let Err(e) = back.await {
            ui::warn(&format!("Karta is not running now ({e:#}); `karta onboard service` installs it again"));
        }
        bail!(
            "Karta didn't run with the sealed key ({e:#}), so the plain key file was kept. See `journalctl -u karta -e`"
        );
    }
    ob.loaded_now().await;
    // Until now the sealed key may be only in memory, and shredding is not: a
    // power cut would leave neither.
    let unit = at.unit.display().to_string();
    let folders =
        [&at.credential, &at.unit].map(|f| f.parent().map(|d| d.display().to_string()).unwrap_or_default());
    ob.sys("sudo", &["sync", &credential, &unit, &folders[0], &folders[1]], Duration::from_secs(60))
        .await
        .context("the sealed key works, but may not be on the disk yet, so the plain key file was kept; seal again")?;
    ob.sys("shred", &["-u", &key], Duration::from_secs(60)).await.with_context(|| {
        format!("the key is sealed and works, but its plain file is still there; delete {key}")
    })?;
    if !ob.dry_run {
        ui::ok("vault key sealed; the plain file is gone");
    }
    Ok(())
}

/// Does the sealed key open to the same bytes? They only go through a pipe.
async fn same_key(ob: &Onboard, credential: &str, key: &str) -> anyhow::Result<bool> {
    let script = r#"systemd-creds decrypt --name=karta-vault-key "$1" - | cmp --silent - "$2""#;
    let args = ["sh", "-c", script, "sh", credential, key];
    Ok(ob.sys_try("sudo", &args, Duration::from_secs(60)).await?.success)
}

/// Can this machine open the sealed key at all?
async fn opens(ob: &Onboard, credential: &str) -> anyhow::Result<bool> {
    let script = r#"systemd-creds decrypt --name=karta-vault-key "$1" - >/dev/null"#;
    Ok(ob.sys_try("sudo", &["sh", "-c", script, "sh", credential], Duration::from_secs(60)).await?.success)
}

async fn install_unit(ob: &Onboard, at: &Places, text: &str) -> anyhow::Result<()> {
    super::service::install_unit(ob, &at.unit, text).await
}

/// Restart the service with this unit, and see that it stays up and opened the
/// vault with the sealed key, not with the plain one that is still there.
async fn start_with(ob: &Onboard, at: &Places, unit: &str) -> anyhow::Result<()> {
    install_unit(ob, at, unit).await?;
    if ob.dry_run {
        return restart_and_watch(ob).await;
    }
    let record = record(&ob.paths);
    let _ = std::fs::remove_file(&record);
    anyhow::ensure!(!record.exists(), "{} can't be removed", record.display());
    restart_and_watch(ob).await?;
    match std::fs::read_to_string(&record) {
        Ok(from) if from == "sealed" => Ok(()),
        Ok(_) => bail!("systemd did not give it the sealed key, which happens in some containers"),
        Err(_) => bail!("it doesn't say which key it uses; is it an older version?"),
    }
}

async fn restart_and_watch(ob: &Onboard) -> anyhow::Result<()> {
    crate::hand_back(&ob.paths);
    ob.sys("sudo", &["systemctl", "restart", "karta"], Duration::from_secs(60)).await?;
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
        let Some(pid) = pid.filter(|_| up).map(String::from) else { bail!("it stopped") };
        if *first.get_or_insert(pid.clone()) != pid {
            bail!("it started again by itself");
        }
    }
    Ok(())
}

/// `unit`, reading the vault key from `credential`.
fn with_credential(unit: &str, credential: &str) -> anyhow::Result<String> {
    let line = format!("LoadCredentialEncrypted=karta-vault-key:{credential}\n");
    if unit.contains(&line) {
        return Ok(unit.into());
    }
    let (before, after) = unit.split_once("[Service]\n").context("the service file has no [Service] part")?;
    Ok(format!("{before}[Service]\n{line}{after}"))
}

fn without_credential(unit: &str) -> String {
    let lines = unit.split_inclusive('\n');
    lines.filter(|l| !l.starts_with("LoadCredentialEncrypted=karta-vault-key:")).collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use karta_tailscale::{Output, Runner};

    use super::*;

    /// A machine whose "sealed" files are copies, and which writes down what is done.
    #[derive(Default)]
    struct Machine {
        done: Mutex<Vec<String>>,
        /// What `systemctl show` says, in order; the last one stays.
        states: Mutex<Vec<&'static str>>,
        /// What encrypting writes instead of the key.
        breaks_the_key: bool,
        no_sync: bool,
        /// systemd starts the service without the sealed key.
        withholds_the_key: bool,
        /// The unit and the service's record, once the world is there.
        files: Mutex<(PathBuf, PathBuf)>,
    }

    #[async_trait]
    impl Runner for Machine {
        async fn run(&self, program: &str, args: &[String], _: Duration) -> anyhow::Result<Output> {
            let mut a: Vec<&str> = args.iter().map(String::as_str).collect();
            a.insert(0, program);
            if a[0] == "sudo" {
                a.remove(0);
            }
            let same = |x: &str, y: &str| std::fs::read(x).ok() == std::fs::read(y).ok();
            let (mut success, mut stdout) = (true, String::new());
            match a[..] {
                ["test", "-e", f] => success = Path::new(f).exists(),
                ["install", "-d", "-m", _, d] => std::fs::create_dir_all(d)?,
                ["install", "-m", _, from, to] => drop(std::fs::copy(from, to)?),
                ["systemd-creds", "encrypt", _, from, to] => {
                    let text = if self.breaks_the_key { b"other".to_vec() } else { std::fs::read(from)? };
                    std::fs::write(to, text)?;
                }
                ["sh", "-c", _, _, x] => success = std::fs::read(x)? != b"damaged",
                ["sync", ..] => success = !self.no_sync,
                ["sh", "-c", _, _, x, y] => success = same(x, y),
                ["rm", "-f", f] | ["shred", "-u", f] => std::fs::remove_file(f)?,
                ["systemctl", "show", ..] => {
                    let mut s = self.states.lock().unwrap();
                    stdout = if s.len() > 1 { s.remove(0) } else { s[0] }.into();
                }
                ["systemctl", "restart", _] => {
                    let (unit, record) = self.files.lock().unwrap().clone();
                    let named = std::fs::read_to_string(unit)?.contains("LoadCredentialEncrypted");
                    std::fs::create_dir_all(record.parent().unwrap())?;
                    std::fs::write(record, if named && !self.withholds_the_key { "sealed" } else { "file" })?;
                }
                ["systemctl", ..] => {}
                _ => panic!("unexpected: {a:?}"),
            }
            self.done.lock().unwrap().push(a.join(" "));
            Ok(Output { success, stdout, stderr: String::new() })
        }
    }

    const UP: &str = "MainPID=7\nActiveState=active\n";
    const DOWN: &str = "MainPID=0\nActiveState=activating\n";

    struct World {
        _dir: tempfile::TempDir,
        ob: Onboard,
        at: Places,
        machine: Arc<Machine>,
        unit: String,
    }

    fn world(machine: Machine) -> World {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join("vault.key"), "the key").unwrap();
        let machine = Arc::new(machine);
        let mut ob = Onboard::new(KartaPaths::at(&home), false).unwrap();
        (ob.runner, ob.reader) = (machine.clone(), machine.clone());
        ob.waits = [Duration::ZERO; 2];
        let at =
            Places { credential: dir.path().join("etc/vault.cred"), unit: dir.path().join("karta.service") };
        let unit = super::super::service::unit("kim", &home.display().to_string(), "/w", "/k", false);
        std::fs::write(&at.unit, &unit).unwrap();
        *machine.files.lock().unwrap() = (at.unit.clone(), record(&ob.paths));
        World { _dir: dir, ob, at, machine, unit }
    }

    impl World {
        fn key(&self) -> bool {
            std::fs::read_to_string(key_file(&self.ob)).is_ok_and(|k| k == "the key")
        }
        fn unit_now(&self) -> String {
            std::fs::read_to_string(&self.at.unit).unwrap()
        }
        fn done(&self) -> Vec<String> {
            self.machine.done.lock().unwrap().clone()
        }
    }

    #[tokio::test]
    async fn the_plain_key_goes_last() {
        let w = world(Machine { states: vec![UP].into(), ..Default::default() });
        seal(&w.ob, &w.at).await.unwrap();
        assert!(!w.key() && w.at.credential.exists());
        assert!(w.unit_now().contains("LoadCredentialEncrypted=karta-vault-key:"));
        let done = w.done();
        let at =
            |what: &str| done.iter().rposition(|d| d.starts_with(what)).unwrap_or_else(|| panic!("{done:?}"));
        assert!(
            at("sh -c") < at("install -m") && at("install -m") < at("systemctl daemon-reload"),
            "{done:?}"
        );
        assert!(at("systemctl daemon-reload") < at("systemctl restart"), "{done:?}");
        assert_eq!(done.iter().filter(|d| d.starts_with("systemctl show")).count(), 2);
        assert!(at("sync") + 1 == at("shred") && at("shred") == done.len() - 1, "{done:?}");
        assert!(
            at("systemctl restart") < at("systemctl show") && at("systemctl show") < at("sync"),
            "{done:?}"
        );
    }

    #[tokio::test]
    async fn a_service_that_does_not_come_up_keeps_the_key() {
        // At once, after a while, and in a loop that looks fine each time.
        for states in [vec![DOWN], vec![UP, DOWN], vec![UP, "MainPID=8\nActiveState=active\n"]] {
            let w = world(Machine { states: states.into(), ..Default::default() });
            let e = seal(&w.ob, &w.at).await.unwrap_err().to_string();
            assert!(e.contains("plain key file was kept"), "{e}");
            assert!(w.key() && !w.at.credential.exists());
            assert_eq!(w.unit_now(), w.unit);
            let done = w.done();
            let last = done.iter().rposition(|d| d.starts_with("systemctl restart")).unwrap();
            assert!(
                done[last..].iter().all(|d| d.starts_with("systemctl")),
                "it runs again as before: {done:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_service_that_runs_with_the_plain_key_proves_nothing() {
        let w = world(Machine { withholds_the_key: true, states: vec![UP].into(), ..Default::default() });
        let e = seal(&w.ob, &w.at).await.unwrap_err().to_string();
        assert!(e.contains("did not give it the sealed key"), "{e}");
        assert!(w.key() && !w.at.credential.exists() && w.unit_now() == w.unit);
    }

    #[tokio::test]
    async fn a_sealed_key_that_does_not_open_is_thrown_away() {
        let w = world(Machine { breaks_the_key: true, states: vec![UP].into(), ..Default::default() });
        seal(&w.ob, &w.at).await.unwrap_err();
        assert!(w.key() && !w.at.credential.exists());
        assert!(!w.done().iter().any(|d| d.starts_with("systemctl")), "the service was not touched");
    }

    #[tokio::test]
    async fn another_vaults_credential_is_never_touched() {
        let w = world(Machine { states: vec![UP].into(), ..Default::default() });
        std::fs::create_dir(w.at.credential.parent().unwrap()).unwrap();
        std::fs::write(&w.at.credential, "another key").unwrap();
        let e = seal(&w.ob, &w.at).await.unwrap_err().to_string();
        assert!(e.contains("another vault"), "{e}");
        assert_eq!(std::fs::read_to_string(&w.at.credential).unwrap(), "another key");
        assert!(w.key() && w.unit_now() == w.unit);
        std::fs::write(&w.at.credential, "damaged").unwrap();
        let e = seal(&w.ob, &w.at).await.unwrap_err().to_string();
        assert!(e.contains("can't be opened") && w.key() && w.at.credential.exists(), "{e}");
    }

    #[tokio::test]
    async fn the_plain_key_stays_until_the_sealed_one_is_on_the_disk() {
        let w = world(Machine { no_sync: true, states: vec![UP].into(), ..Default::default() });
        let e = seal(&w.ob, &w.at).await.unwrap_err().to_string();
        assert!(e.contains("plain key file was kept") && w.key() && w.at.credential.exists(), "{e}");
    }

    #[tokio::test]
    async fn a_dry_run_shows_everything_and_changes_nothing() {
        let mut w = world(Machine::default());
        std::fs::remove_file(&w.at.unit).unwrap();
        (w.ob.dry_run, w.ob.runner) = (true, Arc::new(karta_tailscale::DryRunner));
        seal(&w.ob, &w.at).await.unwrap();
        assert!(w.key() && !w.at.unit.exists() && !w.at.credential.exists());
    }

    #[tokio::test]
    async fn an_interrupted_run_is_finished() {
        for state in [UP, DOWN] {
            let w = world(Machine { states: vec![state].into(), ..Default::default() });
            std::fs::create_dir(w.at.credential.parent().unwrap()).unwrap();
            std::fs::write(&w.at.credential, "the key").unwrap();
            let credential = w.at.credential.display().to_string();
            std::fs::write(&w.at.unit, with_credential(&w.unit, &credential).unwrap()).unwrap();
            let done = seal(&w.ob, &w.at).await.is_ok();
            assert_eq!((done, w.key()), (state == UP, state != UP));
            assert!(w.at.credential.exists(), "it was there before");
            assert_eq!(w.unit_now() == w.unit, state != UP, "Karta runs with the plain key again");
            assert!(!w.done().iter().any(|d| d.contains("encrypt")));
        }
    }

    #[tokio::test]
    async fn no_service_no_sealing() {
        let w = world(Machine::default());
        std::fs::write(&w.at.unit, w.unit.replace("KARTA_HOME=", "KARTA_HOME=/other")).unwrap();
        assert!(seal(&w.ob, &w.at).await.unwrap_err().to_string().contains("another folder"));
        std::fs::remove_file(&w.at.unit).unwrap();
        assert!(seal(&w.ob, &w.at).await.unwrap_err().to_string().contains("install the service first"));
        assert!(w.key() && w.done().is_empty());
    }

    #[test]
    fn the_credential_line_is_added_once() {
        let unit = super::super::service::unit("kim", "/h", "/w", "/k", false);
        let once = with_credential(&unit, "/c").unwrap();
        assert_eq!(once.replace("LoadCredentialEncrypted=karta-vault-key:/c\n", ""), unit);
        assert_eq!(with_credential(&once, "/c").unwrap(), once);
        let sealed = super::super::service::unit("kim", "/h", "/w", "/k", true);
        assert_eq!(with_credential(&sealed, karta_vault::SEALED_KEY_PATH).unwrap(), sealed);
        assert!(with_credential("[Unit]\n", "/c").is_err());
    }
}
