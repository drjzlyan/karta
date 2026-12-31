//! `karta doctor`: the same checks as the wizard, read-only.

use std::sync::Arc;
use std::time::Duration;

use karta_channels::Owners;
use karta_channels::telegram::make_bot;
use karta_core::SecretStore;
use karta_core::config::{BUILT_IN_EMBEDDING, KartaConfig, KartaPaths, load_agents};
use karta_core::llm::{ChatRequest, Message, Provider};
use karta_core::secret::parse_handle;
use karta_providers::NO_EMBEDDING;
use secrecy::ExposeSecret;
use teloxide::prelude::*;

use crate::Onboard;
use crate::steps::which;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    /// Works, but something is missing or weaker than it should be.
    Warn,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub level: Level,
    pub what: String,
    pub fix: String,
}

impl Check {
    pub fn line(&self) -> String {
        let icon = match self.level {
            Level::Ok => "✅",
            Level::Warn => "⚠️",
            Level::Fail => "❌",
        };
        if self.fix.is_empty() || self.level == Level::Ok {
            format!("{icon} {}", self.what)
        } else {
            format!("{icon} {}\n   → {}", self.what, self.fix)
        }
    }
}

#[derive(Default)]
struct Report(Vec<Check>);

impl Report {
    fn add(&mut self, ok: bool, bad: Level, what: impl Into<String>, fix: impl Into<String>) -> bool {
        let level = if ok { Level::Ok } else { bad };
        self.0.push(Check { level, what: what.into(), fix: fix.into() });
        ok
    }
}

/// Run every check. Makes network calls to the provider, Telegram and the local
/// tailscaled, but changes nothing.
pub async fn checks(paths: &KartaPaths) -> Vec<Check> {
    let mut r = Report::default();
    let cfg = match KartaConfig::load(&paths.config_file()) {
        Ok(c) => c,
        Err(e) => {
            r.add(false, Level::Fail, format!("config: {e:#}"), "run `karta onboard`");
            return r.0;
        }
    };
    r.add(true, Level::Fail, format!("config: {}", paths.config_file().display()), "");
    let ob = match Onboard::new(paths.clone(), true) {
        Ok(ob) => ob,
        Err(e) => {
            r.add(false, Level::Fail, format!("{e:#}"), "run `karta onboard`");
            return r.0;
        }
    };

    let network = karta_tools::sandbox::Network::from_config(&cfg.network).unwrap_or_default();
    let open = matches!(network, karta_tools::sandbox::Network::Shared);
    r.add(
        !open,
        Level::Warn,
        "agents' commands contact only approved sites",
        "remove `commands = \"open\"` under [network] in config.toml; until then they can contact any site",
    );
    let sandbox = karta_tools::detect_sandbox(&paths.state_dir(), &[], network);
    r.add(
        sandbox.isolated(),
        Level::Warn,
        format!("shell sandbox: {}", sandbox.name()),
        "`karta onboard system`; until then every shell command asks for approval",
    );
    if sandbox.isolated() && sandbox.sockets().is_some() {
        let fix =
            "update Karta and run `karta onboard system`; until it is fixed, don't rely on approved sites";
        match karta_tools::sandbox::find_ways_out(sandbox.as_ref()).await {
            Ok(found) if found.is_empty() => {
                r.add(true, Level::Fail, "commands reach the network only through Karta", "")
            }
            Ok(found) => {
                r.add(false, Level::Fail, format!("commands get past Karta to {}", found.join(" and ")), fix)
            }
            Err(e) => r.add(false, Level::Warn, format!("couldn't test the commands' network: {e:#}"), fix),
        };
    }
    r.add(
        which("git").is_some(),
        Level::Warn,
        "git",
        "sudo apt-get install -y git (needed for change previews)",
    );
    r.add(
        karta_tools::find_browser().is_some(),
        Level::Warn,
        "Chrome or Chromium",
        "`karta onboard system` (screenshots and browser tools)",
    );

    let agents = match load_agents(&cfg.agents_dir()) {
        Ok(a) => {
            r.add(!a.is_empty(), Level::Fail, format!("{} agent(s)", a.len()), "`karta onboard team`");
            a
        }
        Err(e) => {
            r.add(false, Level::Fail, format!("agents: {e:#}"), "fix that agent.toml");
            Vec::new()
        }
    };

    match ob.vault() {
        Err(_) if karta_vault::needs_sudo(&paths.home) => {
            r.add(
                true,
                Level::Fail,
                "vault is sealed (`sudo karta doctor` also checks the keys and bots)",
                "",
            );
        }
        Err(e) => {
            r.add(false, Level::Fail, format!("vault: {e:#}"), "`karta onboard workspace`");
        }
        Ok(vault) => {
            r.add(true, Level::Fail, "vault opens", "");
            let can_seal = cfg!(target_os = "linux")
                && ["systemctl", "systemd-creds"].iter().all(|p| which(p).is_some());
            r.0.extend(plain_key(&paths.home, can_seal));
            provider(&mut r, &ob).await;
            for a in &agents {
                let name = &a.file.name;
                let token = match a.file.telegram_bot.as_deref().and_then(parse_handle) {
                    Some(h) => vault.resolve(h, "telegram").await.ok(),
                    None => None,
                };
                let Some(token) = token else {
                    let (level, what) = if a.file.lead {
                        (Level::Fail, format!("{name}: no Telegram bot"))
                    } else {
                        (Level::Warn, format!("{name}: no Telegram bot yet, works through the lead's"))
                    };
                    r.add(false, level, what, "`karta onboard telegram`");
                    continue;
                };
                let me = tokio::time::timeout(
                    Duration::from_secs(15),
                    make_bot(token.expose_secret(), &cfg.telegram).get_me(),
                );
                match me.await {
                    Ok(Ok(me)) => r.add(true, Level::Fail, format!("{name}: @{}", me.username()), ""),
                    Ok(Err(teloxide::RequestError::Api(_))) => r.add(
                        false,
                        Level::Fail,
                        format!("{name}: Telegram rejects this bot token"),
                        "`karta onboard telegram`",
                    ),
                    _ => r.add(
                        false,
                        Level::Warn,
                        format!("{name}: Telegram not reachable"),
                        "check the network",
                    ),
                };
            }
        }
    }

    let owners = Owners::load(paths.state_dir(), &cfg.telegram.owners).all().await;
    r.add(
        !owners.is_empty(),
        Level::Fail,
        if owners.is_empty() { "no paired owner" } else { "paired with its owner" },
        "`karta onboard telegram`",
    );
    if owners.len() > 1 {
        let ids: Vec<String> = owners.iter().map(u64::to_string).collect();
        r.add(
            false,
            Level::Warn,
            format!("{} Telegram accounts can give orders ({}); Karta is made for one", ids.len(), ids.join(", ")),
            "keep only your id in `owners` under [telegram] in config.toml, or if none is there, run `karta pair --replace`",
        );
    }
    tailscale(&mut r, &ob).await;
    if cfg!(target_os = "linux") && which("systemctl").is_some() {
        r.add(
            crate::steps::service_active(&ob).await,
            Level::Warn,
            "karta service is running",
            "`karta onboard service`, or see `journalctl -u karta -e`",
        );
    }
    r.0
}

async fn provider(r: &mut Report, ob: &Onboard) {
    let p = match ob.provider().await {
        Ok(p) => p,
        Err(e) => {
            r.add(false, Level::Fail, format!("provider key: {e:#}"), "`karta onboard provider`");
            return;
        }
    };
    let checked = async { p.check_key().await.and(p.list_models().await) };
    match checked.await {
        Ok(available) => {
            r.add(true, Level::Fail, format!("provider answers ({} models)", available.len()), "");
            let models = &ob.cfg.models;
            for role in models.missing() {
                let level = if role == "embedding" { Level::Warn } else { Level::Fail };
                r.add(false, level, format!("no model is chosen for `{role}`"), "`karta onboard models`");
            }
            let all = models.roles.keys().flat_map(|r| models.list(r).into_iter().map(move |id| (r, id)));
            for (role, id) in all {
                // Aliases (`syn:`, `infinite:`) may not be in the list.
                if role != "embedding" && id.starts_with("hf:") && !available.contains(&id) {
                    r.add(
                        false,
                        Level::Warn,
                        format!("model {role} = {id} isn't in your plan's list"),
                        "`karta onboard models`",
                    );
                }
            }
        }
        Err(e) => {
            r.add(
                false,
                Level::Fail,
                format!("provider: {e:#}"),
                "check the network, or `karta onboard provider`",
            );
        }
    }
    // The others count against the plan, so they aren't asked just to check.
    let list = ob.cfg.models.list("background");
    if let Some(background) = list.first().filter(|m| m.starts_with("infinite:")) {
        let messages = vec![Message::user("Answer with ok.")];
        let req = ChatRequest { model: background.clone(), messages, background: true, ..Default::default() };
        let answer = tokio::time::timeout(Duration::from_secs(60), p.chat(req)).await;
        let wrong = match answer {
            Ok(Ok(_)) => None,
            Ok(Err(e)) => Some(format!("{e:#}")),
            Err(_) => Some("no answer within a minute".into()),
        };
        if let Some(e) = wrong {
            r.add(
                false,
                Level::Warn,
                match list.get(1..).filter(|l| !l.is_empty()) {
                    Some(l) => format!(
                        "nightly learning: `{background}` doesn't answer ({e}); next in your list: `{}`, which may count against your plan",
                        l.join("`, `")
                    ),
                    None => format!("nightly learning: `{background}` doesn't answer ({e}), and there is no other in your list"),
                },
                "`karta onboard models`, or a plan that has it",
            );
        }
    }
    let quota = p.quotas().await.ok().as_ref().and_then(karta_providers::describe_quota);
    let p = Arc::new(p);
    let mut wrong: Option<String> = None;
    let mut helper = None;
    for model in ob.cfg.models.list("embedding") {
        if model == NO_EMBEDDING || (model != BUILT_IN_EMBEDDING && !p.can_embed()) {
            continue;
        }
        let answer = if model == BUILT_IN_EMBEDDING {
            Ok(vec![])
        } else {
            p.embedder(&model).embed(&["test".into()]).await
        };
        match answer {
            Ok(_) => {
                helper = Some(model);
                break;
            }
            Err(e) => wrong = wrong.or(Some(format!("{e:#}"))),
        }
    }
    if let Some(e) = wrong {
        let then = match helper {
            Some(m) => format!("memory search uses `{m}` from your list, from the next start or night"),
            None => "memory finds things by words only".into(),
        };
        r.add(false, Level::Warn, format!("embeddings: {e}; {then}"), "`karta onboard models`");
    }
    if let Some(q) = quota {
        r.add(true, Level::Warn, format!("quota: {q}"), "");
    }
}

/// The key that opens the vault lies next to it, and could be sealed.
fn plain_key(home: &std::path::Path, can_seal: bool) -> Option<Check> {
    (can_seal && home.join("vault.key").is_file()).then(|| Check {
        level: Level::Warn,
        what: "the vault key is a plain file on this machine".into(),
        fix: "`karta onboard service` can seal it".into(),
    })
}

async fn tailscale(r: &mut Report, ob: &Onboard) {
    let fix = "`karta onboard tailscale`";
    let g = &ob.cfg.gateway;
    if g.tailnet_host().is_none() {
        r.add(
            false,
            Level::Warn,
            "Tailscale isn't set up yet: no previews, key page or console on your phone",
            "`karta onboard tailscale link`",
        );
        return;
    }
    let ts = ob.ts_read();
    let st = match ts.status().await {
        Ok(s) => s,
        Err(e) => {
            r.add(false, Level::Warn, format!("tailscale: {e:#}"), fix);
            return;
        }
    };
    if !r.add(st.running(), Level::Fail, format!("tailscale is {}", st.backend_state), fix) {
        return;
    }
    r.add(st.https_enabled(), Level::Fail, "tailnet HTTPS certificates", fix);
    r.add(
        g.public_host.as_deref() == Some(st.dns_name.as_str()),
        Level::Fail,
        format!("tailnet name {}", st.dns_name),
        format!("config has {:?}; run {fix}", g.public_host.as_deref().unwrap_or("none")),
    );
    match ts.serve_status().await {
        Ok(s) => {
            let target = format!("http://{}", g.listen);
            r.add(
                s.proxies_to(g.public_port, &target),
                Level::Fail,
                format!("route :{} → {target}", g.public_port),
                fix,
            );
            let public = s.route(g.public_port).is_some_and(|r| r.funnel);
            r.add(
                !public,
                Level::Fail,
                "Karta's port is private (no Funnel)",
                format!("tailscale funnel --https={} off", g.public_port),
            );
        }
        Err(e) => {
            r.add(false, Level::Fail, format!("tailscale serve: {e:#}"), fix);
        }
    }
    let linked = std::fs::read_to_string(ob.paths.state_dir().join("logins.json"))
        .is_ok_and(|s| s.contains('@'))
        || !g.allowed_logins.is_empty();
    r.add(
        linked,
        Level::Fail,
        "a device is linked for previews and keys",
        "`karta onboard link`, or /setup in Telegram",
    );
}

/// Print the report; returns the number of failures.
pub async fn run(paths: &KartaPaths) -> usize {
    let checks = checks(paths).await;
    for c in &checks {
        println!("{}", c.line());
    }
    let count = |l| checks.iter().filter(|c| c.level == l).count();
    let (fails, warns) = (count(Level::Fail), count(Level::Warn));
    println!(
        "\n{}",
        if fails + warns == 0 {
            "All good.".into()
        } else {
            format!("{fails} problem(s), {warns} warning(s).")
        }
    );
    fails
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn without_tailscale_there_is_one_warning() {
        let dir = tempfile::tempdir().unwrap();
        let ob = Onboard::new(KartaPaths::at(dir.path()), true).unwrap();
        let mut r = Report::default();
        tailscale(&mut r, &ob).await;
        assert_eq!(r.0.len(), 1);
        assert_eq!(r.0[0].level, Level::Warn);
        assert!(r.0[0].line().contains("Tailscale isn't set up yet"), "{}", r.0[0].line());
    }

    #[test]
    fn an_open_vault_key_is_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(plain_key(dir.path(), true), None);
        std::fs::write(dir.path().join("vault.key"), "k").unwrap();
        assert_eq!(plain_key(dir.path(), true).unwrap().level, Level::Warn);
        assert_eq!(plain_key(dir.path(), false), None, "nothing the owner could do");
    }

    #[tokio::test]
    async fn missing_config_is_reported_not_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let c = checks(&KartaPaths::at(dir.path())).await;
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].level, Level::Fail);
        assert!(c[0].line().contains("karta onboard"));
    }
}
