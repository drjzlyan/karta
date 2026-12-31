//! `karta run`: every bot, the gateway, and everything Karta does on its own.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use async_trait::async_trait;
use karta_channels::Owners;
use karta_channels::telegram::{
    BotCtx, BotExit, CommandHandler, TelegramApprover, TelegramNotifier, make_bot, run_bot,
};
use karta_core::config::KartaPaths;
use karta_core::guard::{ApprovalBroker, ApprovalGuard};
use karta_core::notify::{Button, Notice, Notifier};
use karta_core::secret::parse_handle;
use karta_core::team::HandoffWatcher;
use karta_core::{Agent, Incoming, Origin, SecretStore, Situation};
use karta_memory::Changes;
use karta_onboard::Onboard;
use karta_onboard::doctor::{self, Level};
use karta_onboard::first_days::{self, FirstDays};
use karta_scheduler::{Fire, Task};
use secrecy::ExposeSecret;
use teloxide::Bot;
use tracing::{error, info, warn};

use crate::runtime::Runtime;

pub struct Member {
    agent: Arc<Agent>,
    pub notifier: Arc<TelegramNotifier>,
    /// Without one, the agent works through the lead: it takes handed-over and
    /// scheduled work, and its messages come from the lead's bot.
    pub has_bot: bool,
}

pub struct Daemon {
    pub rt: Runtime,
    pub owners: Arc<Owners>,
    /// The lead's bot, which can create the others.
    pub lead_bot: Bot,
    pub members: BTreeMap<String, Member>,
    pub lead: String,
    pub broker: ApprovalBroker,
    pub restart: Arc<tokio::sync::Notify>,
    /// Held while the team is being changed from Telegram.
    pub redesigning: Arc<tokio::sync::Mutex<()>>,
}

impl Daemon {
    /// Tell every owner something, through the lead's bot.
    async fn tell_owners(&self, text: &str) {
        self.notify_owners(Notice { text: text.into(), ..Default::default() }).await;
    }

    /// Whether it arrived.
    async fn notify_owners(&self, n: Notice) -> bool {
        let Some(lead) = self.members.get(&self.lead) else { return false };
        let mut arrived = false;
        for o in self.owners.all().await {
            let origin = Origin::new("telegram", &self.lead, o.to_string());
            let sent = match n.buttons.is_empty() {
                // This may be long.
                true => lead.notifier.deliver(&origin, &n.text).await,
                false => lead.notifier.notify(&origin, n.clone()).await,
            };
            match sent {
                Ok(()) => arrived = true,
                Err(e) => warn!("could not reach an owner: {e:#}"),
            }
        }
        arrived
    }

    /// The first message after the wizard, once there is someone to get it.
    async fn say_hello(self: Arc<Self>) {
        while FirstDays::waiting(&self.rt.paths) {
            let text = first_days::welcome(&self.lead);
            if self.owners.all().await.is_empty() {
                tokio::time::sleep(Duration::from_secs(2)).await;
            } else if self.notify_owners(Notice { text, ..Default::default() }).await {
                let mut f = FirstDays::load(&self.rt.paths).unwrap_or_default();
                f.welcomed = Some(chrono::Utc::now());
                if let Err(e) = f.save(&self.rt.paths) {
                    return error!("could not note that the owner was welcomed: {e:#}");
                }
            } else {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
        }
    }

    /// Say three times in the first month what is open, unless told to stop.
    async fn remind_of_setup(self: Arc<Self>) {
        loop {
            // Read each time: the wizard and the button write there too.
            let due = FirstDays::load(&self.rt.paths).and_then(|f| f.due(chrono::Utc::now()));
            if let Some(reminded) = due {
                let arrived = match Onboard::new(self.rt.paths.clone(), true) {
                    Ok(ob) => match first_days::reminder(&ob).await {
                        Some(notice) => self.notify_owners(notice).await,
                        None => true,
                    },
                    // Someone is editing config.toml.
                    Err(_) => false,
                };
                // Again, as the button may have been pressed in the meantime.
                let now = FirstDays::load(&self.rt.paths).filter(|_| arrived);
                if let Some(f) = now
                    && let Err(e) = (FirstDays { reminded, ..f }).save(&self.rt.paths)
                {
                    // Better none than the same one every ten minutes.
                    return error!("could not note that the owner was reminded: {e:#}");
                }
            }
            tokio::time::sleep(Duration::from_secs(600)).await;
        }
    }

    /// Notes about new rules and questions about old ones, until each has arrived.
    async fn rule_notes(self: Arc<Self>) {
        loop {
            match self.rt.memory.untold_rules() {
                Ok(notes) => {
                    for (note, rules) in notes {
                        if self.notify_owners(note).await
                            && let Err(e) = self.rt.memory.told(&rules)
                        {
                            error!("could not note that the owner knows a rule: {e:#}");
                        }
                    }
                }
                Err(e) => error!("could not read the rules: {e:#}"),
            }
            match self.rt.memory.rule_questions() {
                Ok(questions) => {
                    for (question, about) in questions {
                        if self.notify_owners(question).await
                            && let Err(e) = self.rt.memory.changes_told(&about)
                        {
                            error!("could not note that the owner was asked about a rule: {e:#}");
                        }
                    }
                }
                Err(e) => error!("could not read which rules may have changed: {e:#}"),
            }
            tokio::time::sleep(Duration::from_secs(5 * 60)).await;
        }
    }

    /// Run a turn nobody typed. `quiet`: a reply starting with this is not sent.
    async fn own_turn(&self, origin: Origin, msg: Incoming, quiet: Option<&str>) {
        let Some(m) = self.members.get(&origin.agent) else {
            warn!(agent = %origin.agent, "scheduled work for an agent that isn't running");
            return;
        };
        let reply = match m.agent.handle(&origin, msg).await {
            Ok(r) => r,
            Err(e) => format!("⚠️ A scheduled task failed: {}", m.agent.redact(&format!("{e:#}")).await),
        };
        if reply.trim().is_empty() || quiet.is_some_and(|q| reply.trim().starts_with(q)) {
            return;
        }
        if let Err(e) = m.notifier.deliver(&origin, &reply).await {
            error!("could not deliver a scheduled reply: {e:#}");
        }
    }

    async fn nightly(self: Arc<Self>) {
        let at = self.rt.config.automation.sleep_at.clone();
        if at.is_empty() {
            return;
        }
        let Some((h, m)) = at.split_once(':') else {
            warn!("automation.sleep_at must look like 03:30");
            return;
        };
        let cron = format!("{} {} * * *", m.trim(), h.trim());
        loop {
            let next = match karta_scheduler::next_run(&cron, chrono::Local::now()) {
                Ok(n) => n,
                Err(e) => return warn!("automation.sleep_at: {e:#}"),
            };
            // Short naps, so a suspended machine or a clock change is noticed.
            while chrono::Local::now() < next {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
            let night = consolidate(&self.rt).await;
            if let Some(text) = night.note.clone()
                && self.notify_owners(Notice { text, ..Default::default() }).await
            {
                night.told(&self.rt);
            }
        }
    }

    /// Learn from chats soon after they end, so that all agents know by midday
    /// what was said in the morning.
    async fn learn_by_day(self: Arc<Self>) {
        let Some(pause) = self.rt.config.automation.learn_after() else { return };
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            for a in &self.rt.agents {
                if self.rt.provider.saving() {
                    break;
                }
                let name = &a.file.name;
                match self.rt.memory.learn_quiet(name, pause).await {
                    Ok(true) => info!(agent = %name, "learned from a chat"),
                    Ok(false) => {}
                    Err(e) => warn!(agent = %name, "could not learn from a chat, will try again: {e:#}"),
                }
            }
        }
    }

    /// Make new messages searchable by meaning, and after an upgrade all of them.
    async fn prepare_chats(self: Arc<Self>) {
        loop {
            if let Err(e) = self.rt.memory.prepare().await {
                error!("could not prepare the chats for search: {e:#}");
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    }

    async fn heartbeat(self: Arc<Self>) {
        let every = self.rt.config.automation.heartbeat_minutes;
        if every == 0 {
            return;
        }
        loop {
            tokio::time::sleep(Duration::from_secs(every.max(5) * 60)).await;
            if self.rt.provider.saving() {
                continue;
            }
            let Some(owner) = self.owners.all().await.first().copied() else { continue };
            for def in &self.rt.agents {
                let Ok(list) = std::fs::read_to_string(def.dir.join("HEARTBEAT.md")) else { continue };
                if list.trim().is_empty() {
                    continue;
                }
                let origin = Origin::new("heartbeat", &def.file.name, owner.to_string());
                let msg = heartbeat(&list);
                self.own_turn(origin.clone(), msg, Some(NOTHING_TO_SAY)).await;
                if let Some(m) = self.members.get(&def.file.name) {
                    m.agent.reset(&origin).await;
                }
            }
        }
    }

    /// Say when another model of the owner's list has to step in.
    async fn model_notes(self: Arc<Self>) {
        loop {
            for note in self.rt.chat.next_notes().await {
                self.tell_owners(&note).await;
            }
        }
    }

    /// Keep the last requests of the plan for the owner, and say so once.
    async fn quota_watch(self: Arc<Self>) {
        let mut told = false;
        loop {
            let quota = self.rt.provider.quotas().await.ok();
            if let Some(left) = quota.as_ref().and_then(karta_providers::quota_left) {
                self.rt.provider.set_saving(left < 0.25);
                if left < 0.10 && !told {
                    let line = quota.as_ref().and_then(karta_providers::describe_quota).unwrap_or_default();
                    self.tell_owners(&format!(
                        "🪫 My model plan is nearly used up: {line}. Background work waits until there is more."
                    ))
                    .await;
                }
                told = left < 0.10;
            }
            tokio::time::sleep(Duration::from_secs(300)).await;
        }
    }

    /// Report problems when they appear, not every time.
    async fn checkups(self: Arc<Self>) {
        let hours = self.rt.config.automation.doctor_hours;
        if hours == 0 {
            return;
        }
        let mut known: BTreeSet<String> = BTreeSet::new();
        tokio::time::sleep(Duration::from_secs(60)).await;
        loop {
            let failing: Vec<doctor::Check> =
                doctor::checks(&self.rt.paths).await.into_iter().filter(|c| c.level == Level::Fail).collect();
            let new: Vec<String> =
                failing.iter().filter(|c| !known.contains(&c.what)).map(doctor::Check::line).collect();
            if !new.is_empty() {
                self.tell_owners(&format!("🩺 My checkup found a problem:\n\n{}", new.join("\n"))).await;
            }
            known = failing.into_iter().map(|c| c.what).collect();
            tokio::time::sleep(Duration::from_secs(hours * 3600)).await;
        }
    }
}

/// What the owner should know in the morning.
pub struct Night {
    pub note: Option<String>,
    changes: Option<Changes>,
}

impl Night {
    /// The note has arrived. Until then, what changed is told again.
    pub fn told(&self, rt: &Runtime) {
        if let Some(c) = &self.changes
            && let Err(e) = rt.memory.changes_told(c)
        {
            error!("could not note that the owner knows what changed: {e:#}");
        }
    }
}

/// The nightly memory work for all agents. The note is about what the owner
/// should check, also from the day. About new rules they hear separately.
pub async fn consolidate(rt: &Runtime) -> Night {
    let mut notes = Vec::new();
    let mut full = None;
    // Before anything is learned: new facts are compared by it.
    if let Some(search) = &rt.search {
        match search.choose(&rt.memory).await {
            Ok(note) => notes.extend(note),
            Err(e) => error!("could not choose the model for memory search: {e:#}"),
        }
        rt.memory.fill_in().await;
    }
    for a in &rt.agents {
        let name = &a.file.name;
        match rt.memory.sleep(name).await {
            Ok(r) => {
                info!(agent = %name, learned = r.learned.len(), merged = r.merged, changed = r.changed.len(), "memory consolidated");
            }
            Err(e) => error!(agent = %name, "memory consolidation failed, will continue later: {e:#}"),
        }
    }
    let changes = rt.memory.changes_note().unwrap_or_else(|e| {
        error!("could not read what changed: {e:#}");
        None
    });
    notes.extend(changes.iter().map(|c| c.text.clone()));
    for a in &rt.agents {
        // Most rules are for all of them, so one question is enough.
        match rt.memory.rules_note(&a.file.name) {
            Ok(note) => full = full.or(note),
            Err(e) => error!("could not read the rules: {e:#}"),
        }
    }
    notes.extend(full);
    match rt.memory.learner_note() {
        Ok(note) => notes.extend(note),
        Err(e) => error!("could not see which model did the nightly work: {e:#}"),
    }
    match rt.memory.prepare().await {
        Ok(0) => {}
        Ok(left) => info!(left, "some messages are searched by words only for now"),
        Err(e) => error!("could not prepare the chats for search: {e:#}"),
    }
    if let Err(e) = rt.memory.tidy() {
        error!("tidying the memory's files failed: {e:#}");
    }
    Night { note: (!notes.is_empty()).then(|| notes.join("\n")), changes }
}

#[async_trait]
impl Fire for Daemon {
    async fn fire(&self, t: Task) {
        // Tasks made in `karta chat` have no Telegram chat, and the owner may have
        // another account by now: use the owner's. Group ids are negative.
        let known = match t.chat.parse::<i64>() {
            Ok(id) => id < 0 || self.owners.is_owner(id as u64).await,
            Err(_) => false,
        };
        let chat = match known {
            true => t.chat.clone(),
            false => match self.owners.all().await.first() {
                Some(o) => o.to_string(),
                None => return warn!("scheduled task {} has nobody to report to", t.id),
            },
        };
        let msg = Incoming { outside: t.outside, ..scheduled(&t.id, &t.prompt) };
        self.own_turn(Origin::new("telegram", &t.agent, chat), msg, None).await;
    }
}

/// The whole answer when a checklist has nothing for the owner.
pub const NOTHING_TO_SAY: &str = "HEARTBEAT_OK";

/// What an agent is sent to go through its `HEARTBEAT.md`.
pub fn heartbeat(list: &str) -> Incoming {
    let text = format!(
        "[Heartbeat] Go through this checklist. If nothing needs your owner's attention, answer exactly \
         {NOTHING_TO_SAY}.\n\n{}",
        list.trim()
    );
    Incoming { situation: Situation::Checklist, ..Incoming::automatic(text) }
}

/// What an agent is sent when a task it scheduled is due.
pub fn scheduled(id: &str, prompt: &str) -> Incoming {
    let text = format!("[Scheduled task {id}, which you set up earlier] {prompt}");
    Incoming { situation: Situation::Scheduled, ..Incoming::automatic(text) }
}

/// Long handoffs are cut in the group; the agents still see all of it.
const HANDOFF_CHARS: usize = 1500;

#[async_trait]
impl HandoffWatcher for Daemon {
    async fn said(&self, origin: &Origin, by: &str, text: &str) {
        let tg = &self.rt.config.telegram;
        // Group ids are negative. Work from a private chat stays private.
        let chat = match tg.group {
            _ if origin.channel == "telegram" && origin.chat.starts_with('-') => origin.chat.clone(),
            Some(group) if tg.show_private_handoffs => group.to_string(),
            _ => return,
        };
        let Some(m) = self.members.get(by).or(self.members.get(&self.lead)) else { return };
        let mut text = text.to_string();
        if let Some((cut, _)) = text.char_indices().nth(HANDOFF_CHARS) {
            text.truncate(cut);
            text.push('…');
        }
        if let Err(e) = m.notifier.deliver(&Origin::new("telegram", by, chat), &text).await {
            warn!("could not show a handoff in the group: {e:#}");
        }
    }
}

/// Slash commands. Set after construction, because the bots need the handler
/// and the handler needs the agents.
#[derive(Default)]
struct Commands(std::sync::OnceLock<Arc<Daemon>>);

const HELP: &str = "/status – what I'm using\n/stop – stop the current task\n/reset – start a new conversation\n\
    /model – show or change my model\n/previews – running previews\n/secrets – saved keys (names only)\n\
    /skills – what I know how to do\n/schedule – my scheduled tasks\n/team – who is on the team\n/team redesign … – change the team\n/agent new … – add an agent\n\
    /console – change agents, skills, memory and settings\n/setup – link a device, check the setup";

#[async_trait]
impl CommandHandler for Commands {
    async fn command(&self, origin: &Origin, name: &str, args: &str) -> Option<Notice> {
        let d = self.0.get()?;
        let agent = &d.members.get(&origin.agent)?.agent;
        let mut buttons = Vec::new();
        let or = |s: String, empty: &str| if s.is_empty() { empty.to_string() } else { s };
        let text = match name {
            "help" => HELP.to_string(),
            "status" => {
                let quota =
                    d.rt.provider.quotas().await.ok().as_ref().and_then(karta_providers::describe_quota);
                format!(
                    "{} — {}\nmodel: {}\ntools: {}\nquota: {}",
                    agent.spec.name,
                    agent.spec.role,
                    agent.model(),
                    agent.tool_names().len(),
                    quota.unwrap_or_else(|| "unknown".into())
                )
            }
            "agent" => match args.strip_prefix("new").map(str::trim) {
                Some(rest) => d.new_agent(origin, rest).unwrap_or_else(|e| format!("I can't add it: {e:#}")),
                None => {
                    "To add an agent, send a name and what it does: /agent new scout looks things up".into()
                }
            },
            "team" if args.starts_with("redesign") => {
                d.redesign(origin, args.trim_start_matches("redesign").trim())
            }
            "team" => {
                let line = |a: &karta_core::config::AgentDef| {
                    let on = d.members.get(&a.file.name).is_some_and(|m| m.has_bot);
                    let off = if on { "" } else { " (no bot yet, ask me instead)" };
                    format!("{} {} — {}{off}", if a.file.lead { "★" } else { "•" }, a.file.name, a.file.role)
                };
                let list: Vec<String> = d.rt.agents.iter().map(line).collect();
                let mut text = format!(
                    "{}\n\nTo change it: /team redesign and what you want, or /agent new with a name and what it does.",
                    list.join("\n")
                );
                let wanted = args.strip_prefix("bot").unwrap_or_default().trim();
                // The link to add a token must only reach the owner.
                if !origin.chat.starts_with('-')
                    && let Some(offer) = d.offer_bot(origin, wanted).await
                {
                    text.push_str(&format!("\n\n{}", offer.text));
                    buttons = offer.buttons;
                }
                text
            }
            "model" => {
                let models = &d.rt.config.models;
                if args.is_empty() {
                    let roles: Vec<String> = models
                        .roles
                        .keys()
                        .map(|r| format!("• {r} = {}", models.list(r).join(", then ")))
                        .collect();
                    format!(
                        "I use {}.\n\nChange it with /model <role or id>:\n{}",
                        agent.model(),
                        roles.join("\n")
                    )
                } else if !models.roles.contains_key(args) && !args.contains([':', '-']) {
                    format!("`{args}` is neither a role nor a model id.")
                } else {
                    let model = models.resolve(args);
                    let (ok, ms, why) =
                        karta_onboard::steps::models::tool_call_test(d.rt.provider.as_ref(), &model).await;
                    if ok {
                        agent.set_model(&model);
                        let saved = d.rt.agents.iter().find(|a| a.file.name == origin.agent).map(|a| {
                            let mut a = a.clone();
                            a.file.model = args.to_string();
                            a.save()
                        });
                        match saved {
                            Some(Ok(())) => format!("Now using {model} (tool test passed in {ms} ms)."),
                            _ => format!("Now using {model} until I restart; I couldn't save it."),
                        }
                    } else {
                        format!("Kept {}. {model} failed the tool test: {why}", agent.model())
                    }
                }
            }
            "previews" => {
                let opens = d.rt.config.gateway.owner_base().is_some();
                let only = if opens { "" } else { " (opens only on the machine)" };
                let list: Vec<String> =
                    d.rt.gateway
                        .previews
                        .list()
                        .await
                        .iter()
                        .map(|p| format!("• {} — {}{only}", p.title, p.url))
                        .collect();
                or(list.join("\n"), "No previews are running.")
            }
            "secrets" => {
                let list = d.rt.vault.list().await.unwrap_or_default();
                let lines: Vec<String> =
                    list.iter().map(|m| format!("• {} (for {})", m.name, m.scopes.join(", "))).collect();
                or(lines.join("\n"), "No keys saved.")
            }
            "skills" => {
                let list = d.rt.skills.for_agent(&origin.agent);
                list.iter()
                    .map(|s| format!("• {} — {}", s.name, s.description))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
            "schedule" => {
                let list = d.rt.scheduler.list(&origin.agent).unwrap_or_default();
                or(
                    list.iter().map(karta_scheduler::describe).collect::<Vec<_>>().join("\n"),
                    "Nothing scheduled.",
                )
            }
            "console" => {
                if origin.chat.starts_with('-') {
                    "Send me /console in our private chat.".to_string()
                } else {
                    let gateway = &d.rt.config.gateway;
                    match karta_console::sign_in_link(&d.rt.paths, &d.rt.config) {
                        Ok(url) => {
                            buttons.push(vec![Button::Url { label: "Open the console".into(), url }]);
                            "Your console link. It works once, on a linked device, for 10 minutes.".into()
                        }
                        Err(_) if gateway.owner_base().is_none() => karta_console::NEEDS_TAILSCALE.into(),
                        Err(e) => format!("I couldn't make a link: {e:#}"),
                    }
                }
            }
            "setup" => {
                // Group chats have negative ids; a link must only reach the owner.
                if origin.chat.starts_with('-') {
                    "Send me /setup in our private chat.".to_string()
                } else {
                    let checks = doctor::checks(&d.rt.paths).await;
                    let bad: Vec<String> =
                        checks.iter().filter(|c| c.level != Level::Ok).map(doctor::Check::line).collect();
                    let mut state =
                        if bad.is_empty() { "Everything looks good.".into() } else { bad.join("\n") };
                    if d.rt.config.gateway.tailnet_host().is_some() {
                        let url = d.rt.gateway.open_link_token().await;
                        buttons.push(vec![Button::Url { label: "Link this device".into(), url }]);
                        state.push_str("\n\nTo let a phone or laptop open previews and add keys, open the link on it (works once, 10 min).");
                    }
                    state
                }
            }
            _ => return None,
        };
        Some(Notice { text, buttons, photo: None })
    }

    async fn pressed(&self, data: &str) -> Option<String> {
        if let Some(answer) = self.0.get()?.rt.memory.pressed(data) {
            return Some(answer);
        }
        match first_days::stop_pressed(&self.0.get()?.rt.paths, data) {
            Ok(false) => {}
            Ok(true) => return Some("OK. `karta doctor` still lists what is open.".into()),
            Err(e) => return Some(format!("I couldn't save that: {e:#}")),
        }
        let id = karta_scheduler::cancel_pressed(data)?;
        Some(match self.0.get()?.rt.scheduler.cancel_any(id) {
            Ok(true) => "Task cancelled ✅".into(),
            Ok(false) => "This task already ran or was cancelled.".into(),
            Err(e) => format!("I couldn't cancel it: {e:#}"),
        })
    }
}

/// Returns true if the owner asked for a restart.
pub async fn run(paths: KartaPaths) -> anyhow::Result<bool> {
    karta_onboard::steps::seal::record_key_source(&paths);
    let rt = Runtime::load(paths).await?;
    karta_onboard::loaded::restarted(&rt.paths);
    let owners = Arc::new(Owners::load(rt.paths.state_dir(), &rt.config.telegram.owners));
    if owners.all().await.is_empty() {
        warn!("no owner paired yet: run `karta pair` and send /start <code> to a bot");
    }
    let broker = ApprovalBroker::new();
    let timeout = Duration::from_secs(rt.config.telegram.approval_timeout_secs);

    // Resolve every member's bot first so the lead bot can be a fallback
    // channel for members whose bot the owner hasn't started yet.
    let mut bots = Vec::new();
    for def in &rt.agents {
        let Some(handle) = def.file.telegram_bot.as_deref() else {
            info!(agent = %def.file.name, "no telegram_bot configured; works through the lead");
            continue;
        };
        let name = parse_handle(handle).context("telegram_bot must be a secret:// handle")?;
        match rt.vault.resolve(name, "telegram").await {
            Ok(t) => bots.push((def.clone(), make_bot(t.expose_secret(), &rt.config.telegram))),
            Err(e) => warn!(agent = %def.file.name, "{e}; run `karta onboard telegram`"),
        }
    }
    let lead = bots
        .iter()
        .find(|(d, _)| d.file.lead)
        .or(bots.first())
        .map(|(d, b)| (d.file.name.clone(), b.clone()));
    let Some((lead, lead_bot)) = lead else { bail!("no agent has a usable Telegram bot token") };

    // Servers start without a chat, so this goes to the owners through the lead's bot.
    let approver =
        Arc::new(TelegramApprover { bot: lead_bot.clone(), fallback: None, owners: owners.clone() });
    rt.ask_about_servers(Arc::new(ApprovalGuard::new(broker.clone(), approver, timeout)));

    let commands = Arc::new(Commands::default());
    let inbox = rt.config.workspace_dir().join("projects").join("inbox");
    let mut members = BTreeMap::new();
    let mut starts = Vec::new();
    for (def, bot) in bots {
        let name = def.file.name.clone();
        let fallback = (name != lead).then(|| lead_bot.clone());
        let approver = Arc::new(TelegramApprover {
            bot: bot.clone(),
            fallback: fallback.clone(),
            owners: owners.clone(),
        });
        let notifier = Arc::new(TelegramNotifier { bot: Some(bot.clone()), fallback });
        let guard = Arc::new(ApprovalGuard::new(broker.clone(), approver, timeout));
        let agent = rt.build_agent(&def, guard, notifier.clone())?;
        let ctx = BotCtx::new(
            agent.clone(),
            owners.clone(),
            broker.clone(),
            commands.clone(),
            inbox.clone(),
            name == lead,
        );
        members.insert(name.clone(), Member { agent, notifier, has_bot: true });
        starts.push((name, bot, ctx));
    }
    for def in rt.agents.iter().filter(|d| !starts.iter().any(|(n, _, _)| *n == d.file.name)) {
        let approver =
            Arc::new(TelegramApprover { bot: lead_bot.clone(), fallback: None, owners: owners.clone() });
        let notifier = Arc::new(TelegramNotifier { bot: None, fallback: Some(lead_bot.clone()) });
        let guard = Arc::new(ApprovalGuard::new(broker.clone(), approver, timeout));
        let agent = rt.build_agent(def, guard, notifier.clone())?;
        members.insert(def.file.name.clone(), Member { agent, notifier, has_bot: false });
    }
    let d = Arc::new(Daemon {
        rt,
        owners,
        lead_bot,
        members,
        lead,
        broker,
        restart: Arc::default(),
        redesigning: Arc::default(),
    });
    let _ = commands.0.set(d.clone());
    d.rt.directory.watch(d.clone());

    let mut tasks = tokio::task::JoinSet::new();
    let (new_bots, mut created) = tokio::sync::mpsc::unbounded_channel();
    for (name, bot, ctx) in starts {
        let new_bots = new_bots.clone();
        tasks.spawn(async move { (name, run_bot(bot, ctx, new_bots).await) });
    }
    let d3 = d.clone();
    tokio::spawn(async move {
        while let Some(bot) = created.recv().await {
            d3.adopt_bot(bot).await;
        }
    });
    info!(bots = tasks.len(), "karta is running");

    // Gateway: previews, generated files, key-entry page.
    let gw = d.rt.gateway.clone();
    karta_gateway::preview::remove_old_routes(&d.rt.paths.state_dir()).await;
    let restart = d.restart.clone();
    let (tell, mut told) = tokio::sync::mpsc::unbounded_channel::<String>();
    let console = karta_console::Console::new(karta_console::Parts {
        paths: d.rt.paths.clone(),
        gateway: gw.clone(),
        vault: d.rt.vault.clone(),
        provider: d.rt.provider.clone(),
        memory: d.rt.memory.clone(),
        skills: d.rt.skills.clone(),
        mcp: d.rt.mcp.clone(),
        scheduler: d.rt.scheduler.clone(),
        running: d.members.iter().filter(|(_, m)| m.has_bot).map(|(n, _)| n.clone()).collect(),
        restart: restart.clone(),
        tell,
    });
    let d2 = d.clone();
    tokio::spawn(async move {
        while let Some(text) = told.recv().await {
            d2.tell_owners(&text).await;
        }
    });
    let mut gateway_task =
        tokio::spawn(karta_gateway::serve_with(gw.clone(), karta_console::router(console)));
    let reaper = gw.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(300)).await;
            for id in reaper.previews.reap(Duration::from_secs(2 * 3600)).await {
                info!(preview = %id, "stopped old preview");
            }
        }
    });

    // Things Karta does on its own.
    tokio::spawn(d.rt.browsers.clone().run_reaper());
    let s = d.clone();
    tokio::spawn(async move {
        // Without a paired owner there is nobody to report to; tasks wait.
        while s.owners.all().await.is_empty() {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        s.rt.scheduler.clone().run(s.clone()).await
    });
    tokio::spawn(d.clone().nightly());
    tokio::spawn(d.clone().learn_by_day());
    tokio::spawn(d.clone().prepare_chats());
    tokio::spawn(d.clone().heartbeat());
    tokio::spawn(d.clone().checkups());
    tokio::spawn(d.clone().quota_watch());
    tokio::spawn(d.clone().model_notes());
    tokio::spawn(d.clone().rule_notes());
    tokio::spawn(d.clone().say_hello());
    tokio::spawn(d.clone().remind_of_setup());
    let mcp = d.rt.mcp.clone();
    tokio::spawn(async move { mcp.warm_up().await });

    // Exit non-zero if every bot dies or one stops unexpectedly, so systemd's
    // Restart=always brings the service back. SIGINT/SIGTERM exit cleanly.
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let result = loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break Ok(false),
            _ = sigterm.recv() => break Ok(false),
            _ = restart.notified() => {
                info!("restarting on request");
                break Ok(true);
            }
            g = &mut gateway_task => break Err(anyhow::anyhow!("gateway stopped: {:?}", g.map(|r| r.map_err(|e| e.to_string())))),
            joined = tasks.join_next() => match joined {
                None => break Err(anyhow::anyhow!("all Telegram bots stopped")),
                Some(Ok((name, BotExit::InvalidToken))) => {
                    warn!(agent = %name, "bot disabled until its token is fixed");
                    if tasks.is_empty() {
                        break Err(anyhow::anyhow!("no Telegram bot could start (all tokens rejected)"));
                    }
                }
                Some(Ok((name, BotExit::Stopped))) => break Err(anyhow::anyhow!("telegram bot for `{name}` stopped unexpectedly")),
                Some(Err(e)) => break Err(anyhow::anyhow!("a bot task crashed: {e}")),
            },
        }
    };
    info!("shutting down");
    // A tool call in progress may hold a browser; don't wait for it for long.
    // Whatever is left is killed together with this process.
    let tidy = async { tokio::join!(gw.previews.stop_all(), d.rt.browsers.close_all()) };
    if tokio::time::timeout(Duration::from_secs(10), tidy).await.is_err() {
        warn!("some previews or browsers did not close in time");
    }
    result
}
