//! The console: one page on the tailnet where the owner sees and edits agents,
//! skills, MCP servers, memory, schedules, keys and settings.
//!
//! Everything is stored in the same files the rest of Karta uses, so editing
//! them by hand works just as well. Secret values can be set here but never
//! read back. Sign-in is explained in `auth.rs`.

mod auth;

use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use anyhow::{Context, bail, ensure};
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use karta_core::SecretStore;
use karta_core::config::{
    AgentDef, AgentFile, AutomationConfig, KartaConfig, KartaPaths, MODEL_ROLES, load_agents,
};
use karta_core::secret::parse_handle;
use karta_gateway::Gateway;
use karta_mcp::{McpHub, ServerConfig};
use karta_memory::{Memory, Provenance, Source};
use karta_net::policy::Site;
use karta_onboard::doctor::{self, Level};
use karta_onboard::steps::TOOL_NAMES;
use karta_providers::{Backend, Choice, Offer};
use karta_scheduler::{Scheduler, Task};
use karta_skills::SkillStore;
use karta_vault::FileVault;
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};

pub use auth::Auth;

pub struct Console {
    pub paths: KartaPaths,
    pub gateway: Arc<Gateway>,
    pub vault: Arc<FileVault>,
    pub provider: Arc<Backend>,
    pub memory: Arc<Memory>,
    pub skills: Arc<SkillStore>,
    pub mcp: Arc<McpHub>,
    pub scheduler: Arc<Scheduler>,
    /// Agents with a working bot in this process.
    pub running: Vec<String>,
    /// Told when the owner asks for a restart.
    pub restart: Arc<Notify>,
    /// Things the owner should hear about on Telegram.
    pub tell: mpsc::UnboundedSender<String>,
    auth: Auth,
    skill_directory: karta_skills::find::Directory,
    mcp_registry: karta_mcp::registry::Registry,
    /// The files that are only read at start, as they were then.
    started_with: String,
}

/// What a new [`Console`] needs.
pub struct Parts {
    pub paths: KartaPaths,
    pub gateway: Arc<Gateway>,
    pub vault: Arc<FileVault>,
    pub provider: Arc<Backend>,
    pub memory: Arc<Memory>,
    pub skills: Arc<SkillStore>,
    pub mcp: Arc<McpHub>,
    pub scheduler: Arc<Scheduler>,
    pub running: Vec<String>,
    pub restart: Arc<Notify>,
    pub tell: mpsc::UnboundedSender<String>,
}

pub const NEEDS_TAILSCALE: &str =
    "the console needs Tailscale. Run on the machine: karta onboard tailscale link";

/// The address to open for one sign-in. The part after `#` never leaves the
/// browser, so it doesn't end up in logs.
pub fn sign_in_link(paths: &KartaPaths, cfg: &KartaConfig) -> anyhow::Result<String> {
    let base = cfg.gateway.owner_base().context(NEEDS_TAILSCALE)?;
    let token = Auth::new(&paths.state_dir()).new_link()?;
    Ok(format!("{base}/console#{token}"))
}

type Shared = State<Arc<Console>>;

/// Anything that goes wrong is shown to the owner as it is.
struct Fail(StatusCode, String);

impl<E: Into<anyhow::Error>> From<E> for Fail {
    fn from(e: E) -> Self {
        Fail(StatusCode::BAD_REQUEST, format!("{:#}", e.into()))
    }
}

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

type Reply = Result<Json<Value>, Fail>;

fn done() -> Reply {
    Ok(Json(json!({"ok": true})))
}

/// Someone (often an agent) changed the text since the page loaded it.
fn unchanged(path: &FsPath, was: &Option<String>) -> Result<(), Fail> {
    let now = std::fs::read_to_string(path).unwrap_or_default();
    match was {
        Some(w) if *w != now => Err(Fail(
            StatusCode::CONFLICT,
            "This changed since you opened it, maybe by an agent. Copy your text, reload, and edit again."
                .into(),
        )),
        _ => Ok(()),
    }
}

/// Never leave a half-written file behind.
fn write(path: &FsPath, text: &str) -> anyhow::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", path.display()))?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

impl Console {
    pub fn new(p: Parts) -> Arc<Self> {
        let mut c = Self {
            auth: Auth::new(&p.paths.state_dir()),
            skill_directory: Default::default(),
            mcp_registry: Default::default(),
            started_with: String::new(),
            paths: p.paths,
            gateway: p.gateway,
            vault: p.vault,
            provider: p.provider,
            memory: p.memory,
            skills: p.skills,
            mcp: p.mcp,
            scheduler: p.scheduler,
            running: p.running,
            restart: p.restart,
            tell: p.tell,
        };
        c.started_with = c.start_files();
        Arc::new(c)
    }

    fn config(&self) -> anyhow::Result<KartaConfig> {
        KartaConfig::load(&self.paths.config_file())
    }

    fn agents(&self) -> anyhow::Result<Vec<AgentDef>> {
        load_agents(&self.config()?.agents_dir())
    }

    fn agent(&self, name: &str) -> anyhow::Result<AgentDef> {
        self.agents()?.into_iter().find(|a| a.file.name == name).with_context(|| format!("no agent `{name}`"))
    }

    /// Everything that only takes effect after a restart.
    fn start_files(&self) -> String {
        let mut s = std::fs::read_to_string(self.paths.config_file()).unwrap_or_default();
        for a in self.agents().unwrap_or_default() {
            s.push_str(&toml::to_string(&a.file).unwrap_or_default());
        }
        s
    }
}

pub fn router(c: Arc<Console>) -> Router {
    let api = Router::new()
        .route("/overview", get(overview))
        .route("/health", get(health))
        .route("/restart", post(restart))
        .route("/sign-out", post(sign_out))
        .route("/agents", get(agents).post(add_agent))
        .route("/agents/{name}", put(put_agent).delete(remove_agent))
        .route("/skills", get(skills))
        .route("/skills/{name}", put(put_skill).delete(remove_skill))
        .route("/skills/{name}/file", get(skill_file).put(put_skill_file).delete(remove_skill_file))
        .route("/find/skills", get(find_skills).post(install_skill))
        .route("/find/mcp", get(find_mcp))
        .route("/mcp", get(mcp))
        .route("/mcp/{name}", put(put_mcp).delete(remove_mcp))
        .route("/mcp/{name}/tools", get(mcp_tools))
        .route("/memory", get(facts).post(add_fact))
        .route("/memory/{id}", put(put_fact).delete(remove_fact))
        .route("/memory/{id}/traces", post(traces))
        .route("/memory/{id}/forget", post(forget))
        .route("/profile", get(profile).put(put_profile))
        .route("/schedule", get(schedule).post(add_task))
        .route("/schedule/{agent}/{id}", axum::routing::delete(remove_task))
        .route("/keys", get(keys).put(put_key))
        .route("/keys/remove", post(remove_key))
        .route("/settings", get(settings).put(put_settings))
        .route("/settings/models", get(provider_models))
        .route("/config", get(raw_config).put(put_raw_config))
        .route("/activity", get(activity))
        .route("/sites", get(sites).post(add_site))
        .route("/sites/remove", post(remove_site))
        .route_layer(middleware::from_fn_with_state(c.clone(), signed_in));
    let ui = |kind: &'static str, text: &'static str| {
        get(async move || {
            let csp = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; font-src 'self'; img-src data:; \
                       base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
            (
                [
                    (header::CONTENT_TYPE, kind),
                    (header::CONTENT_SECURITY_POLICY, csp),
                    (header::CACHE_CONTROL, "no-cache"),
                    (header::REFERRER_POLICY, "no-referrer"),
                ],
                text,
            )
        })
    };
    Router::new()
        .route("/console", ui("text/html; charset=utf-8", include_str!("ui/index.html")))
        .route("/console/app.js", ui("text/javascript; charset=utf-8", include_str!("ui/app.js")))
        .route("/console/style.css", ui("text/css; charset=utf-8", include_str!("ui/style.css")))
        .route("/console/sign-in", post(sign_in))
        .nest("/console/api", api)
        .layer(middleware::from_fn_with_state(c.clone(), on_the_tailnet))
        .with_state(c)
}

/// The visitor's Tailscale login, checked against the linked ones.
#[derive(Clone)]
struct Login(String);

async fn on_the_tailnet(State(c): Shared, headers: HeaderMap, mut req: Request, next: Next) -> Response {
    match karta_gateway::web::require_identity(&c.gateway, &headers).await {
        Ok(who) => {
            req.extensions_mut().insert(Login(who));
            next.run(req).await
        }
        Err(r) => r,
    }
}

async fn signed_in(State(c): Shared, req: Request, next: Next) -> Response {
    let key = req.headers().get("x-karta-session").and_then(|v| v.to_str().ok()).unwrap_or_default();
    let who = req.extensions().get::<Login>().map(|l| l.0.clone()).unwrap_or_default();
    if !c.auth.valid(key, &who) {
        return Fail(StatusCode::UNAUTHORIZED, "Not signed in.".into()).into_response();
    }
    if req.method() != axum::http::Method::GET {
        tracing::info!(login = %who, "console: {} {}", req.method(), req.uri().path());
    }
    let mut r = next.run(req).await;
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

#[derive(Deserialize)]
struct SignIn {
    link: String,
}

async fn sign_in(
    State(c): Shared,
    axum::Extension(who): axum::Extension<Login>,
    Json(b): Json<SignIn>,
) -> Reply {
    let Some(session) = c.auth.sign_in(&b.link, &who.0)? else {
        return Err(Fail(StatusCode::UNAUTHORIZED, "This link was already used or is too old.".into()));
    };
    let _ = c.tell.send(format!(
        "🔓 {} signed in to the console. If that wasn't you, run `karta console --sign-out` on the machine.",
        who.0
    ));
    Ok(Json(json!({"session": session})))
}

async fn sign_out(State(c): Shared) -> Reply {
    c.auth.sign_out_everywhere()?;
    done()
}

// ---- overview -------------------------------------------------------------

async fn overview(State(c): Shared, axum::Extension(who): axum::Extension<Login>) -> Reply {
    let quota = c.provider.quotas().await.ok();
    let previews: Vec<Value> =
        c.gateway.previews.list().await.iter().map(|p| json!({"title": p.title, "url": p.url})).collect();
    let tasks = c.scheduler.all().unwrap_or_default();
    Ok(Json(json!({
        "login": who.0,
        "version": env!("CARGO_PKG_VERSION"),
        "agents": c.agents()?.iter().map(|a| json!({
            "name": a.file.name, "role": a.file.role, "lead": a.file.lead, "model": a.file.model,
            "running": c.running.contains(&a.file.name),
        })).collect::<Vec<_>>(),
        "quota": quota.as_ref().and_then(karta_providers::describe_quota),
        "previews": previews,
        "next_task": tasks.first().map(task_json),
        "restart_needed": c.start_files() != c.started_with,
    })))
}

/// The doctor checks take a few seconds, so the page asks for them separately.
async fn health(State(c): Shared) -> Reply {
    let checks = doctor::checks(&c.paths).await;
    let level = |l: Level| match l {
        Level::Ok => "ok",
        Level::Warn => "warn",
        Level::Fail => "fail",
    };
    Ok(Json(json!(
        checks
            .iter()
            .map(|k| json!({"level": level(k.level), "what": k.what, "fix": k.fix}))
            .collect::<Vec<_>>()
    )))
}

async fn restart(State(c): Shared) -> Reply {
    // Don't restart into files that can't be read.
    let cfg = c.config()?;
    if load_agents(&cfg.agents_dir())?.is_empty() {
        bail_with("there are no agents")?;
    }
    c.restart.notify_one();
    done()
}

// ---- agents ---------------------------------------------------------------

async fn agents(State(c): Shared) -> Reply {
    let cfg = c.config()?;
    let keys: Vec<String> = c.vault.list().await?.into_iter().map(|m| m.name).collect();
    let list: Vec<Value> = c
        .agents()?
        .iter()
        .map(|a| {
            let bot = a.file.telegram_bot.as_deref().and_then(parse_handle).unwrap_or_default();
            json!({
                "file": a.file, "soul": a.soul,
                "heartbeat": std::fs::read_to_string(a.dir.join("HEARTBEAT.md")).unwrap_or_default(),
                "has_bot": keys.iter().any(|k| k == bot),
            })
        })
        .collect();
    let skills: Vec<String> = c.skills.all().into_iter().map(|s| s.name).collect();
    Ok(Json(json!({
        "agents": list, "tools": &TOOL_NAMES[..], "skills": skills, "model_roles": cfg.models.roles,
        "heartbeat_minutes": cfg.automation.heartbeat_minutes,
    })))
}

#[derive(Deserialize)]
struct AgentIn {
    file: AgentFile,
    soul: String,
    #[serde(default)]
    heartbeat: String,
    was_soul: Option<String>,
    was_heartbeat: Option<String>,
}

fn check_agent(f: &AgentFile, cfg: &KartaConfig, others: &[AgentDef]) -> anyhow::Result<()> {
    ensure!(!f.role.trim().is_empty(), "give the agent a role");
    let known_model = cfg.models.roles.contains_key(&f.model) || f.model.contains([':', '-']);
    ensure!(known_model, "`{}` is neither a model role nor a model id", f.model);
    ensure!((1..=200).contains(&f.max_steps), "steps per message must be between 1 and 200");
    ensure!(f.basic_tools || !f.tools.is_empty(), "choose at least one tool");
    if let Some(t) = f.tools.iter().find(|t| *t != "*" && !TOOL_NAMES.contains(&t.as_str())) {
        bail!("there is no tool called `{t}`");
    }
    for d in &f.delegates_to {
        ensure!(*d != f.name && others.iter().any(|a| a.file.name == *d), "there is no teammate `{d}`");
    }
    if let Some(b) = &f.telegram_bot {
        ensure!(
            parse_handle(b).is_some(),
            "the bot token must be a handle like secret://telegram/{}",
            f.name
        );
    }
    Ok(())
}

async fn put_agent(State(c): Shared, Path(name): Path<String>, Json(b): Json<AgentIn>) -> Reply {
    let (cfg, all) = (c.config()?, c.agents()?);
    let old = c.agent(&name)?;
    if b.file.name != name {
        bail_with("an agent's name can't change; add a new one instead")?;
    }
    check_agent(&b.file, &cfg, &all)?;
    if old.file.lead && !b.file.lead {
        bail_with("one agent must be the lead; make another one the lead instead")?;
    }
    let (soul, heartbeat) = (old.dir.join("SOUL.md"), old.dir.join("HEARTBEAT.md"));
    unchanged(&soul, &b.was_soul)?;
    unchanged(&heartbeat, &b.was_heartbeat)?;
    if b.file.lead {
        for mut a in all.into_iter().filter(|a| a.file.lead && a.file.name != name) {
            a.file.lead = false;
            a.save()?;
        }
    }
    AgentDef { file: b.file, soul: String::new(), dir: old.dir.clone() }.save()?;
    write(&soul, &b.soul)?;
    if b.heartbeat.trim().is_empty() {
        let _ = std::fs::remove_file(&heartbeat);
    } else {
        write(&heartbeat, &b.heartbeat)?;
    }
    done()
}

fn bail_with(msg: &str) -> anyhow::Result<()> {
    bail!("{msg}")
}

#[derive(Deserialize)]
struct NewAgent {
    name: String,
    role: String,
}

async fn add_agent(State(c): Shared, Json(b): Json<NewAgent>) -> Reply {
    use karta_onboard::team::{plain_member, valid_member_name, write_member};
    let all = c.agents()?;
    if !valid_member_name(&b.name) {
        bail_with("use up to 20 lowercase letters, digits and dashes for the name, starting with a letter")?;
    }
    if all.iter().any(|a| a.file.name == b.name) {
        bail_with("there is already an agent with this name")?;
    }
    let role = b.role.trim().to_string();
    if role.is_empty() {
        bail_with("give the agent a role")?;
    }
    let m = plain_member(&b.name, &role, all.is_empty());
    write_member(&m, &c.config()?.workspace_dir())?;
    done()
}

/// Take an agent off the team. Its folder is kept in `retired-agents/`.
pub fn retire_agent(
    workspace: &std::path::Path,
    scheduler: &karta_scheduler::Scheduler,
    name: &str,
) -> anyhow::Result<()> {
    let agents = workspace.join("agents");
    let retired = workspace.join("retired-agents");
    std::fs::create_dir_all(&retired)?;
    std::fs::rename(agents.join(name), retired.join(format!("{name}-{}", chrono::Utc::now().timestamp())))?;
    for mut other in karta_core::config::load_agents(&agents)? {
        if other.file.delegates_to.iter().any(|d| d == name) {
            other.file.delegates_to.retain(|d| d != name);
            other.save()?;
        }
    }
    for t in scheduler.list(name)? {
        scheduler.cancel(name, &t.id)?;
    }
    Ok(())
}

async fn remove_agent(State(c): Shared, Path(name): Path<String>) -> Reply {
    let a = c.agent(&name)?;
    if a.file.lead {
        bail_with("this is the lead; make another agent the lead first")?;
    }
    retire_agent(&c.config()?.workspace_dir(), &c.scheduler, &name)?;
    done()
}

// ---- skills ---------------------------------------------------------------

async fn skills(State(c): Shared) -> Reply {
    let list: Vec<Value> = c
        .skills
        .all()
        .iter()
        .map(|s| {
            json!({"name": s.name, "description": s.description, "body": s.body, "builtin": s.dir.is_none(),
                "files": c.skills.files(&s.name)})
        })
        .collect();
    Ok(Json(json!(list)))
}

#[derive(Deserialize)]
struct SkillIn {
    description: String,
    body: String,
    /// The instructions as loaded; `None` for a new skill.
    was: Option<String>,
}

async fn put_skill(State(c): Shared, Path(name): Path<String>, Json(b): Json<SkillIn>) -> Reply {
    if b.description.trim().is_empty() || b.body.trim().is_empty() {
        bail_with("a skill needs a description and instructions")?;
    }
    let now = c.skills.all().into_iter().find(|s| s.name == name).map(|s| s.body);
    if now != b.was {
        let msg = match b.was {
            None => "There is already a skill with this name.",
            Some(_) => {
                "This skill changed since you opened it, maybe by an agent. Copy your text and reload."
            }
        };
        return Err(Fail(StatusCode::CONFLICT, msg.into()));
    }
    c.skills.save(&name, b.description.trim(), &b.body, &[])?;
    done()
}

async fn remove_skill(State(c): Shared, Path(name): Path<String>) -> Reply {
    c.skills.remove(&name)?;
    done()
}

#[derive(Deserialize)]
struct FileAt {
    path: String,
}

#[derive(Deserialize)]
struct FileIn {
    path: String,
    text: String,
    was: Option<String>,
}

/// A file inside a skill's folder, and nothing else.
fn skill_path(c: &Console, name: &str, rel: &str) -> anyhow::Result<PathBuf> {
    let dir = c.skills.folder(name).with_context(|| format!("`{name}` is not an installed skill"))?;
    let plain = FsPath::new(rel).components().all(|p| matches!(p, std::path::Component::Normal(_)));
    ensure!(plain && !rel.is_empty() && rel != "SKILL.md", "`{rel}` is not a file name inside the skill");
    karta_tools::fs::confine(&dir, rel)
}

async fn skill_file(State(c): Shared, Path(name): Path<String>, Query(q): Query<FileAt>) -> Reply {
    let text = std::fs::read(skill_path(&c, &name, &q.path)?)?;
    let text = String::from_utf8(text).ok().context("this is not a text file")?;
    Ok(Json(json!({"text": text})))
}

async fn put_skill_file(State(c): Shared, Path(name): Path<String>, Json(b): Json<FileIn>) -> Reply {
    let p = skill_path(&c, &name, &b.path)?;
    unchanged(&p, &b.was)?;
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    if p.exists() {
        // Keeps the permissions, so scripts stay runnable.
        std::fs::write(&p, b.text)?;
    } else {
        write(&p, &b.text)?;
    }
    done()
}

async fn remove_skill_file(State(c): Shared, Path(name): Path<String>, Query(q): Query<FileAt>) -> Reply {
    std::fs::remove_file(skill_path(&c, &name, &q.path)?)?;
    done()
}

async fn find_skills(State(c): Shared, Query(s): Query<Search>) -> Reply {
    let q = s.q.trim();
    ensure_text(q, "write what the skill should help with")?;
    let list = c.skill_directory.find(q).await?;
    let link = |id: &str| {
        let repo: Vec<&str> = id.split('/').take(2).collect();
        format!("https://github.com/{}", repo.join("/"))
    };
    Ok(Json(json!(
        list.iter()
            .map(|f| json!({"id": f.id, "name": f.name, "installs": f.installs, "link": link(&f.id)}))
            .collect::<Vec<_>>()
    )))
}

#[derive(Deserialize)]
struct SkillId {
    id: String,
}

async fn install_skill(State(c): Shared, Json(b): Json<SkillId>) -> Reply {
    let p = c.skill_directory.get(&b.id).await?;
    c.skills.install(&p)?;
    Ok(Json(json!({"name": p.name})))
}

fn ensure_text(s: &str, msg: &str) -> anyhow::Result<()> {
    ensure!(!s.trim().is_empty(), "{msg}");
    Ok(())
}

// ---- MCP servers ----------------------------------------------------------

async fn find_mcp(State(c): Shared, Query(s): Query<Search>) -> Reply {
    ensure_text(&s.q, "write the name of an app or service")?;
    Ok(Json(json!(c.mcp_registry.find(&s.q).await?)))
}

async fn mcp(State(c): Shared) -> Reply {
    Ok(Json(json!(c.mcp.servers()?)))
}

async fn put_mcp(State(c): Shared, Path(name): Path<String>, Json(cfg): Json<ServerConfig>) -> Reply {
    c.mcp.put_server(&name, cfg).await?;
    done()
}

async fn remove_mcp(State(c): Shared, Path(name): Path<String>) -> Reply {
    c.mcp.remove_server(&name).await?;
    done()
}

async fn mcp_tools(State(c): Shared, Path(name): Path<String>) -> Reply {
    let tools = c.mcp.tools(&name).await?;
    Ok(Json(json!(
        tools
            .iter()
            .map(|(n, d, r)| json!({"name": n, "description": d, "read_only": r}))
            .collect::<Vec<_>>()
    )))
}

// ---- memory ---------------------------------------------------------------

#[derive(Deserialize)]
struct Search {
    #[serde(default)]
    q: String,
}

async fn facts(State(c): Shared, Query(s): Query<Search>) -> Reply {
    const MAX: usize = 300;
    let list = c.memory.browse(s.q.trim(), MAX)?;
    let mut before = c.memory.history()?;
    // Of the agent that has the most.
    let used =
        c.agents()?.iter().map(|a| c.memory.rules_length(&a.file.name)).collect::<Result<Vec<_>, _>>()?;
    Ok(Json(json!({
        "more": list.len() == MAX,
        "rules": {"used": used.into_iter().max().unwrap_or(0), "max": karta_memory::MAX_LIST},
        "facts": list.iter().map(|f| json!({
            "id": f.id, "agent": f.agent, "text": f.text, "importance": f.importance, "uses": f.uses,
            "created": f.created, "source": f.from.source.name(), "origin": f.from.origin,
            "quote": f.from.quote, "rule": f.rule, "said": f.said, "until": f.until.map(|end| end - 1),
            "before": before.remove(&f.id).unwrap_or_default().iter()
                .map(|old| json!({"text": old.text, "until": old.ended})).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })))
}

#[derive(Deserialize)]
struct FactIn {
    /// Empty = the whole team.
    #[serde(default)]
    agent: String,
    text: String,
    importance: f64,
    /// For a change: let the whole team know it.
    #[serde(default)]
    share: bool,
    /// Every agent sees it with every message. Left out: as it was.
    rule: Option<bool>,
}

impl FactIn {
    fn check(&self) -> anyhow::Result<()> {
        if self.rule == Some(true) && self.text.trim().chars().count() > karta_memory::MAX_RULE {
            bail_with(&format!("a rule may have {} characters", karta_memory::MAX_RULE))?;
        }
        Ok(())
    }
}

async fn add_fact(State(c): Shared, Json(b): Json<FactIn>) -> Reply {
    let text = b.text.trim();
    if text.is_empty() {
        bail_with("write what to remember")?;
    }
    if !b.agent.is_empty() {
        c.agent(&b.agent)?;
    }
    b.check()?;
    if b.rule == Some(true) {
        c.memory.add_rule(&b.agent, text, b.importance).await?;
        return done();
    }
    let from = Provenance { source: Source::Owner, ..Default::default() };
    c.memory.remember(&b.agent, text, b.importance, vec![], b.agent.is_empty(), from).await?;
    done()
}

async fn put_fact(State(c): Shared, Path(id): Path<i64>, Json(b): Json<FactIn>) -> Reply {
    if b.text.trim().is_empty() {
        bail_with("the text is empty; use Forget to remove it")?;
    }
    b.check()?;
    if !c.memory.edit(id, b.text.trim(), b.importance, b.share).await? {
        bail_with("this memory is gone")?;
    }
    if let Some(rule) = b.rule {
        c.memory.set_rule(id, rule)?;
    }
    done()
}

#[derive(Deserialize)]
struct Whose {
    #[serde(default)]
    agent: String,
}

async fn remove_fact(State(c): Shared, Path(id): Path<i64>, Query(w): Query<Whose>) -> Reply {
    if !c.memory.delete(&w.agent, id)? {
        bail_with("this memory is already gone")?;
    }
    done()
}

#[derive(Deserialize)]
struct ForgetIn {
    /// Messages with these go as well.
    #[serde(default)]
    words: Vec<String>,
    /// What the list had, when the owner agreed to it.
    #[serde(default)]
    facts: Vec<i64>,
    #[serde(default)]
    messages: Vec<i64>,
    #[serde(default)]
    mark: String,
}

/// What belongs to a memory, for the owner to look at before it goes.
async fn traces(State(c): Shared, Path(id): Path<i64>, Json(b): Json<ForgetIn>) -> Reply {
    const MAX: usize = 200;
    let t = c.memory.traces(&[id], &b.words)?;
    if t.facts.len() + t.messages.len() > MAX {
        bail_with(&format!("{} have these words. Use rarer ones.", t.count()))?;
    }
    Ok(Json(json!({
        "items": t.items(None),
        "mark": t.mark(),
        "facts": t.facts.iter().map(|f| f.id).collect::<Vec<_>>(),
        "messages": t.messages.iter().map(|m| m.id).collect::<Vec<_>>(),
    })))
}

async fn forget(State(c): Shared, Path(id): Path<i64>, Json(b): Json<ForgetIn>) -> Reply {
    if b.words.is_empty() {
        bail_with("say which words give it away; without them it can't be found in chats and files")?;
    }
    let t = c.memory.traces(&[id], &b.words)?.only(&b.facts, &b.messages, &b.mark)?;
    let cleaned = c.memory.forget(t).await?;
    let (files, all) = c.memory.still_mentioned(&b.words).await;
    Ok(Json(json!({"cleaned": cleaned, "files": files, "all": all})))
}

#[derive(Deserialize)]
struct TextIn {
    text: String,
    was: Option<String>,
}

async fn profile(State(c): Shared) -> Reply {
    Ok(Json(json!({"text": std::fs::read_to_string(c.memory.profile_path()).unwrap_or_default()})))
}

async fn put_profile(State(c): Shared, Json(b): Json<TextIn>) -> Reply {
    unchanged(c.memory.profile_path(), &b.was)?;
    write(c.memory.profile_path(), &b.text)?;
    done()
}

// ---- schedule -------------------------------------------------------------

fn task_json(t: &Task) -> Value {
    json!({"id": t.id, "agent": t.agent, "prompt": t.prompt, "cron": t.cron, "outside": t.outside,
        "next": t.next.format("%a %d %b %Y, %H:%M").to_string()})
}

async fn schedule(State(c): Shared) -> Reply {
    Ok(Json(json!(c.scheduler.all()?.iter().map(task_json).collect::<Vec<_>>())))
}

#[derive(Deserialize)]
struct TaskIn {
    agent: String,
    prompt: String,
    cron: Option<String>,
    at: Option<String>,
}

async fn add_task(State(c): Shared, Json(b): Json<TaskIn>) -> Reply {
    c.agent(&b.agent)?;
    if b.prompt.trim().is_empty() {
        bail_with("write what the agent should do")?;
    }
    let cron = b.cron.filter(|s| !s.trim().is_empty());
    let next = match (&cron, b.at.filter(|s| !s.trim().is_empty())) {
        (Some(_), None) => chrono::Local::now(),
        (None, Some(at)) => karta_scheduler::parse_at(&at)?,
        _ => return Err(anyhow::anyhow!("give either a time or a repeat rule").into()),
    };
    if cron.is_none() && next < chrono::Local::now() {
        bail_with("that time is in the past")?;
    }
    let id = uuid::Uuid::new_v4().simple().to_string()[..6].to_string();
    // "console" is no chat id, so the reply goes to the owner's own chat.
    let t = Task { id, agent: b.agent, chat: "console".into(), prompt: b.prompt, cron, next, outside: None };
    Ok(Json(task_json(&c.scheduler.add(t)?)))
}

async fn remove_task(State(c): Shared, Path((agent, id)): Path<(String, String)>) -> Reply {
    if !c.scheduler.cancel(&agent, &id)? {
        bail_with("this task already ran or was cancelled")?;
    }
    done()
}

// ---- keys -----------------------------------------------------------------

async fn keys(State(c): Shared) -> Reply {
    let list = c.vault.list().await?;
    Ok(Json(json!(
        list.iter()
            .map(|m| {
                json!({"name": m.name, "scopes": m.scopes, "created": m.created_at, "used": m.last_used_at})
            })
            .collect::<Vec<_>>()
    )))
}

#[derive(Deserialize)]
struct KeyIn {
    name: String,
    /// Empty = keep the saved value and only change who may use it.
    #[serde(default)]
    value: String,
    scopes: Vec<String>,
}

async fn put_key(State(c): Shared, Json(b): Json<KeyIn>) -> Reply {
    let scopes: Vec<String> =
        b.scopes.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    if scopes.is_empty() {
        bail_with("name at least one tool or server that may use this key, or * for all")?;
    }
    if b.value.trim().is_empty() {
        c.vault.set_scopes(&b.name, scopes).await?;
    } else {
        c.vault.put(&b.name, SecretString::from(b.value.trim().to_string()), scopes).await?;
    }
    done()
}

#[derive(Deserialize)]
struct KeyName {
    name: String,
}

async fn remove_key(State(c): Shared, Json(b): Json<KeyName>) -> Reply {
    if !c.vault.remove(&b.name).await? {
        bail_with("this key is already gone")?;
    }
    done()
}

// ---- settings -------------------------------------------------------------

async fn settings(State(c): Shared) -> Reply {
    let cfg = c.config()?;
    let live = c.provider.listed().await;
    let why = live.as_ref().err().map(|e| format!("{e:#}"));
    let offer = Offer::new(live.unwrap_or_default(), c.provider.can_embed());
    // Also those the owner hasn't chosen yet.
    let models = MODEL_ROLES.map(|r| (r, cfg.models.roles.get(r).cloned().unwrap_or_default()));
    Ok(Json(json!({
        "models": std::collections::BTreeMap::from(models), "offer": offer, "no_offer": why, "automation": cfg.automation,
        "provider": cfg.provider.kind,
        "providers": karta_providers::CHOICES.iter().map(|p| json!({"kind": p.kind, "title": p.title, "key": p.key, "page": p.key_page})).collect::<Vec<_>>(),
        "requests_per_minute": cfg.provider.requests_per_minute,
        "approval_timeout_secs": cfg.telegram.approval_timeout_secs,
        "logins": c.gateway.logins().await, "address": cfg.gateway.public_base(),
    })))
}

#[derive(Deserialize)]
struct ProviderAt {
    provider: String,
}

async fn provider_key(c: &Console, to: &Choice) -> anyhow::Result<SecretString> {
    c.vault.resolve(to.key, "provider").await.map_err(|_| {
        anyhow::anyhow!(
            "first save your {} key under Keys, named `{}` and allowed for `provider`",
            to.title,
            to.key
        )
    })
}

/// The models of a provider the owner may change to.
async fn provider_models(State(c): Shared, Query(q): Query<ProviderAt>) -> Reply {
    let to = karta_providers::choice(&q.provider).context("no such provider")?;
    let key = provider_key(&c, to).await?;
    let mut cfg = c.config()?;
    cfg.provider.kind = to.kind.into();
    cfg.provider.base_url = to.base_url.into();
    let p = Backend::from_config(&cfg, key)?;
    Ok(Json(json!(Offer::new(p.listed().await?, p.can_embed()))))
}

#[derive(Deserialize)]
struct SettingsIn {
    #[serde(default)]
    provider: Option<String>,
    models: std::collections::BTreeMap<String, String>,
    automation: AutomationConfig,
    requests_per_minute: u32,
    approval_timeout_secs: u64,
}

fn check_config(cfg: &KartaConfig) -> anyhow::Result<()> {
    let missing = cfg.models.missing();
    ensure!(missing.is_empty(), "choose a model for `{}`", missing.join("`, `"));
    if !cfg.automation.sleep_at.is_empty() {
        let ok = chrono::NaiveTime::parse_from_str(&cfg.automation.sleep_at, "%H:%M").is_ok();
        ensure!(ok, "the nightly time must look like 03:30");
    }
    ensure!(cfg.provider.requests_per_minute > 0, "requests per minute must be at least 1");
    ensure!(cfg.telegram.approval_timeout_secs >= 30, "the approval time must be at least 30 seconds");
    ensure!(parse_handle(&cfg.provider.api_key).is_some(), "provider.api_key must be a secret:// handle");
    let listen: std::net::SocketAddr = cfg.gateway.listen.parse().context("gateway.listen")?;
    ensure!(listen.ip().is_loopback(), "gateway.listen must be a local address like 127.0.0.1:18080");
    ensure!(!load_agents(&cfg.agents_dir())?.is_empty(), "there are no agents in this workspace");
    Ok(())
}

async fn put_settings(State(c): Shared, Json(b): Json<SettingsIn>) -> Reply {
    let mut cfg = c.config()?;
    if let Some(to) = b.provider.filter(|p| *p != cfg.provider.kind) {
        let to = karta_providers::choice(&to).context("no such provider")?;
        provider_key(&c, to).await?;
        // Before anything changes: agents lose models of their own here.
        let open = |r: &&&str| b.models.get(**r).is_none_or(|m| m.trim().is_empty());
        if let Some(role) = MODEL_ROLES.iter().find(open) {
            bail_with(&format!("choose a model for `{role}`"))?;
        }
        let agents = cfg.agents_dir();
        karta_providers::switch_to(&mut cfg, to, &agents)?;
    }
    cfg.models.roles = b.models;
    cfg.automation = b.automation;
    cfg.provider.requests_per_minute = b.requests_per_minute;
    cfg.telegram.approval_timeout_secs = b.approval_timeout_secs;
    check_config(&cfg)?;
    write(&c.paths.config_file(), &toml::to_string_pretty(&cfg)?)?;
    done()
}

async fn raw_config(State(c): Shared) -> Reply {
    Ok(Json(json!({"text": std::fs::read_to_string(c.paths.config_file())?})))
}

async fn put_raw_config(State(c): Shared, Json(b): Json<TextIn>) -> Reply {
    let path = c.paths.config_file();
    unchanged(&path, &b.was)?;
    check_config(&toml::from_str(&b.text)?)?;
    std::fs::copy(&path, path.with_extension("toml.bak"))?;
    write(&path, &b.text)?;
    done()
}

// ---- sites ----------------------------------------------------------------

/// A site that was refused, from either kind of log entry.
fn refused_site(v: &Value) -> Option<Value> {
    let site = match v["kind"].as_str()? {
        "blocked" => v["site"].as_str()?,
        "action" if v["tool"] == "network" && v["allowed"] == false => {
            v["summary"].as_str()?.lines().next()?.strip_prefix("connect to ")?
        }
        _ => return None,
    };
    Some(json!({"ts": v["ts"], "agent": v["agent"], "site": site, "why": v["why"]}))
}

async fn sites(State(c): Shared) -> Reply {
    let (approved, local) = c.gateway.policy.sites.all()?;
    let log = tail(&c.paths.state_dir().join("audit.jsonl"), 200, |v| refused_site(v).is_some());
    let mut seen = std::collections::HashSet::new();
    let blocked: Vec<Value> = log
        .iter()
        .filter_map(refused_site)
        .filter(|b| seen.insert((b["agent"].to_string(), b["site"].to_string())))
        .take(30)
        .collect();
    let open = c.config()?.network.commands == karta_core::config::Commands::Open;
    Ok(Json(json!({"approved": approved, "local": local, "blocked": blocked, "open": open})))
}

#[derive(Deserialize)]
struct SiteIn {
    site: String,
    /// A device at home instead of a public site.
    #[serde(default)]
    local: bool,
    #[serde(default)]
    server: Option<String>,
}

async fn add_site(State(c): Shared, Json(b): Json<SiteIn>) -> Reply {
    // People paste whole addresses.
    let text = b.site.trim();
    let text = text.split_once("://").map_or(text, |(_, rest)| rest);
    let text = text.split('/').next().unwrap_or_default();
    ensure_text(text, "write a site, like example.com")?;
    let policy = &c.gateway.policy;
    if b.local {
        policy.sites.add_local(text).context("write a device, like 192.168.1.20:8123")?;
    } else {
        let site = Site::parse(text, 443).context("write a site, like example.com")?;
        policy.open(&site).context("add it as a device at home instead")?;
        policy.sites.approve(&site, "you", None)?;
    }
    done()
}

async fn remove_site(State(c): Shared, Json(b): Json<SiteIn>) -> Reply {
    let sites = &c.gateway.policy.sites;
    let gone =
        if b.local { sites.remove_local(&b.site)? } else { sites.remove(&b.site, b.server.as_deref())? };
    if !gone {
        bail_with("this site was already removed")?;
    }
    done()
}

// ---- activity -------------------------------------------------------------

/// The last entries of a log that `keep` wants, newest first.
fn tail(path: &FsPath, max: usize, keep: impl Fn(&Value) -> bool) -> Vec<Value> {
    use std::io::{Read, Seek, SeekFrom};
    let read = || -> std::io::Result<String> {
        let mut f = std::fs::File::open(path)?;
        let from = f.metadata()?.len().saturating_sub(400_000);
        f.seek(SeekFrom::Start(from))?;
        let mut b = Vec::new();
        f.read_to_end(&mut b)?;
        Ok(String::from_utf8_lossy(&b).into_owned())
    };
    let text = read().unwrap_or_default();
    text.lines().rev().filter_map(|l| serde_json::from_str(l).ok()).filter(|v| keep(v)).take(max).collect()
}

async fn activity(State(c): Shared) -> Reply {
    let state = c.paths.state_dir();
    Ok(Json(json!({
        "approvals": tail(&state.join("audit.jsonl"), 100, |v| v["kind"] == "action"),
        "turns": tail(&state.join("turns.jsonl"), 100, |_| true),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Saving replaces them all, so one that the page doesn't send is reset.
    #[test]
    fn the_page_sends_every_automation_setting() {
        let page = include_str!("ui/app.js");
        let sent = page.split_once("automation: { ").unwrap().1.split_once(" }").unwrap().0;
        let all = serde_json::to_value(AutomationConfig::default()).unwrap();
        for name in all.as_object().unwrap().keys() {
            assert!(sent.contains(&format!("{name}: ")), "{name} is not in `{sent}`");
        }
    }
}
