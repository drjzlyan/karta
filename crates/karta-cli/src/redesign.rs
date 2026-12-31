//! Changing the team from Telegram: `/team redesign`, `/team bot` and
//! `/agent new`.
//!
//! The model proposes, the owner approves, and only what differs is written, so
//! what the owner changed by hand (characters, skills, step limits) stays.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use karta_channels::telegram::make_bot;
use karta_channels::updates::{self, NewBot};
use karta_core::config::{AgentDef, load_agents};
use karta_core::notify::{Button, Notice, Notifier};
use karta_core::secret::{handle, parse_handle};
use karta_core::{Origin, SecretStore};
use karta_onboard::bots;
use karta_onboard::steps::TOOL_NAMES;
use karta_onboard::steps::telegram::{capitalize, configure};
use karta_onboard::team::{self, MemberSpec, TeamSpec};
use secrecy::{ExposeSecret, SecretString};
use teloxide::prelude::Requester;

use crate::daemon::Daemon;

const ROLES: [&str; 3] = ["main", "small", "vision"];
/// What the model writes for a character it leaves alone.
const SAME: &str = "UNCHANGED";

/// The team as it is now, in the form the designer works with.
fn describe(agents: &[AgentDef]) -> TeamSpec {
    let member = |a: &AgentDef| MemberSpec {
        name: a.file.name.clone(),
        role: a.file.role.clone(),
        lead: a.file.lead,
        // One that uses a model of its own keeps it, unless the role changes.
        model_role: if ROLES.contains(&a.file.model.as_str()) { a.file.model.clone() } else { "main".into() },
        tools: a.file.tools.clone(),
        skills: a.file.skills.clone(),
        soul: a.soul.trim().into(),
        delegates_to: a.file.delegates_to.clone(),
    };
    TeamSpec { team_name: "team".into(), members: agents.iter().map(member).collect() }
}

/// What is different about a member, in words for the owner.
fn changes(old: &MemberSpec, new: &MemberSpec) -> Vec<String> {
    let mut c = Vec::new();
    if old.role != new.role {
        c.push(format!("role: {}", new.role));
    }
    if old.lead != new.lead {
        c.push(if new.lead { "becomes the lead".into() } else { "is no longer the lead".into() });
    }
    if old.model_role != new.model_role {
        c.push(format!("model: {}", new.model_role));
    }
    if old.tools != new.tools {
        c.push(format!(
            "extra tools: {}",
            if new.tools.is_empty() { "none".into() } else { new.tools.join(", ") }
        ));
    }
    if old.delegates_to != new.delegates_to {
        let to = if new.delegates_to.is_empty() { "nobody".into() } else { new.delegates_to.join(", ") };
        c.push(format!("hands work to: {to}"));
    }
    if old.soul != new.soul {
        c.push("new character".into());
    }
    c
}

/// The differences, or `None` if there are none.
fn card(old: &TeamSpec, new: &TeamSpec) -> Option<String> {
    let mut lines = Vec::new();
    for m in &new.members {
        match old.members.iter().find(|o| o.name == m.name) {
            None => lines.push(format!("➕ {} — {}", m.name, m.role)),
            Some(o) => {
                let c = changes(o, m);
                if !c.is_empty() {
                    lines.push(format!("✏️ {} — {}", m.name, c.join("; ")));
                }
            }
        }
    }
    for o in old.members.iter().filter(|o| !new.members.iter().any(|m| m.name == o.name)) {
        lines.push(format!("➖ {} leaves. Its files are kept in retired-agents.", o.name));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Write only what differs. Returns the names of those who leave.
fn apply(ws: &Path, agents: &[AgentDef], old: &TeamSpec, new: &TeamSpec) -> anyhow::Result<Vec<String>> {
    for m in &new.members {
        let pair = agents.iter().zip(&old.members).find(|(a, _)| a.file.name == m.name);
        let Some((a, o)) = pair else {
            team::write_member(m, ws)?;
            continue;
        };
        let mut a = a.clone();
        if o.model_role != m.model_role {
            a.file.model = m.model_role.clone();
        }
        a.file.role = m.role.clone();
        a.file.lead = m.lead;
        a.file.tools = m.tools.clone();
        a.file.delegates_to = m.delegates_to.clone();
        if o != m {
            a.save()?;
        }
        if o.soul != m.soul {
            // The owner may have written the old one.
            std::fs::write(a.dir.join("SOUL.before-redesign.md"), &a.soul)?;
            std::fs::write(a.dir.join("SOUL.md"), format!("{}\n", m.soul.trim()))?;
        }
    }
    let gone = |o: &&MemberSpec| !new.members.iter().any(|m| m.name == o.name);
    Ok(old.members.iter().filter(gone).map(|o| o.name.clone()).collect())
}

impl Daemon {
    fn agents_now(&self) -> anyhow::Result<Vec<AgentDef>> {
        load_agents(&self.rt.config.agents_dir())
    }

    async fn reply(&self, origin: &Origin, text: &str) {
        if let Some(m) = self.members.get(&origin.agent)
            && let Err(e) = m.notifier.deliver(origin, text).await
        {
            tracing::warn!("could not answer: {e:#}");
        }
    }

    /// Restart with the new team, once Telegram knows the command was handled.
    async fn restart_soon(&self) {
        tokio::time::sleep(Duration::from_secs(1)).await;
        self.restart.notify_one();
    }

    /// Run one change to the team in the background and report how it went.
    fn in_background<F>(self: &Arc<Self>, origin: &Origin, work: F)
    where
        F: Future<Output = anyhow::Result<Option<String>>> + Send + 'static,
    {
        let (d, origin) = (self.clone(), origin.clone());
        tokio::spawn(async move {
            match work.await {
                Ok(Some(done)) => {
                    d.reply(&origin, &format!("{done}\n\nI'm restarting for this. It takes a few seconds."))
                        .await;
                    d.restart_soon().await;
                }
                Ok(None) => {}
                Err(e) => d.reply(&origin, &format!("The team stays as it is: {e:#}")).await,
            }
        });
    }

    pub fn redesign(self: &Arc<Self>, origin: &Origin, wish: &str) -> String {
        if wish.is_empty() {
            return "Tell me what to change, for example: /team redesign add someone who writes my newsletter".into();
        }
        let Ok(turn) = self.redesigning.clone().try_lock_owned() else {
            return "I'm already changing the team. Answer that proposal first.".into();
        };
        let (d, o, wish) = (self.clone(), origin.clone(), wish.to_string());
        self.in_background(origin, async move {
            let _turn = turn;
            d.propose(&o, &wish).await
        });
        "I'm working out the changes. You'll see them before anything happens.".into()
    }

    async fn propose(&self, origin: &Origin, wish: &str) -> anyhow::Result<Option<String>> {
        let ws = self.rt.config.workspace_dir();
        let state = self.rt.paths.state_dir();
        let agents = self.agents_now()?;
        let old = describe(&agents);
        let owner = std::fs::read_to_string(ws.join("memory").join("USER.md")).unwrap_or_default();
        let about = format!(
            "This team already works for the owner.\n\nAbout the owner:\n{owner}\n\n{}",
            bots::advice(&state)
        );
        let wish = format!(
            "{wish}\n\nReturn the whole team. Change only what the owner asks for and copy everything else exactly, names \
             above all: a new name means a new bot. For a member whose character stays the same, write {SAME} as its soul."
        );
        let mut new = team::generate(
            self.rt.chat.as_ref(),
            &self.rt.config.models.resolve("main"),
            &about,
            Some(&old),
            Some(&wish),
            &ROLES.map(String::from),
            &TOOL_NAMES.map(String::from),
        )
        .await?;
        for m in &mut new.members {
            let before = old.members.iter().find(|o| o.name == m.name);
            if m.soul.trim() == SAME {
                m.soul = match before {
                    Some(o) => o.soul.clone(),
                    None => team::plain_soul(&m.name, &m.role),
                };
            }
            m.soul = m.soul.trim().into();
            if let Some(o) = before {
                m.skills = o.skills.clone();
            }
        }

        let have: Vec<String> = self.rt.vault.list().await?.into_iter().map(|m| m.name).collect();
        let has_bot = |name: &str| {
            let own =
                agents.iter().find(|a| a.file.name == name).and_then(|a| a.file.telegram_bot.as_deref());
            let default = format!("telegram/{name}");
            have.iter().any(|h| h == own.and_then(parse_handle).unwrap_or(&default))
        };
        let lead = new.members.iter().find(|m| m.lead).context("the proposal has no lead")?;
        if !has_bot(&lead.name) {
            bail!("{} would become the lead, and the lead needs its own bot first (see /team)", lead.name);
        }
        let Some(mut text) = card(&old, &new) else {
            self.reply(origin, "I found nothing to change. Try saying it differently.").await;
            return Ok(None);
        };
        let without = new.members.iter().filter(|m| !has_bot(&m.name)).count();
        if let Some(n) = bots::note(without, &state) {
            text.push_str(&format!("\n\n{n}"));
        }
        if !self.ask(origin, &format!("The team would change like this:\n\n{text}\n\nChange it?")).await? {
            self.reply(origin, "OK, the team stays as it is.").await;
            return Ok(None);
        }

        // The console may have been used while the owner was thinking.
        let agents = self.agents_now()?;
        ensure!(describe(&agents) == old, "it was changed somewhere else in the meantime; please ask again");
        for name in apply(&ws, &agents, &old, &new)? {
            karta_console::retire_agent(&ws, &self.rt.scheduler, &name)?;
        }
        let mut done = "The team is changed.".to_string();
        if without > 0 {
            done.push_str(" Send /team afterwards to give the new ones their own bot.");
        }
        if self.rt.config.telegram.group.is_some() && lead.name != self.lead {
            done.push_str(
                " Your group needs the new lead as an admin: run `karta onboard group` on the machine.",
            );
        }
        Ok(Some(done))
    }

    /// Ask a yes/no question in the chat. No answer in time means no.
    async fn ask(&self, origin: &Origin, text: &str) -> anyhow::Result<bool> {
        let m = self.members.get(&origin.agent).context("that agent isn't running")?;
        let (id, answer) = self.broker.register().await;
        let button =
            |label: &str, yes: u8| Button::Callback { label: label.into(), data: format!("ap:{id}:{yes}") };
        let n = Notice {
            text: text.into(),
            buttons: vec![vec![button("✅ Change it", 1), button("❌ Keep it", 0)]],
            photo: None,
        };
        let sent = m.notifier.notify(origin, n).await;
        let wait = Duration::from_secs(self.rt.config.telegram.approval_timeout_secs);
        let yes = match sent {
            Ok(()) => {
                matches!(tokio::time::timeout(wait, answer).await, Ok(Ok(karta_core::guard::Answer::Once)))
            }
            Err(e) => {
                self.broker.forget(&id).await;
                return Err(e);
            }
        };
        self.broker.forget(&id).await;
        Ok(yes)
    }

    /// `/agent new <name> <what it does>`
    pub fn new_agent(self: &Arc<Self>, origin: &Origin, args: &str) -> anyhow::Result<String> {
        let (name, role) =
            args.split_once(' ').map(|(n, r)| (n.to_lowercase(), r.trim())).unwrap_or_default();
        if role.is_empty() {
            return Ok(
                "Send a name and what it does, for example: /agent new scout looks things up for me".into()
            );
        }
        let turn =
            self.redesigning.clone().try_lock_owned().ok().context("the team is being changed right now")?;
        ensure!(
            team::valid_member_name(&name),
            "a name has only lowercase letters, digits and -, starts with a letter and has at most 20 characters"
        );
        let agents = self.agents_now()?;
        ensure!(!agents.iter().any(|a| a.file.name == name), "there is already an agent called {name}");
        ensure!(agents.len() < team::MAX_MEMBERS, "a team has at most {} agents", team::MAX_MEMBERS);
        let ws = self.rt.config.workspace_dir();
        team::write_member(&team::plain_member(&name, role, false), &ws)?;
        if let Some(mut lead) = agents.into_iter().find(|a| a.file.lead) {
            lead.file.delegates_to.push(name.clone());
            lead.save()?;
        }
        let done = format!("{name} joined the team. Send /team afterwards to give it its own bot.");
        self.in_background(origin, async move {
            let _turn = turn;
            Ok(Some(done))
        });
        Ok(format!("Adding {name}."))
    }

    /// Offer to add the bot of `name`, or of the first agent without one. One at
    /// a time, because using a new bot takes a restart, which ends other links.
    pub async fn offer_bot(self: &Arc<Self>, origin: &Origin, name: &str) -> Option<Notice> {
        let without = |a: &&karta_core::config::AgentDef| {
            !self.members.get(&a.file.name).is_some_and(|m| m.has_bot)
                && (name.is_empty() || a.file.name == name)
        };
        let agent = self.rt.agents.iter().find(without)?.clone();
        let name = agent.file.name.clone();
        let secret = agent.file.telegram_bot.as_deref().and_then(parse_handle).map(String::from);
        let secret = secret.unwrap_or_else(|| format!("telegram/{name}"));
        let reason = format!("The token @BotFather gave you for {name}");
        // Without Tailscale, the owner can't open the page for a token.
        if self.rt.config.gateway.owner_base().is_none() {
            return Some(self.offer_bot_without_page(&name).await);
        }
        let (url, saved) = self
            .rt
            .gateway
            .open_secret_request(&secret, vec!["telegram".into()], &reason, &origin.agent)
            .await;
        let paste = |label: &str| vec![Button::Url { label: label.into(), url: url.clone() }];
        let username = team::suggest_username(&name);
        let (mut text, buttons) = match self.creation_link(&name, &username).await {
            Ok(link) => (
                format!("{name} has no bot yet. Tap the button and confirm the name; I do the rest."),
                vec![
                    vec![Button::Url { label: format!("Create {name}'s bot"), url: link }],
                    paste("I have a token from @BotFather"),
                ],
            ),
            Err(e) => {
                tracing::warn!("can't create bots from here: {e:#}");
                let how = format!(
                    "{name} has no bot yet. To give it one:\n1. Send /newbot to @BotFather\n2. Name: {name}\n3. Username: \
                     {username} (any free one ending in bot)\n4. Tap the button and paste the token there, not in this chat. \
                     The link works once, for 10 minutes."
                );
                (how, vec![paste("Add the token")])
            }
        };
        text.push_str(&self.too_many_bots());
        let d = self.clone();
        self.in_background(origin, async move {
            // Not used in time: the owner can ask again.
            if saved.await.is_err() {
                return Ok(None);
            }
            let token = d.rt.vault.resolve(&secret, "telegram").await?;
            if let Err(e) = d.connect_bot(agent, &secret, &token).await {
                d.rt.vault.remove(&secret).await?;
                return Err(e.context(format!("I didn't keep that token for {name}")));
            }
            bots::record(&d.rt.paths.state_dir())?;
            Ok(Some(has_a_bot(&name)))
        });
        Some(Notice { text, buttons, photo: None })
    }

    /// Telegram tells us when the owner has created the bot (see `adopt_bot`).
    async fn offer_bot_without_page(&self, name: &str) -> Notice {
        let how = "run on the machine: karta onboard telegram";
        match self.creation_link(name, &team::suggest_username(name)).await {
            Ok(url) => Notice {
                text: format!(
                    "{name} has no bot yet. Tap the button and confirm the name; I do the rest. If you have a token \
                     from @BotFather, don't send it here, {how}{}",
                    self.too_many_bots()
                ),
                buttons: vec![vec![Button::Url { label: format!("Create {name}'s bot"), url }]],
                photo: None,
            },
            Err(e) => {
                tracing::warn!("can't create bots from here: {e:#}");
                let text = format!("{name} has no bot yet. To give it one, {how}");
                Notice { text, ..Default::default() }
            }
        }
    }

    fn too_many_bots(&self) -> String {
        if bots::left(&self.rt.paths.state_dir()) > 0 {
            return String::new();
        }
        format!(
            "\n\nYou created {} bots in the last day, so Telegram may ask you to wait until tomorrow.",
            bots::PER_DAY
        )
    }

    async fn creation_link(&self, name: &str, username: &str) -> anyhow::Result<String> {
        updates::allow_creating_bots(&self.lead_bot).await?;
        let me = self.lead_bot.get_me().await.ok().context("Telegram doesn't answer")?;
        Ok(updates::creation_link(me.username(), username, &capitalize(name)))
    }

    /// A bot was created through the lead's link, or one of ours got a new token.
    pub async fn adopt_bot(self: &Arc<Self>, new: NewBot) {
        // The link works for everyone who knows the lead's name.
        if !self.owners.is_owner(new.creator).await {
            tracing::warn!(user = new.creator, "ignoring a bot created by someone else");
            return;
        }
        let origin = Origin::new("telegram", &self.lead, new.creator.to_string());
        let mut known = None;
        for a in &self.rt.agents {
            if let Some(h) = a.file.telegram_bot.as_deref().and_then(parse_handle)
                && let Ok(t) = self.rt.vault.resolve(h, "telegram").await
                && bot_id(&t) == new.id.to_string()
            {
                known = Some(a);
            }
        }
        let without: Vec<&AgentDef> = self
            .rt
            .agents
            .iter()
            .filter(|a| !self.members.get(&a.file.name).is_some_and(|m| m.has_bot))
            .collect();
        let Some(agent) = known.or_else(|| meant_for(&new, &without)).cloned() else {
            let how = match self.rt.config.gateway.owner_base() {
                Some(_) => "Send /team bot and the agent's name, and use its token from @BotFather there.",
                None => {
                    "Run on the machine: karta onboard telegram. Its token from @BotFather goes in there, not in this chat."
                }
            };
            let text =
                format!("You created @{}, but I can't tell which agent it is for. {how}", new.username);
            return self.reply(&origin, &text).await;
        };
        let renewed = known.is_some();
        let d = self.clone();
        self.in_background(&origin, async move {
            let name = agent.file.name.clone();
            let secret = agent.file.telegram_bot.as_deref().and_then(parse_handle).map(String::from);
            let secret = secret.unwrap_or_else(|| format!("telegram/{name}"));
            let token = SecretString::from(updates::token_of(&d.lead_bot, new.id).await?);
            if renewed
                && d.rt.vault.resolve(&secret, "telegram").await?.expose_secret() == token.expose_secret()
            {
                return Ok(None);
            }
            // Saved first: an agent must not point at a token that isn't there.
            // It is Telegram's own answer, so there is no typing mistake to catch.
            d.rt.vault.put(&secret, token.clone(), vec!["telegram".into()]).await?;
            d.connect_bot(agent, &secret, &token).await?;
            if renewed {
                return Ok(Some(format!("{name}'s bot has a new token, and I saved it.")));
            }
            bots::record(&d.rt.paths.state_dir())?;
            Ok(Some(has_a_bot(&name)))
        });
    }

    async fn connect_bot(
        &self,
        mut agent: AgentDef,
        secret: &str,
        token: &SecretString,
    ) -> anyhow::Result<()> {
        // Two agents on one bot would take each other's messages.
        for other in self.rt.agents.iter().filter(|a| a.file.name != agent.file.name) {
            if let Some(h) = other.file.telegram_bot.as_deref().and_then(parse_handle)
                && let Ok(t) = self.rt.vault.resolve(h, "telegram").await
            {
                ensure!(bot_id(&t) != bot_id(token), "that is the bot of {}", other.file.name);
            }
        }
        let bot = make_bot(token.expose_secret(), &self.rt.config.telegram);
        // Without the details: they may contain the token.
        ensure!(bot.get_me().await.is_ok(), "Telegram doesn't accept it");
        configure(&bot, &agent).await;
        if agent.file.telegram_bot.is_none() {
            agent.file.telegram_bot = Some(handle(secret));
            agent.save()?;
        }
        Ok(())
    }
}

/// A token starts with the bot's id.
fn bot_id(token: &SecretString) -> &str {
    token.expose_secret().split(':').next().unwrap_or_default()
}

fn has_a_bot(name: &str) -> String {
    format!("{name} has its own bot now. Open it and press Start, so it can write to you.")
}

/// Which agent a new bot is for. The owner can change both suggested names.
fn meant_for<'a>(new: &NewBot, without: &[&'a AgentDef]) -> Option<&'a AgentDef> {
    let by_name = without.iter().find(|a| new.name.eq_ignore_ascii_case(&a.file.name));
    let by_username = || {
        let user = new.username.to_ascii_lowercase();
        without.iter().find(|a| user.starts_with(&team::username_start(&a.file.name)))
    };
    let only = || without.first().filter(|_| without.len() == 1);
    by_name.or_else(by_username).or_else(only).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_redesign_writes_only_what_differs() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        for (name, lead) in [("vega", true), ("scout", false), ("forge", false)] {
            team::write_member(&team::plain_member(name, "helps", lead), ws).unwrap();
        }
        // Things the designer knows nothing about.
        let edit = |name: &str, f: &dyn Fn(&mut AgentDef)| {
            let mut a =
                load_agents(&ws.join("agents")).unwrap().into_iter().find(|a| a.file.name == name).unwrap();
            f(&mut a);
            a.save().unwrap();
        };
        edit("vega", &|a| {
            a.file.max_steps = 99;
            a.file.model = "syn:special".into();
            a.file.basic_tools = false;
        });
        std::fs::write(ws.join("agents/scout/SOUL.md"), "Written by the owner.\n").unwrap();

        let agents = load_agents(&ws.join("agents")).unwrap();
        let old = describe(&agents);
        assert!(card(&old, &old).is_none());
        let mut new = old.clone();
        new.members.retain(|m| m.name != "forge");
        new.members.push(team::plain_member("quill", "writes", false));
        let at = |t: &TeamSpec, n: &str| t.members.iter().position(|m| m.name == n).unwrap();
        let vega = at(&new, "vega");
        new.members[vega].delegates_to = vec!["quill".into()];
        let text = card(&old, &new).unwrap();
        for want in ["➕ quill — writes", "✏️ vega — hands work to: quill", "➖ forge leaves"] {
            assert!(text.contains(want), "{text}");
        }
        assert!(!text.contains("scout"));

        assert_eq!(apply(ws, &agents, &old, &new).unwrap(), ["forge"]);
        let now = load_agents(&ws.join("agents")).unwrap();
        let vega = now.iter().find(|a| a.file.name == "vega").unwrap();
        assert_eq!(
            (vega.file.max_steps, vega.file.model.as_str(), vega.file.basic_tools),
            (99, "syn:special", false)
        );
        assert_eq!(vega.file.delegates_to, ["quill"]);
        assert_eq!(now.iter().find(|a| a.file.name == "scout").unwrap().soul, "Written by the owner.\n");
        assert!(now.iter().any(|a| a.file.name == "quill"));
    }

    #[test]
    fn a_new_bot_finds_its_agent() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["scout", "forge"] {
            team::write_member(&team::plain_member(name, "helps", false), dir.path()).unwrap();
        }
        let agents = load_agents(&dir.path().join("agents")).unwrap();
        let all: Vec<&AgentDef> = agents.iter().collect();
        let bot = |name: &str, username: &str| NewBot {
            creator: 1,
            id: 2,
            name: name.into(),
            username: username.into(),
        };
        let who = |b: NewBot, of: &[&AgentDef]| meant_for(&b, of).map(|a| a.file.name.clone());
        assert_eq!(who(bot("Scout", "my_own_bot"), &all).as_deref(), Some("scout"));
        assert_eq!(who(bot("Jim", "Karta_forge_12ab_bot"), &all).as_deref(), Some("forge"));
        assert_eq!(who(bot("Jim", "jim_bot"), &all), None);
        assert_eq!(who(bot("Jim", "jim_bot"), &all[..1]), Some(all[0].file.name.clone()));
        assert_eq!(who(bot("Jim", "jim_bot"), &[]), None);
    }
}
