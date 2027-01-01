//! What is done, read from the setup itself. There is no record of progress
//! that could be wrong.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use karta_channels::Owners;
use karta_core::SecretStore;
use karta_core::config::{AgentDef, KartaPaths, load_agents};
use karta_core::secret::parse_handle;

use crate::steps::{profile, service_active, system, telegram::capitalize, which};
use crate::{Onboard, Step};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// With what to show, like "AI provider: OpenAI".
    Done(String),
    Open,
    /// Nothing to do on this machine, or not to be seen from here.
    Skip,
}

impl State {
    pub fn is_open(&self) -> bool {
        *self == State::Open
    }
}

/// What of this machine a test has to play.
pub(crate) struct Machine {
    pub sealed_key: PathBuf,
    pub systemd: bool,
    pub can_seal: bool,
}

impl Default for Machine {
    fn default() -> Self {
        // Installed isn't enough: in many containers it doesn't run.
        let systemd = which("systemctl").is_some() && Path::new("/run/systemd/system").is_dir();
        Self {
            sealed_key: karta_vault::SEALED_KEY_PATH.into(),
            systemd,
            can_seal: systemd && which("systemd-creds").is_some(),
        }
    }
}

/// Looks only at this machine: no calls to the provider or Telegram, and no changes.
pub async fn state(ob: &Onboard, step: Step) -> State {
    state_on(ob, step, &Machine::default()).await
}

pub(crate) async fn state_on(ob: &Onboard, step: Step, m: &Machine) -> State {
    let home = &ob.paths.home;
    let plain = home.join("vault.key").is_file();
    let done = |yes: bool, text: String| if yes { State::Done(text) } else { State::Open };
    match step {
        Step::System => {
            // With a bot, it may be Karta itself that uses the port.
            let port =
                lead_has_bot(ob, m).await || std::net::TcpListener::bind(&ob.cfg.gateway.listen).is_ok();
            let sandbox = system::sandbox_works(ob);
            // It can't work here, or the owner said no: once is enough.
            let told = !sandbox && NotWanted::load(&ob.paths).has(SANDBOX);
            let note = if told { ", but no sandbox: `karta onboard system`" } else { "" };
            done(port && (sandbox || told), format!("system checks{note}"))
        }
        Step::Workspace => done(
            ob.paths.config_file().is_file() && (plain || m.sealed_key.is_file()),
            format!("workspace: {}", ob.cfg.workspace_dir().display()),
        ),
        Step::Provider => {
            let name = parse_handle(&ob.cfg.provider.api_key).unwrap_or("synthetic");
            let title = karta_providers::choice(&ob.cfg.provider.kind).map(|c| c.title);
            let title = title.unwrap_or(&ob.cfg.provider.base_url);
            done(
                keys(ob, m).await.is_none_or(|k| k.iter().any(|k| k == name)),
                format!("AI provider: {title}"),
            )
        }
        Step::Models => done(ob.cfg.models.ready().is_ok(), "models are chosen".into()),
        Step::Team => {
            let names: Vec<String> = agents(ob).iter().map(|a| capitalize(&a.file.name)).collect();
            let what = if names.len() == 1 { "agent" } else { "agents" };
            done(!names.is_empty(), format!("{what}: {}", names.join(", ")))
        }
        Step::Telegram => {
            let name = lead(ob).map(|a| capitalize(&a.file.name)).unwrap_or_default();
            done(
                owner(ob).await.is_some() && lead_has_bot(ob, m).await,
                format!("{name} has a Telegram bot, and it knows you"),
            )
        }
        Step::Service if !m.systemd => State::Skip,
        Step::Service => done(service_active(ob).await, "karta runs as a service".into()),
        Step::Profile => {
            let file = ob.cfg.workspace_dir().join("memory").join("USER.md");
            done(profile::read(&file).is_some(), "your agents know about you".into())
        }
        Step::Browser => {
            let found = karta_tools::find_browser().is_some_and(|b| !crate::steps::browser::is_snap(&b));
            done(found, "Chrome or Chromium".into())
        }
        Step::Tailscale => {
            let g = &ob.cfg.gateway;
            let Some(host) = g.tailnet_host() else { return State::Open };
            let ts = ob.ts_read();
            let runs = ts.status().await.is_ok_and(|s| s.running());
            let route = ts
                .serve_status()
                .await
                .is_ok_and(|s| s.proxies_to(g.public_port, &format!("http://{}", g.listen)));
            done(runs && route, format!("Tailscale: {host}"))
        }
        Step::Link => done(linked(ob), "your phone is linked".into()),
        Step::Group if agents(ob).len() < 2 => State::Skip,
        Step::Group => done(ob.cfg.telegram.group.is_some(), "a Telegram group".into()),
        Step::Seal if !m.can_seal => State::Skip,
        Step::Seal => done(!plain && m.sealed_key.is_file(), "the vault key is sealed".into()),
        // It leaves no trace.
        Step::Verify => State::Skip,
    }
}

/// Is there a key for the vault, sealed or not?
pub(crate) fn has_key(ob: &Onboard) -> bool {
    ob.paths.home.join("vault.key").is_file() || Machine::default().sealed_key.is_file()
}

/// The names in the vault; `None` if it is sealed and not to be read from here.
async fn keys(ob: &Onboard, m: &Machine) -> Option<Vec<String>> {
    let names = async { anyhow::Ok(ob.vault()?.list().await?.into_iter().map(|m| m.name).collect()) };
    match names.await {
        Ok(names) => Some(names),
        // Sealed, unless the vault itself is gone too.
        Err(_)
            if !ob.paths.home.join("vault.key").is_file()
                && m.sealed_key.is_file()
                && ob.paths.home.join("vault.enc").is_file() =>
        {
            None
        }
        Err(_) => Some(vec![]),
    }
}

fn agents(ob: &Onboard) -> Vec<AgentDef> {
    load_agents(&ob.cfg.agents_dir()).unwrap_or_default()
}

pub(crate) fn lead(ob: &Onboard) -> Option<AgentDef> {
    let mut all = agents(ob);
    let i = all.iter().position(|a| a.file.lead).unwrap_or(0);
    (i < all.len()).then(|| all.swap_remove(i))
}

pub(crate) async fn owner(ob: &Onboard) -> Option<u64> {
    Owners::load(ob.paths.state_dir(), &ob.cfg.telegram.owners).all().await.first().copied()
}

async fn lead_has_bot(ob: &Onboard, m: &Machine) -> bool {
    let Some(lead) = lead(ob) else { return false };
    let Some(name) = lead.file.telegram_bot.as_deref().and_then(parse_handle) else { return false };
    keys(ob, m).await.is_none_or(|k| k.iter().any(|k| k == name))
}

/// How many agents have no bot of their own; 0 if that can't be seen.
pub(crate) async fn without_bot(ob: &Onboard) -> usize {
    let Some(keys) = keys(ob, &Machine::default()).await else { return 0 };
    let own = |a: &AgentDef| {
        let name = a.file.telegram_bot.as_deref().and_then(parse_handle);
        name.is_some_and(|n| keys.iter().any(|k| k == n))
    };
    agents(ob).iter().filter(|a| !own(a)).count()
}

/// Can a device open previews and the key page?
pub fn linked(ob: &Onboard) -> bool {
    !ob.cfg.gateway.allowed_logins.is_empty()
        || std::fs::read_to_string(ob.paths.state_dir().join("logins.json")).is_ok_and(|s| s.contains('@'))
}

pub(crate) async fn lead_works(ob: &Onboard) -> bool {
    lead_has_bot(ob, &Machine::default()).await
}

/// In `setup.json`: the owner knows that there is no working sandbox.
pub(crate) const SANDBOX: &str = "sandbox";

/// What the owner said no to, by name: `service`, `sandbox`, or an item of part two.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct NotWanted {
    #[serde(default)]
    not_wanted: BTreeSet<String>,
}

impl NotWanted {
    fn file(paths: &KartaPaths) -> PathBuf {
        paths.state_dir().join("setup.json")
    }

    /// Nothing, if the file is missing or broken.
    pub fn load(paths: &KartaPaths) -> Self {
        let text = std::fs::read_to_string(Self::file(paths)).unwrap_or_default();
        serde_json::from_str(&text).unwrap_or_default()
    }

    pub fn has(&self, name: &str) -> bool {
        self.not_wanted.contains(name)
    }

    pub fn set(&mut self, paths: &KartaPaths, name: &str, not_wanted: bool) -> anyhow::Result<()> {
        let changed = match not_wanted {
            true => self.not_wanted.insert(name.into()),
            false => self.not_wanted.remove(name),
        };
        if changed {
            write(&Self::file(paths), self)?;
        }
        Ok(())
    }
}

/// Whole or not at all: Karta may read it at the same moment.
pub(crate) fn write(file: &Path, what: &impl serde::Serialize) -> anyhow::Result<()> {
    std::fs::create_dir_all(file.parent().unwrap_or(Path::new(".")))?;
    let new = file.with_extension("new");
    std::fs::write(&new, serde_json::to_string(what)?)?;
    Ok(std::fs::rename(&new, file)?)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use karta_core::config::MODEL_ROLES;
    use karta_tailscale::{Output, Runner};
    use secrecy::SecretString;

    use super::*;

    /// Says that these commands work, and what they print.
    #[derive(Default)]
    struct Plays(Mutex<Vec<(&'static str, String)>>);

    #[async_trait]
    impl Runner for Plays {
        async fn run(&self, program: &str, args: &[String], _: Duration) -> anyhow::Result<Output> {
            let line = format!("{program} {}", args.join(" "));
            let found = self.0.lock().unwrap().iter().find(|(l, _)| line.contains(l)).map(|(_, o)| o.clone());
            let success = found.is_some();
            Ok(Output { success, stdout: found.unwrap_or_default(), stderr: String::new() })
        }
    }

    struct World {
        dir: tempfile::TempDir,
        ob: Onboard,
        plays: Arc<Plays>,
        m: Machine,
    }

    fn world() -> World {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let mut ob = Onboard::new(KartaPaths::at(&home), true).unwrap();
        let plays = Arc::new(Plays::default());
        ob.reader = plays.clone();
        ob.cfg.gateway.listen = "127.0.0.1:0".into();
        // As if the sandbox worked.
        let m = Machine { sealed_key: dir.path().join("cred"), systemd: true, can_seal: true };
        World { dir, ob, plays, m }
    }

    const CHECKED: [Step; 11] = [
        Step::Workspace,
        Step::Provider,
        Step::Models,
        Step::Team,
        Step::Telegram,
        Step::Service,
        Step::Profile,
        Step::Tailscale,
        Step::Link,
        Step::Group,
        Step::Seal,
    ];

    impl World {
        async fn open(&self) -> Vec<Step> {
            let mut open = Vec::new();
            for s in CHECKED {
                if state_on(&self.ob, s, &self.m).await.is_open() {
                    open.push(s);
                }
            }
            open
        }

        async fn put(&self, name: &str) {
            let vault = karta_vault::FileVault::open_in(&self.ob.paths.home, true).unwrap().0;
            vault.put(name, SecretString::from("1:x".to_string()), vec!["telegram".into()]).await.unwrap();
        }

        fn agent(&self, name: &str) {
            let mut m = crate::team::only_member(name, "helps");
            m.lead = name == "milo";
            crate::team::write_member(&m, &self.ob.cfg.workspace_dir()).unwrap();
        }

        fn write(&self, file: &str, text: &str) {
            let file = self.ob.paths.home.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
    }

    #[tokio::test]
    async fn each_step_counts_once_it_is_done() {
        let mut w = world();
        let mut left: Vec<Step> = CHECKED.into_iter().filter(|s| *s != Step::Group).collect();
        assert_eq!(w.open().await, left);
        let mut did = async |w: &World, s: Step| {
            left.retain(|l| *l != s);
            assert_eq!(w.open().await, left, "after {s:?}");
        };

        w.ob.save().unwrap();
        karta_vault::FileVault::open_in(&w.ob.paths.home, true).unwrap();
        did(&w, Step::Workspace).await;
        w.put("synthetic").await;
        did(&w, Step::Provider).await;
        MODEL_ROLES.iter().for_each(|r| w.ob.cfg.models.choose(r, &["hf:a/b".into()]));
        did(&w, Step::Models).await;
        w.agent("milo");
        did(&w, Step::Team).await;
        // Half of it: a bot that knows nobody.
        w.put("telegram/milo").await;
        did(&w, Step::Team).await;
        w.write("state/owners.json", r#"{"owners": [42]}"#);
        did(&w, Step::Telegram).await;
        w.plays.0.lock().unwrap().push(("is-active", String::new()));
        did(&w, Step::Service).await;
        w.write("memory/USER.md", "# About my owner\n\n- Name: Kim\n");
        did(&w, Step::Profile).await;

        w.ob.cfg.gateway.public_host = Some("box.ts.net".into());
        did(&w, Step::Profile).await; // a name alone isn't enough
        let port = w.ob.cfg.gateway.public_port;
        let serve = format!(
            r#"{{"TCP":{{"{port}":{{"HTTPS":true}}}},"Web":{{"box.ts.net:{port}":{{"Handlers":{{"/":{{"Proxy":"http://127.0.0.1:0"}}}}}}}}}}"#
        );
        w.plays.0.lock().unwrap().push(("serve status", serve));
        w.plays.0.lock().unwrap().push(("status --json", r#"{"BackendState":"Running"}"#.into()));
        did(&w, Step::Tailscale).await;
        w.write("state/logins.json", r#"{"logins":["me@example.com"]}"#);
        did(&w, Step::Link).await;

        w.agent("scout");
        assert_eq!(w.open().await, [Step::Group, Step::Seal]);
        w.ob.cfg.telegram.group = Some(-5);
        std::fs::rename(w.ob.paths.home.join("vault.key"), &w.m.sealed_key).unwrap();
        assert!(w.open().await.is_empty(), "a sealed install is complete");
        w.m = Machine { sealed_key: w.dir.path().join("none"), systemd: false, can_seal: false };
        for s in [Step::Service, Step::Seal] {
            assert_eq!(state_on(&w.ob, s, &w.m).await, State::Skip);
        }
    }

    #[tokio::test]
    async fn the_leads_bot_is_the_one_in_its_file() {
        let w = world();
        w.ob.save().unwrap();
        w.agent("milo");
        w.write("state/owners.json", r#"{"owners": [42]}"#);
        let file = w.ob.cfg.agents_dir().join("milo/agent.toml");
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, text.replace("secret://telegram/milo", "secret://telegram/old-name")).unwrap();
        w.put("telegram/milo").await;
        assert!(state_on(&w.ob, Step::Telegram, &w.m).await.is_open());
        w.put("telegram/old-name").await;
        assert!(!state_on(&w.ob, Step::Telegram, &w.m).await.is_open());
    }

    #[tokio::test]
    async fn a_used_port_is_a_problem_only_before_there_is_a_bot() {
        let mut w = world();
        w.ob.save().unwrap();
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        w.ob.cfg.gateway.listen = taken.local_addr().unwrap().to_string();
        assert!(state_on(&w.ob, Step::System, &w.m).await.is_open());
        w.agent("milo");
        w.put("telegram/milo").await;
        // Whether the sandbox works here is another matter.
        NotWanted::load(&w.ob.paths).set(&w.ob.paths, SANDBOX, true).unwrap();
        assert!(!state_on(&w.ob, Step::System, &w.m).await.is_open());
    }

    #[test]
    fn what_is_not_wanted_is_kept() {
        let w = world();
        let mut n = NotWanted::load(&w.ob.paths);
        n.set(&w.ob.paths, "phone", true).unwrap();
        n.set(&w.ob.paths, "service", true).unwrap();
        n.set(&w.ob.paths, "phone", false).unwrap();
        let again = NotWanted::load(&w.ob.paths);
        assert!(again.has("service") && !again.has("phone"));
        w.write("state/setup.json", "{broken");
        assert_eq!(NotWanted::load(&w.ob.paths), NotWanted::default());
    }
}
