//! `karta onboard --non-interactive answers.toml`: setup without questions.
//!
//! The whole file is checked first, and everything missing is listed before
//! anything changes. What is already set up stays, so it can run again. Steps
//! that change the machine are the wizard's own; `ui` answers for them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use karta_channels::Owners;
use karta_channels::telegram::make_bot;
use karta_core::SecretStore;
use karta_core::config::{CHAT_ROLES, KartaPaths, MODEL_ROLES, ModelsConfig, expand_tilde, load_agents};
use karta_core::secret::parse_handle;
use karta_providers::{Backend, Kind, choice, forget_models, switch_to};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use teloxide::prelude::Requester;

use crate::team::{self, MemberSpec, TeamSpec};
use crate::{Onboard, Step, hand_back, steps, ui};

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct Answers {
    workspace: Option<String>,
    system_changes: bool,
    seal_vault_key: bool,
    team: Option<String>,
    provider: ProviderAnswers,
    models: ModelAnswers,
    profile: ProfileAnswers,
    agents: Vec<AgentAnswers>,
    telegram: TelegramAnswers,
    tailscale: TailscaleAnswers,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct ProviderAnswers {
    kind: Option<String>,
    base_url: Option<String>,
    key: Option<Secret>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ModelAnswers {
    backup: BTreeMap<String, Vec<String>>,
    #[serde(flatten)]
    roles: BTreeMap<String, String>,
}

impl ModelAnswers {
    /// `all` stands for every role that isn't named, except memory search.
    fn spread(&mut self) {
        let (one, others) = (self.roles.remove("all"), self.backup.remove("all"));
        for r in CHAT_ROLES {
            if let Some(m) = &one {
                self.roles.entry(r.into()).or_insert_with(|| m.clone());
            }
            if let Some(l) = &others {
                self.backup.entry(r.into()).or_insert_with(|| l.clone());
            }
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct ProfileAnswers {
    name: String,
    work: String,
    style: String,
    more: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentAnswers {
    name: String,
    role: String,
    #[serde(default)]
    lead: bool,
    model: Option<String>,
    soul: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct TelegramAnswers {
    owners: Vec<u64>,
    bots: BTreeMap<String, Secret>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct TailscaleAnswers {
    auth_key: Option<Secret>,
    port: Option<u16>,
    logins: Vec<String>,
}

/// Where a key is, never the key itself.
#[derive(Deserialize)]
#[serde(try_from = "toml::Value")]
enum Secret {
    Env(String),
    File(PathBuf),
}

impl TryFrom<toml::Value> for Secret {
    type Error = &'static str;
    fn try_from(v: toml::Value) -> Result<Self, Self::Error> {
        // The value may be a key somebody typed here, so it is not repeated.
        let t = v.as_table().filter(|t| t.len() == 1);
        let get = |k: &str| t.and_then(|t| t.get(k)).and_then(|v| v.as_str());
        match (get("env"), get("file")) {
            (Some(e), _) => Ok(Secret::Env(e.into())),
            (_, Some(f)) => Ok(Secret::File(expand_tilde(f))),
            _ => Err("keys don't belong in this file; use { env = \"NAME\" } or { file = \"/path\" }"),
        }
    }
}

impl Secret {
    fn read(&self) -> anyhow::Result<SecretString> {
        let text = match self {
            Secret::Env(n) => {
                std::env::var(n).map_err(|_| anyhow::anyhow!("the environment variable {n} is not set"))?
            }
            Secret::File(f) => {
                std::fs::read_to_string(f).with_context(|| format!("can't read {}", f.display()))?
            }
        };
        let text = text.trim();
        anyhow::ensure!(!text.is_empty(), "{} is empty", self.place());
        Ok(SecretString::from(text.to_string()))
    }

    fn place(&self) -> String {
        match self {
            Secret::Env(n) => n.clone(),
            Secret::File(f) => f.display().to_string(),
        }
    }
}

fn parse(text: &str) -> anyhow::Result<Answers> {
    toml::from_str(text).map_err(|e| {
        // Not the error's own text: it quotes the line, which may hold a key.
        let line = e.span().map_or(1, |s| text[..s.start.min(text.len())].matches('\n').count() + 1);
        anyhow::anyhow!("line {line}: {}", e.message())
    })
}

/// The answers, checked, with every key read.
struct Plan {
    answers: Answers,
    provider_key: Option<SecretString>,
    bots: BTreeMap<String, SecretString>,
    /// Agents to add.
    fresh: Vec<MemberSpec>,
}

const NEEDS_PERSON: [Step; 3] = [Step::Group, Step::Link, Step::Verify];

fn steps_to_do(only: Vec<Step>, seal: bool) -> Vec<Step> {
    if only.is_empty() {
        return Step::ALL.into_iter().filter(|s| !NEEDS_PERSON.contains(s)).collect();
    }
    let mut steps = only;
    // `service` alone sealed the key before that was a step of its own.
    if seal && steps.contains(&Step::Service) && !steps.contains(&Step::Seal) {
        steps.push(Step::Seal);
    }
    steps
}

pub async fn run(paths: KartaPaths, only: Vec<Step>, dry_run: bool, file: &Path) -> anyhow::Result<()> {
    let text = std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let answers = parse(&text).with_context(|| format!("{}", file.display()))?;
    if let Some(s) = only.iter().find(|s| NEEDS_PERSON.contains(s)) {
        bail!("the step `{0}` needs you and your phone; run `karta onboard {0}`", s.name());
    }
    let steps = steps_to_do(only, answers.seal_vault_key);
    if karta_vault::needs_sudo(&paths.home) && steps.iter().any(|s| s.needs_vault()) {
        bail!(
            "your keys are sealed, so this needs sudo. sudo drops environment variables; name them with --preserve-env=NAME"
        );
    }
    let mut ob = Onboard::new(paths, dry_run)?;
    ui::answer_for_owner(answers.system_changes, answers.seal_vault_key);
    let plan = match check(&mut ob, answers, &steps).await {
        Ok(p) => p,
        Err(missing) => {
            bail!("nothing was changed. {} needs this first:\n  - {}", file.display(), missing.join("\n  - "))
        }
    };

    if steps::service_active(&ob).await {
        ob.note_what_runs().await;
    }
    let mut todo = Vec::new();
    let total = steps.len();
    for (i, step) in steps.iter().enumerate() {
        ui::heading(i + 1, total, step.title());
        if *step == Step::Seal {
            // It may seal the vault key, and then only root can look.
            todo = left(&ob).await?;
        }
        let r = match step {
            Step::System => steps::system::run(&mut ob).await,
            Step::Browser => steps::browser::run(&mut ob).await,
            Step::Workspace => workspace(&mut ob, &plan),
            Step::Provider => provider(&mut ob, &plan).await,
            Step::Models => models(&mut ob, &plan).await,
            Step::Profile => profile(&ob, &plan.answers.profile),
            Step::Team | Step::Service | Step::Seal if ob.cfg.models.ready().is_err() => {
                ob.cfg.models.ready()
            }
            Step::Team => team(&ob, &plan).await,
            Step::Tailscale => tailscale(&mut ob, &plan).await,
            Step::Telegram => telegram(&mut ob, &plan).await,
            Step::Service => steps::service::run(&mut ob).await,
            Step::Seal => steps::seal::run(&mut ob).await,
            Step::Group | Step::Link | Step::Verify => unreachable!("refused above"),
        };
        ob.mark_if_needed().await;
        hand_back(&ob.paths);
        if r.is_err() && ob.needs_restart().await {
            ui::warn("Karta still runs with the settings from before. Running this again restarts it.");
        }
        r.with_context(|| {
            format!("stopped at step `{}`; run this again after fixing it. What is done stays", step.name())
        })?;
    }
    if !steps.contains(&Step::Seal) {
        todo = left(&ob).await?;
    }
    if ob.restart_if_needed().await? {
        todo.push("restart Karta: `sudo systemctl restart karta`".into());
    }
    println!("\nDone. Left for you:");
    for l in todo {
        println!("  - {l}");
    }
    Ok(())
}

/// The key of a server of the owner's own. Never another provider's name, or
/// that provider's key would go to this server.
const OWN_KEY: &str = "openai-compatible";

/// Does this change which server gets the key?
fn moves(ob: &Onboard, kind: &str, base_url: Option<&String>) -> bool {
    kind != ob.cfg.provider.kind || base_url.is_some_and(|u| *u != ob.cfg.provider.base_url)
}

/// Everything wrong or missing, without changing anything.
async fn check(ob: &mut Onboard, mut a: Answers, steps: &[Step]) -> Result<Plan, Vec<String>> {
    a.models.spread();
    let doing = |s: Step| steps.contains(&s);
    let mut bad: Vec<String> = Vec::new();
    let read = |what: &str, s: &Option<Secret>, bad: &mut Vec<String>| {
        s.as_ref().and_then(|s| s.read().map_err(|e| bad.push(format!("{what}: {e:#}"))).ok())
    };
    let vault: Vec<String> = match ob.vault() {
        Ok(v) => v.list().await.map(|l| l.into_iter().map(|m| m.name).collect()).unwrap_or_default(),
        Err(_) => vec![], // not made yet
    };

    // Provider and models.
    let mut provider_key = None;
    if doing(Step::Provider) {
        let now = ob.cfg.provider.kind.clone();
        let kind = a.provider.kind.clone().unwrap_or(now.clone());
        if Kind::parse(&kind).is_none() {
            bad.push(format!(
                "provider.kind: `{kind}` is not synthetic, openai, anthropic or openai-compatible"
            ));
        }
        if a.provider.base_url.is_some() && choice(&kind).is_some() {
            bad.push("provider.base_url: only for kind = \"openai-compatible\"".into());
        }
        if kind != now && choice(&kind).is_none() && a.provider.base_url.is_none() {
            bad.push("provider.base_url: the address of your server".into());
        }
        provider_key = read("provider.key", &a.provider.key, &mut bad);
        let moving = moves(ob, &kind, a.provider.base_url.as_ref());
        let saved = match choice(&kind) {
            Some(c) if moving => vault.iter().any(|v| v == c.key),
            None if moving => false, // a saved key was for another server
            _ => vault.iter().any(|v| v == parse_handle(&ob.cfg.provider.api_key).unwrap_or("synthetic")),
        };
        if a.provider.key.is_none() && !saved {
            bad.push("provider.key: where the provider's API key is".into());
        }
    }
    let named = a.models.roles.keys().chain(a.models.backup.keys());
    for role in named.filter(|r| !MODEL_ROLES.contains(&r.as_str())) {
        bad.push(format!("models.{role}: roles are {}, or `all`", MODEL_ROLES.join(", ")));
    }
    let switching =
        doing(Step::Provider) && a.provider.kind.as_ref().is_some_and(|k| *k != ob.cfg.provider.kind);
    if doing(Step::Models) {
        // Those of another provider don't count.
        let mut then = if switching { ModelsConfig::default() } else { ob.cfg.models.clone() };
        then.roles.extend(a.models.roles.clone());
        for role in then.missing() {
            bad.push(match role {
                "embedding" => {
                    "models.embedding: the model for memory search, `built-in` (runs on this machine, \
                                knows English) or `none` (words only)"
                        .into()
                }
                _ => format!("models.{role}: which model to use, or models.all for one for everything"),
            });
        }
    } else if switching {
        bad.push("another provider needs other models; run the steps `provider models`".into());
    }

    // Agents. Those that exist stay as they are.
    let dir = match (&a.workspace, doing(Step::Workspace)) {
        (Some(w), true) => expand_tilde(w).join("agents"),
        _ => ob.cfg.agents_dir(),
    };
    let existing = load_agents(&dir).unwrap_or_default();
    let mut fresh: Vec<MemberSpec> = Vec::new();
    if doing(Step::Team) {
        for n in a.agents.iter().filter(|n| !existing.iter().any(|e| e.file.name == n.name)) {
            let mut m = team::plain_member(&n.name, &n.role, n.lead);
            m.model_role = n.model.clone().unwrap_or(m.model_role);
            m.soul = n.soul.clone().unwrap_or(m.soul);
            fresh.push(m);
        }
        if existing.is_empty() && fresh.len() == 1 {
            fresh[0].lead = true;
        }
        let names: Vec<String> = fresh.iter().map(|m| m.name.clone()).collect();
        if let Some(lead) = fresh.iter_mut().find(|m| m.lead) {
            lead.delegates_to = names.into_iter().filter(|n| *n != lead.name).collect();
        }
        if a.team.is_some() && !a.agents.is_empty() {
            bad.push("team and [[agents]]: give one of them".into());
        } else if existing.is_empty() && fresh.is_empty() && a.team.is_none() {
            bad.push("[[agents]] with a name and a role, or team = \"what it should do for you\"".into());
        } else if !fresh.is_empty() {
            let mut members: Vec<MemberSpec> = existing
                .iter()
                .map(|e| team::plain_member(&e.file.name, &e.file.role, e.file.lead))
                .collect();
            members.extend(fresh.iter().cloned());
            let spec = TeamSpec { team_name: "team".into(), members };
            if let Err(e) = team::validate(&spec, &team_roles(), &tool_names()) {
                bad.extend(e.into_iter().map(|e| format!("[[agents]]: {e}")));
            }
        }
    }

    // Bots. The names of a team that isn't designed yet are unknown.
    let mut bots = BTreeMap::new();
    if doing(Step::Telegram) {
        let now = Owners::load(ob.paths.state_dir(), &ob.cfg.telegram.owners).all().await;
        match a.telegram.owners[..] {
            [] => {}
            [id] if now.iter().any(|o| *o != id) => bad.push(
                "telegram.owners: Karta already has another owner; `karta pair` says how to change that"
                    .into(),
            ),
            [_] => {}
            _ => bad.push("telegram.owners: Karta has one owner, so give one id".into()),
        }
        let old = existing.iter().map(|e| (e.file.name.as_str(), e.file.lead));
        let team: Vec<(&str, bool)> = old.chain(fresh.iter().map(|m| (m.name.as_str(), m.lead))).collect();
        for (name, s) in &a.telegram.bots {
            if !team.iter().any(|(n, _)| n == name) {
                bad.push(format!("telegram.bots.{name}: there is no agent with this name"));
            } else {
                match s.read() {
                    Ok(t) if bots.values().any(|b: &SecretString| b.expose_secret() == t.expose_secret()) => {
                        bad.push(format!("telegram.bots.{name}: another agent already has this bot"))
                    }
                    Ok(t) => drop(bots.insert(name.clone(), t)),
                    Err(e) => bad.push(format!("telegram.bots.{name}: {e:#}")),
                }
            }
        }
        if let Some((lead, _)) = team.iter().find(|(_, lead)| *lead)
            && !a.telegram.bots.contains_key(*lead)
            && !vault.contains(&format!("telegram/{lead}"))
        {
            bad.push(format!("telegram.bots.{lead}: where the token of the lead's bot is"));
        }
    }

    // This machine.
    if doing(Step::Tailscale) {
        ob.auth_key = read("tailscale.auth_key", &a.tailscale.auth_key, &mut bad);
        let ts = ob.ts_read();
        let connected = ts.status().await.is_ok_and(|s| s.running());
        if !connected && a.tailscale.auth_key.is_none() {
            bad.push("tailscale.auth_key: this machine is not connected to Tailscale yet".into());
        }
        if !a.system_changes && !connected {
            bad.push("system_changes = true: connecting Tailscale changes this machine".into());
        }
    }
    if a.seal_vault_key && !a.system_changes {
        bad.push("system_changes = true: sealing the vault key changes this machine".into());
    }
    let root = std::env::var("USER").is_ok_and(|u| u == "root");
    let changes =
        [Step::System, Step::Browser, Step::Tailscale, Step::Service, Step::Seal].into_iter().any(doing);
    if a.system_changes && changes && !root && !ob.dry_run {
        let free = ob.probe("sudo", &["-n", "true"]).await.is_some_and(|o| o.success);
        if !free {
            bad.push("sudo without a password: run `sudo -v` right before, or run this with sudo".into());
        }
    }

    if bad.is_empty() { Ok(Plan { answers: a, provider_key, bots, fresh }) } else { Err(bad) }
}

fn team_roles() -> Vec<String> {
    ["main", "small", "vision"].map(String::from).to_vec()
}

fn tool_names() -> Vec<String> {
    steps::TOOL_NAMES.map(String::from).to_vec()
}

fn workspace(ob: &mut Onboard, p: &Plan) -> anyhow::Result<()> {
    if let Some(w) = &p.answers.workspace {
        ob.cfg.workspace = w.clone();
    } else {
        steps::workspace::say_if_old(ob);
    }
    steps::workspace::create(ob)
}

async fn provider(ob: &mut Onboard, p: &Plan) -> anyhow::Result<()> {
    let a = &p.answers.provider;
    let kind = a.kind.clone().unwrap_or(ob.cfg.provider.kind.clone());
    let mut next = ob.cfg.clone();
    let switching = kind != next.provider.kind;
    let moving = moves(ob, &kind, a.base_url.as_ref());
    next.provider.kind = kind.clone();
    match choice(&kind) {
        Some(c) if switching => {
            next.provider.base_url = c.base_url.into();
            next.provider.api_key = karta_core::secret::handle(c.key);
        }
        Some(_) => {}
        None => {
            if let Some(url) = &a.base_url {
                next.provider.base_url = url.clone();
            }
            if moving {
                next.provider.api_key = karta_core::secret::handle(OWN_KEY);
            }
        }
    }
    // The key is proven before anything is saved.
    if let Some(key) = &p.provider_key {
        let b = Backend::from_config(&next, key.clone())?;
        b.check_key().await.context("the provider refused the key")?;
        let name = parse_handle(&next.provider.api_key).unwrap_or("synthetic");
        ob.vault()?.put(name, key.clone(), vec!["provider".into()]).await?;
        ui::ok(&format!("key works and is saved as secret://{name}"));
    }
    if switching {
        let agents = next.agents_dir();
        let changed = match choice(&kind) {
            Some(c) => switch_to(&mut next, c, &agents),
            None => forget_models(&mut next, &agents),
        }?;
        if !changed.is_empty() {
            ui::info(&format!("{} now use `main` of the new provider", changed.join(", ")));
        }
    }
    ob.cfg = next;
    ob.save()?;
    ui::ok(&format!("provider: {kind}"));
    Ok(())
}

async fn models(ob: &mut Onboard, p: &Plan) -> anyhow::Result<()> {
    ob.cfg.models.roles.extend(p.answers.models.roles.clone());
    ob.cfg.models.backup.extend(p.answers.models.backup.clone());
    ob.save()?;
    steps::models::test(ob, &ob.provider().await?).await;
    Ok(())
}

fn profile(ob: &Onboard, a: &ProfileAnswers) -> anyhow::Result<()> {
    let file = ob.cfg.workspace_dir().join("memory").join("USER.md");
    if steps::profile::read(&file).is_some() {
        ui::ok("your agents already know you; kept");
        return Ok(());
    }
    let saved = steps::profile::save(&file, [&a.name, &a.work, &a.style, &a.more].map(Clone::clone))?;
    if saved {
        ui::ok("saved")
    } else {
        ui::info("nothing given; the console has it under Memory → About you")
    }
    Ok(())
}

async fn team(ob: &Onboard, p: &Plan) -> anyhow::Result<()> {
    let ws = ob.cfg.workspace_dir();
    let mut existing = load_agents(&ob.cfg.agents_dir())?;
    if existing.is_empty() {
        let spec = match &p.answers.team {
            Some(description) => {
                println!("  Designing your team…");
                let text = steps::team::brief(ob, description);
                let model = ob.cfg.models.resolve("main");
                let (roles, tools) = (team_roles(), tool_names());
                let b = ob.provider().await?;
                let s = team::generate(&b, &model, &text, None, None, &roles, &tools).await?;
                team::validate(&s, &roles, &tools).map_err(|e| anyhow::anyhow!(e.join("; ")))?;
                s
            }
            None => TeamSpec { team_name: "team".into(), members: p.fresh.clone() },
        };
        println!("{}", team::card(&spec));
        team::write(&spec, &ws)?;
        ui::ok(&format!("wrote {} agent(s)", spec.members.len()));
        return Ok(());
    }
    for m in &p.fresh {
        team::write_member(m, &ws)?;
        ui::ok(&format!("added {}", m.name));
    }
    if !p.fresh.is_empty()
        && let Some(lead) = existing.iter_mut().find(|e| e.file.lead)
    {
        lead.file.delegates_to.extend(p.fresh.iter().map(|m| m.name.clone()));
        lead.save()?;
    }
    ui::ok(&format!("kept {} agent(s) as they are", existing.len()));
    Ok(())
}

async fn tailscale(ob: &mut Onboard, p: &Plan) -> anyhow::Result<()> {
    let a = &p.answers.tailscale;
    if let Some(port) = a.port {
        ob.cfg.gateway.public_port = port;
    }
    steps::tailscale::run(ob).await?;
    for l in &a.logins {
        if !ob.cfg.gateway.allowed_logins.contains(l) {
            ob.cfg.gateway.allowed_logins.push(l.clone());
        }
    }
    ob.save()
}

async fn telegram(ob: &mut Onboard, p: &Plan) -> anyhow::Result<()> {
    let vault = ob.vault()?;
    for a in load_agents(&ob.cfg.agents_dir())? {
        let Some(token) = p.bots.get(&a.file.name) else { continue };
        let bot = make_bot(token.expose_secret(), &ob.cfg.telegram);
        let me =
            bot.get_me().await.with_context(|| format!("Telegram refused the token for {}", a.file.name))?;
        vault.put(&format!("telegram/{}", a.file.name), token.clone(), vec!["telegram".into()]).await?;
        steps::telegram::configure(&bot, &a).await;
        ui::ok(&format!("{} → @{}", a.file.name, me.username()));
    }
    for o in &p.answers.telegram.owners {
        if !ob.cfg.telegram.owners.contains(o) {
            ob.cfg.telegram.owners.push(*o);
        }
    }
    ob.save()
}

/// What only a person can do.
async fn left(ob: &Onboard) -> anyhow::Result<Vec<String>> {
    let mut l = Vec::new();
    // Sealed: this user can't look, and then the bots were there before.
    let closed = karta_vault::needs_sudo(&ob.paths.home);
    let have: Vec<String> = match closed {
        true => vec![],
        false => ob.vault()?.list().await?.into_iter().map(|m| m.name).collect(),
    };
    let agents = if closed { vec![] } else { load_agents(&ob.cfg.agents_dir())? };
    let (with, without): (Vec<_>, Vec<_>) =
        agents.iter().partition(|a| have.contains(&format!("telegram/{}", a.file.name)));
    let names = |list: &[&karta_core::config::AgentDef]| {
        list.iter().map(|a| a.file.name.as_str()).collect::<Vec<_>>().join(", ")
    };
    if without.iter().any(|a| a.file.lead) {
        l.push("the lead has no bot yet, and nothing works without it: `karta onboard telegram`".into());
    } else if !without.is_empty() {
        l.push(format!(
            "{} have no bot and work through the lead: `karta onboard telegram` adds one",
            names(&without)
        ));
    }
    if Owners::load(ob.paths.state_dir(), &ob.cfg.telegram.owners).all().await.is_empty() {
        l.push("pair with your lead bot: `karta pair` shows how".into());
    }
    if !with.is_empty() {
        l.push(format!("open each bot in Telegram once and press Start: {}", names(&with)));
    }
    let tailnet = ob.cfg.gateway.tailnet_host().is_some();
    if !tailnet {
        l.push(
            "set up Tailscale, for previews, key pages and the console: `karta onboard tailscale link`"
                .into(),
        );
    } else if ob.cfg.gateway.allowed_logins.is_empty() {
        l.push("link your phone, for previews and key pages: `karta onboard link`".into());
    }
    if tailnet {
        l.push("try everything end to end: `karta onboard verify`".into());
    }
    Ok(l)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_example_is_valid() {
        let a = parse(include_str!("../../../packaging/onboard.example.toml")).unwrap();
        assert!(a.agents.len() == 2 && a.telegram.bots.len() == 2 && a.provider.key.is_some());
    }

    #[test]
    fn a_key_in_the_file_is_refused_and_not_repeated() {
        for text in [
            "[provider]\nkey = \"sk-oops\"",
            "[provider]\nkey = { value = \"sk-oops\" }",
            "[provider]\nkey = \"sk-oops",
        ] {
            let e = format!("{:#}", parse(text).err().unwrap());
            assert!(e.starts_with("line ") && !e.contains("sk-oops"), "{e}");
        }
        assert!(parse("workspce = \"x\"").err().unwrap().to_string().contains("workspce"));
    }

    #[test]
    fn sealing_comes_last_and_with_the_service() {
        let all = steps_to_do(vec![], false);
        assert_eq!(all.last(), Some(&Step::Seal));
        assert!(all.contains(&Step::Browser) && !all.contains(&Step::Verify));
        assert_eq!(steps_to_do(vec![Step::Service], false), [Step::Service]);
        assert_eq!(steps_to_do(vec![Step::Service], true), [Step::Service, Step::Seal]);
        assert_eq!(steps_to_do(vec![Step::Service, Step::Seal], true), [Step::Service, Step::Seal]);
        assert_eq!(steps_to_do(vec![Step::Models], true), [Step::Models]);
    }

    #[tokio::test]
    async fn without_tailscale_that_is_what_is_left() {
        let dir = tempfile::tempdir().unwrap();
        karta_vault::FileVault::open_in(dir.path(), true).unwrap();
        let mut ob = Onboard::new(KartaPaths::at(dir.path()), true).unwrap();
        ob.cfg.workspace = dir.path().display().to_string();
        std::fs::create_dir_all(ob.cfg.agents_dir()).unwrap();
        let list = left(&ob).await.unwrap().join("\n");
        assert!(
            list.contains("`karta onboard tailscale link`") && !list.contains("onboard verify"),
            "{list}"
        );
        ob.cfg.gateway.public_host = Some("box.tail1.ts.net".into());
        let list = left(&ob).await.unwrap().join("\n");
        assert!(list.contains("`karta onboard link`") && list.contains("onboard verify"), "{list}");
    }
}
