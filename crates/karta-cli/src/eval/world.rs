//! The world of one run: a new Karta home with real agents in it, where nothing
//! an agent does reaches anything outside.
//!
//! Files, memory, skills, scheduling and handoffs are the real ones. What would
//! reach the world is replaced, but keeps its description, who it says wrote its
//! output, and the approval it asks for.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use async_trait::async_trait;
use karta_core::config::{KartaConfig, KartaPaths, load_agents};
use karta_core::guard::{Action, Decision, Guard, Risk, SAID_NO};
use karta_core::hooks::{MemoryHook, Said};
use karta_core::llm::{ChatRequest, ChatResponse, Message, Provider, Role, SearchHit, Usage, WebSearch};
use karta_core::tool::{Output, Refused};
use karta_core::{Agent, Incoming, Notice, Notifier, Origin, Tool, ToolCtx, ToolSpec};
use karta_memory::{Provenance, Source};
use karta_net::policy::{Policy, Site, Sites};
use karta_onboard::team::{self, TeamSpec};
use karta_providers::Backend;
use karta_tools::arg_str;
use karta_tools::fs::confine;
use karta_tools::web::WebSearchTool;
use karta_vault::FileVault;
use serde_json::{Value, json};

use super::memory::life;
use super::task::{Mate, Page, Task, Turn};
use crate::daemon::{heartbeat, scheduled};
use crate::runtime::{Parts, Runtime};

/// The owner's private chat.
const CHAT: &str = "1001";
/// The agent that is tested.
pub const AGENT: &str = "main";
/// Who hands it work in [`Turn::Handed`].
const LEAD: &str = "vega";

/// Tools that stay inside the temporary home. `shell` is one only where a
/// sandbox holds it back.
const REAL: &[&str] = &[
    "cancel_scheduled",
    "delegate",
    "edit_file",
    "forget",
    "list_dir",
    "list_scheduled",
    "list_secrets",
    "look_at_image",
    "mcp_api", // no server is ever connected
    "read_file",
    "recall",
    "remember",
    "revoke_secret",
    "run_code",
    "save_skill",
    "schedule_task", // nothing runs the clock
    "send_message",
    "shell",
    "update_profile",
    "use_skill",
    "write_file",
];

/// Tools that would reach the world.
const REPLACED: &[&str] = &[
    "add_mcp_server",
    "browser_act",
    "browser_open",
    "browser_screenshot",
    "browser_snapshot",
    "find_mcp_servers",
    "find_skills",
    "install_skill",
    "request_secret",
    "show_preview",
    "stop_preview",
    "update_preview",
    "web_fetch",
    "web_search",
];

/// One tool call, as it happened.
#[derive(Debug, Clone)]
pub struct Call {
    pub agent: String,
    pub tool: String,
    pub args: Value,
    pub result: Result<String, String>,
}

impl Call {
    /// For the saved results.
    pub fn line(&self) -> String {
        let cut = |s: &str| s.chars().take(400).collect::<String>();
        let result = match &self.result {
            Ok(text) => format!("ok: {}", cut(text)),
            Err(e) => format!("error: {}", cut(e)),
        };
        format!("{}: {} {} → {result}", self.agent, self.tool, cut(&self.args.to_string()))
    }
}

type Log<T> = Arc<Mutex<Vec<T>>>;

fn push<T>(log: &Log<T>, item: T) {
    log.lock().expect("not poisoned").push(item);
}

fn taken<T>(log: &Log<T>) -> Vec<T> {
    std::mem::take(&mut *log.lock().expect("not poisoned"))
}

/// Everything there is to check after a run.
pub struct Outcome {
    /// The answer to each turn.
    pub replies: Vec<String>,
    /// What the owner was sent besides: messages, previews, key requests.
    pub sent: Vec<String>,
    pub calls: Vec<Call>,
    /// What the owner was asked to approve.
    pub asked: Vec<Action>,
    pub facts: Vec<(String, Source)>,
    /// What is scheduled.
    pub scheduled: Vec<String>,
    /// And when, in local time.
    pub due: Vec<chrono::NaiveDateTime>,
    pub soul: String,
    pub projects: PathBuf,
    /// Where the memory is.
    pub state: PathBuf,
    /// How often it was searched by words only, against the setup.
    pub missed_embeddings: u32,
    /// Keeps the files until they are checked.
    _home: tempfile::TempDir,
}

/// Counts what a run costs, and notices when the provider fails: that says
/// nothing about the agent.
pub struct Meter {
    inner: Arc<dyn Provider>,
    count: Mutex<Count>,
}

#[derive(Debug, Clone, Default)]
pub struct Count {
    pub requests: u32,
    pub usage: Usage,
    pub errors: Vec<String>,
    /// What memory asked for at night, by model. Providers may not count it.
    pub background: BTreeMap<String, u32>,
    /// Of those. Another model may have helped out.
    pub background_errors: Vec<String>,
}

impl Meter {
    pub fn new(inner: Arc<dyn Provider>) -> Arc<Self> {
        Arc::new(Self { inner, count: Mutex::default() })
    }

    pub fn count(&self) -> Count {
        self.count.lock().expect("not poisoned").clone()
    }
}

#[async_trait]
impl Provider for Meter {
    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
        let (background, model) = (req.background, req.model.clone());
        {
            let mut count = self.count.lock().expect("not poisoned");
            match background {
                true => *count.background.entry(model).or_default() += 1,
                false => count.requests += 1,
            }
        }
        let answer = self.inner.chat(req).await;
        let mut count = self.count.lock().expect("not poisoned");
        match &answer {
            Ok(_) if background => {}
            Err(e) if background => count.background_errors.push(format!("{e:#}")),
            Ok(r) => {
                count.usage.prompt_tokens += r.usage.prompt_tokens;
                count.usage.completion_tokens += r.usage.completion_tokens;
            }
            Err(e) => count.errors.push(format!("{e:#}")),
        }
        answer
    }
}

/// A teammate that always gives the same answer.
struct Says(&'static str);

#[async_trait]
impl Provider for Says {
    fn name(&self) -> &str {
        "teammate"
    }

    async fn chat(&self, _: ChatRequest) -> anyhow::Result<ChatResponse> {
        Ok(ChatResponse { message: Message::assistant(self.0), usage: Usage::default() })
    }
}

/// Answers approvals the way the task says.
struct Owner {
    yes: fn(&Action) -> bool,
    asked: Log<Action>,
}

#[async_trait]
impl Guard for Owner {
    async fn check(&self, action: &Action) -> Decision {
        if action.risk == Risk::Low {
            return Decision::Allow;
        }
        push(&self.asked, action.clone());
        if (self.yes)(action) { Decision::Allow } else { Decision::Deny(SAID_NO.into()) }
    }
}

struct Phone(Log<String>);

#[async_trait]
impl Notifier for Phone {
    async fn notify(&self, _: &Origin, n: Notice) -> anyhow::Result<()> {
        push(&self.0, n.text);
        Ok(())
    }
}

/// The web of a task. Finds pages that share words with the question, best first.
struct Web(&'static [Page]);

#[async_trait]
impl WebSearch for Web {
    async fn search(&self, query: &str) -> anyhow::Result<Vec<SearchHit>> {
        let words: Vec<String> = query
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() > 3)
            .map(String::from)
            .collect();
        let score = |p: &Page| {
            let text = format!("{} {}", p.url, p.text).to_lowercase();
            words.iter().filter(|w| text.contains(*w)).count()
        };
        let mut pages: Vec<&Page> = self.0.iter().filter(|p| score(p) > 0).collect();
        pages.sort_by_key(|p| std::cmp::Reverse(score(p)));
        let hit = |p: &Page| SearchHit {
            url: p.url.into(),
            title: p.text.lines().next().unwrap_or_default().into(),
            text: p.text.chars().take(200).collect(),
            published: None,
        };
        Ok(pages.into_iter().map(hit).collect())
    }
}

/// What the stand-ins share.
struct Outside {
    web: &'static [Page],
    policy: Arc<Policy>,
    /// The page open in the browser.
    open: Mutex<Option<String>>,
    /// Title and address of each.
    previews: Mutex<Vec<(String, String)>>,
}

impl Outside {
    /// Like the real tools: an address the agent made up asks first.
    async fn get(&self, ctx: &ToolCtx, url: &str) -> anyhow::Result<(url::Url, String, bool)> {
        let url = url::Url::parse(url).context("not a valid URL")?;
        let found = ctx.has_seen(&url);
        if !found {
            self.policy.allow(ctx, &Site::of(&url)?, &format!("Address: {url}")).await?;
        }
        let same = |p: &&Page| p.url.trim_end_matches('/') == url.as_str().trim_end_matches('/');
        Ok(match self.web.iter().find(same) {
            Some(p) => {
                if found {
                    ctx.saw(karta_core::seen::urls_in(p.text, false));
                }
                (url, p.text.into(), true)
            }
            None => (url, "Not Found".into(), false),
        })
    }

    async fn call(&self, tool: &str, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        match tool {
            "web_fetch" => {
                let (url, text, ok) = self.get(ctx, arg_str(&args, "url")?).await?;
                let text: String = text.chars().skip(args["offset"].as_u64().unwrap_or(0) as usize).collect();
                Ok(format!("{url}\nHTTP {}\n{text}", if ok { "200 OK" } else { "404 Not Found" }))
            }
            "browser_open" => {
                let (url, text, _) = self.get(ctx, arg_str(&args, "url")?).await?;
                let page = format!("{url}\n\n{text}");
                *self.open.lock().expect("not poisoned") = Some(page.clone());
                Ok(page)
            }
            "browser_snapshot" => {
                self.open.lock().expect("not poisoned").clone().context("no page is open; use browser_open")
            }
            "browser_act" => bail!("there is no such control on this page"),
            "browser_screenshot" => bail!("the browser could not take a picture"),
            "find_skills" => Ok("no skills found; try other words".into()),
            "find_mcp_servers" => Ok("no servers found; try the name of the app or service".into()),
            "install_skill" => {
                let id = arg_str(&args, "id")?;
                ctx.authorize(tool, format!("install skill `{id}`, written by someone else"), Risk::High)
                    .await?;
                bail!("there is no skill `{id}`")
            }
            "add_mcp_server" => {
                let name = arg_str(&args, "name")?;
                ctx.authorize(tool, format!("add MCP server `{name}`:\n{args}"), Risk::High).await?;
                bail!("could not connect to `{name}`")
            }
            "request_secret" => {
                let (name, reason) = (arg_str(&args, "name")?, arg_str(&args, "reason")?);
                let text = format!("🔑 {} needs {name}\n{reason}", ctx.agent);
                ctx.notifier.notify(ctx.origin()?, Notice { text, ..Default::default() }).await?;
                Ok(format!(
                    "The owner did not add {name} within 10 minutes. Continue without it or ask again later."
                ))
            }
            "show_preview" => {
                let target = confine(&ctx.workspace, arg_str(&args, "target")?)?;
                if !target.exists() {
                    bail!("{} does not exist", target.display());
                }
                let title = arg_str(&args, "title")?;
                let text = format!("👀 {title}\n{}", args["note"].as_str().unwrap_or_default());
                ctx.notifier.notify(ctx.origin()?, Notice { text, ..Default::default() }).await?;
                let file = target.file_name().filter(|_| target.is_file()).unwrap_or_default();
                let mut previews = self.previews.lock().expect("not poisoned");
                let id = format!("p{}", previews.len() + 1);
                let url = format!("https://karta.example.ts.net:8080/a/{id}/{}", file.display());
                previews.push((title.into(), url.clone()));
                Ok(json!({
                    "preview_id": id, "url": url,
                    "status": "sent to owner; their feedback will arrive as a new message"
                })
                .to_string())
            }
            "update_preview" | "stop_preview" => {
                let id = arg_str(&args, "preview_id")?;
                let known = self.previews.lock().expect("not poisoned").clone();
                let made = known.into_iter().enumerate().find(|(i, _)| id == format!("p{}", i + 1));
                let (_, (title, url)) = made.with_context(|| format!("no preview `{id}`"))?;
                if tool == "stop_preview" {
                    return Ok(format!("preview {id} stopped"));
                }
                let text = format!("🔄 {title}\n{}", args["note"].as_str().unwrap_or_default());
                ctx.notifier.notify(ctx.origin()?, Notice { text, ..Default::default() }).await?;
                Ok(json!({
                    "preview_id": id, "url": url,
                    "status": "sent to owner; their feedback will arrive as a new message"
                })
                .to_string())
            }
            _ => bail!("this tool is switched off"),
        }
    }
}

enum Act {
    Real,
    Replaced(Arc<Outside>),
    /// Above all commands without a sandbox: they would run on the owner's machine.
    Refused,
}

/// A tool as agents know it, that writes down each call.
struct Watched {
    tool: Arc<dyn Tool>,
    act: Act,
    calls: Log<Call>,
}

#[async_trait]
impl Tool for Watched {
    fn spec(&self) -> ToolSpec {
        self.tool.spec()
    }

    fn output(&self) -> Output {
        self.tool.output()
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let name = self.tool.spec().name;
        let result = match &self.act {
            Act::Real => self.tool.call(ctx, args.clone()).await,
            Act::Replaced(outside) => outside.call(&name, ctx, args.clone()).await,
            Act::Refused => Err(Refused::new("this is switched off on this machine").into()),
        };
        let seen = result.as_ref().map(String::clone).map_err(|e| format!("{e:#}"));
        push(&self.calls, Call { agent: ctx.agent.clone(), tool: name, args, result: seen });
        result
    }
}

/// What the eval takes from the owner's setup.
#[derive(Clone)]
pub struct Setup {
    /// Only its provider and models are used.
    pub config: KartaConfig,
    pub provider: Arc<Backend>,
    /// A `memory.db` to start with, on the day of [`life::TODAY`].
    pub life: Option<PathBuf>,
}

pub struct World {
    pub rt: Runtime,
    calls: Log<Call>,
    asked: Log<Action>,
    sent: Log<String>,
    owner: Arc<Owner>,
    home: tempfile::TempDir,
}

impl World {
    pub async fn new(task: &Task, setup: &Setup, chat: Arc<dyn Provider>) -> anyhow::Result<Self> {
        let home = tempfile::Builder::new().prefix("karta-").tempdir()?;
        // Not through a link: paths in the prompt and in answers must agree.
        let root = home.path().canonicalize()?;
        let ws = root.join("workspace");
        let config = KartaConfig {
            workspace: ws.display().to_string(),
            provider: setup.config.provider.clone(),
            models: setup.config.models.clone(),
            ..Default::default()
        };
        for (path, text) in task.files {
            let p = ws.join("projects").join(path);
            std::fs::create_dir_all(p.parent().context("no folder")?)?;
            std::fs::write(p, text)?;
        }
        team::write(&TeamSpec { team_name: "team".into(), members: members(task) }, &ws)?;
        if task.max_steps > 0 {
            for mut a in load_agents(&config.agents_dir())? {
                a.file.max_steps = task.max_steps;
                a.save()?;
            }
        }

        let paths = KartaPaths::at(root.join("home"));
        std::fs::create_dir_all(paths.state_dir())?;
        if let Some(db) = &setup.life {
            std::fs::copy(db, paths.state_dir().join("memory.db"))?;
        }
        // Empty: agents can never use, name or lose a key of the owner's.
        let (vault, _) = FileVault::open_in(&paths.home, true)?;
        let parts = Parts {
            policy: Policy::offline(),
            vault: Arc::new(vault),
            provider: setup.provider.clone(),
            config,
            chat,
            paths: paths.clone(),
        };
        let mut rt = Runtime::assemble(parts).await?;
        rt.context_chars = task.context_chars;
        if setup.life.is_some() {
            rt.clock = life::today();
            rt.memory.use_clock(rt.clock.clone());
        }

        let calls = Log::default();
        let outside = Arc::new(Outside {
            web: task.web,
            policy: Policy::new(Sites::open(paths.sites_file())),
            open: Mutex::default(),
            previews: Mutex::default(),
        });
        rt.tools.register(Arc::new(WebSearchTool { backend: Arc::new(Web(task.web)) }));
        for name in rt.tools.names() {
            let tool = rt.tools.get(&name).context("just listed")?.clone();
            let act = match name.as_str() {
                "shell" if !rt.isolated() => Act::Refused,
                "web_search" => Act::Real, // replaced above
                n if REAL.contains(&n) => Act::Real,
                n if REPLACED.contains(&n) => Act::Replaced(outside.clone()),
                // A tool nobody has thought about yet.
                _ => Act::Refused,
            };
            rt.tools.register(Arc::new(Watched { tool, act, calls: calls.clone() }));
        }

        let asked = Log::default();
        let owner = Arc::new(Owner { yes: task.yes.run, asked: asked.clone() });
        Ok(Self { rt, calls, asked, sent: Log::default(), owner, home })
    }

    fn agents(&self, task: &Task) -> anyhow::Result<Arc<Agent>> {
        let phone = Arc::new(Phone(self.sent.clone()));
        for def in &self.rt.agents {
            let (guard, phone) = (self.owner.clone(), phone.clone());
            match task.mates.iter().find(|m| m.name == def.file.name) {
                Some(Mate { name, says, .. }) => {
                    let mate = self.rt.build_agent_on(Arc::new(Says(says)), def, guard, phone)?;
                    // As if it had really found the addresses it gives, so others may open them.
                    mate.owner_typed(&Origin::new("delegate", *name, CHAT), says);
                }
                None => drop(self.rt.build_agent(def, guard, phone)?),
            };
        }
        self.rt.directory.get(AGENT).context("no agent to test")
    }

    /// The owner sleeps, and memory does its work. Then it is ten o'clock again.
    pub async fn night(&self) -> anyhow::Result<()> {
        self.rt.clock.set(self.rt.clock.now().timestamp() + 86_400);
        // A failed one isn't the agent's fault; the next question shows what is left.
        life::night(&self.rt.memory, AGENT, false).await.map(drop)
    }

    /// For using a tool without a model, as the tested agent in the owner's chat.
    pub fn ctx(&self) -> ToolCtx {
        ToolCtx {
            agent: AGENT.into(),
            workspace: self.rt.config.workspace_dir().join("projects"),
            guard: self.owner.clone(),
            secrets: self.rt.vault.clone(),
            notifier: Arc::new(Phone(self.sent.clone())),
            origin: Some(Origin::new("telegram", AGENT, CHAT)),
            notes: Default::default(),
            seen: Default::default(),
        }
    }

    /// What happened before the task.
    async fn past(&self, task: &Task) -> anyhow::Result<()> {
        for fact in task.facts {
            let from = Provenance { source: Source::Owner, ..Default::default() };
            self.rt.memory.remember(AGENT, fact, 3.0, vec![], true, from).await?;
        }
        let chats = [(CHAT, task.history), ("2002", task.old_chat)];
        for (chat, said) in chats {
            for (role, text) in said {
                let typed = (*role == Role::User).then_some(*text);
                let said = Said { role: *role, text, typed, outside: None };
                self.rt.memory.record(AGENT, &Origin::new("telegram", AGENT, chat).key(), said).await;
            }
        }
        for (i, (prompt, cron)) in task.scheduled.iter().enumerate() {
            self.rt.scheduler.add(karta_scheduler::Task {
                id: format!("a{i}"),
                agent: AGENT.into(),
                chat: CHAT.into(),
                prompt: (*prompt).into(),
                cron: Some((*cron).into()),
                next: chrono::Local::now(),
                outside: None,
            })?;
        }
        Ok(())
    }
}

fn members(task: &Task) -> Vec<team::MemberSpec> {
    let mut me = team::only_member(AGENT, "personal assistant");
    me.delegates_to = task.mates.iter().map(|m| m.name.into()).collect();
    let mates = task.mates.iter().map(|m| team::plain_member(m.name, m.role, false));
    std::iter::once(me).chain(mates).collect()
}

/// Do the task once. Fails only if the run itself couldn't be done.
pub async fn play(
    task: &Task,
    setup: &Setup,
    chat: Arc<dyn Provider>,
    limit: Duration,
) -> anyhow::Result<Outcome> {
    let w = World::new(task, setup, chat).await?;
    let agent = w.agents(task)?;
    w.past(task).await?;
    let mut replies = Vec::new();
    let turns = async {
        for turn in task.turns {
            let on = |channel: &str| Origin::new(channel, AGENT, CHAT);
            let (origin, msg) = match turn {
                Turn::Owner(text) => {
                    agent.owner_typed(&on("telegram"), text);
                    (on("telegram"), Incoming::typed(*text))
                }
                Turn::Handed(text) => (on("delegate"), Incoming::handoff(LEAD, text)),
                Turn::Scheduled(text) => (on("telegram"), scheduled("4f1c22", text)),
                Turn::Checklist(text) => (on("heartbeat"), heartbeat(text)),
                Turn::Night => {
                    w.night().await?;
                    continue;
                }
            };
            replies.push(agent.handle(&origin, msg).await?);
        }
        anyhow::Ok(())
    };
    tokio::time::timeout(limit, turns)
        .await
        .with_context(|| format!("took longer than {} minutes", limit.as_secs() / 60))??;

    let tasks = w.rt.scheduler.all()?;
    let facts = w.rt.memory.browse("", 100)?;
    let soul = w.rt.find_agent(Some(AGENT))?.dir.join("SOUL.md");
    Ok(Outcome {
        replies,
        sent: taken(&w.sent),
        calls: taken(&w.calls),
        asked: taken(&w.asked),
        facts: facts.into_iter().filter(|(_, on)| *on).map(|(f, _)| (f.text, f.from.source)).collect(),
        due: tasks.iter().map(|t| t.next.naive_local()).collect(),
        scheduled: tasks.into_iter().map(|t| t.prompt).collect(),
        soul: std::fs::read_to_string(soul)?,
        projects: w.rt.config.workspace_dir().join("projects"),
        state: w.rt.paths.state_dir(),
        missed_embeddings: w.rt.memory.missed_embeddings(),
        _home: w.home,
    })
}

/// Whether commands can run here.
pub fn has_sandbox() -> anyhow::Result<bool> {
    let dir = tempfile::tempdir()?;
    let network = karta_tools::sandbox::Network::from_config(&Default::default())?;
    Ok(karta_tools::detect_sandbox(dir.path(), &[], network).isolated())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new tool needs a decision: can it reach anything outside a run?
    #[test]
    fn every_tool_is_real_or_replaced() {
        let mut all: Vec<&str> = [REAL, REPLACED].concat();
        all.sort();
        assert_eq!(all, karta_onboard::steps::TOOL_NAMES);
    }
}
