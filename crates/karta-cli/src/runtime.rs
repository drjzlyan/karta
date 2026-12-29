//! Wiring: config + vault + provider + memory + tools → agents.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, bail};
use karta_browser::Browsers;
use karta_core::config::{AgentDef, KartaConfig, KartaPaths, load_agents};
use karta_core::guard::{AuditGuard, Guard};
use karta_core::hooks::JsonLog;
use karta_core::llm::Provider;
use karta_core::notify::Notifier;
use karta_core::secret::parse_handle;
use karta_core::team::{AgentDirectory, Delegate};
use karta_core::{Agent, AgentSpec, Clock, SecretStore, ToolCtx, ToolRegistry};
use karta_gateway::{Gateway, PreviewManager};
use karta_mcp::McpHub;
use karta_memory::Memory;
use karta_net::policy::{Policy, Sites};
use karta_providers::{Backend, Backups};
use karta_scheduler::Scheduler;
use karta_skills::SkillStore;
use karta_tools::sandbox::Network;
use karta_tools::web::Vision;
use karta_vault::FileVault;

use crate::search_model::SearchModels;

/// Every agent has these, whatever its allowlist says: they are how it
/// remembers, learns, asks, shows its work and keeps in touch.
const BASE_TOOLS: &[&str] = &[
    "remember",
    "recall",
    "forget",
    "update_profile",
    "use_skill",
    "save_skill",
    "request_secret",
    "show_preview",
    "update_preview",
    "stop_preview",
    "send_message",
    "schedule_task",
    "list_scheduled",
    "cancel_scheduled",
];

/// What everyday work needs. On for every agent unless its `basic_tools` is off.
const BASIC_TOOLS: &[&str] = &[
    "web_search",
    "web_fetch",
    "read_file",
    "write_file",
    "edit_file",
    "list_dir",
    "shell",
    "find_skills",
    "install_skill",
    "find_mcp_servers",
    "add_mcp_server",
    "mcp_api",
    "run_code",
];

/// What a runtime is built from.
pub struct Parts {
    pub paths: KartaPaths,
    pub config: KartaConfig,
    pub vault: Arc<FileVault>,
    pub provider: Arc<Backend>,
    /// Answers the agents, for memory and pictures too. Usually `provider`.
    pub chat: Arc<dyn Provider>,
    pub policy: Arc<Policy>,
}

/// The owner's settings, their vault and the provider with its key.
pub async fn connect(paths: &KartaPaths) -> anyhow::Result<(KartaConfig, Arc<FileVault>, Arc<Backend>)> {
    let config =
        KartaConfig::load(&paths.config_file()).context("no config found; run `karta onboard` first")?;
    config.models.ready()?;
    let (vault, _) = FileVault::open_in(&paths.home, false)?;
    let vault = Arc::new(vault);

    let key_name =
        parse_handle(&config.provider.api_key).context("provider.api_key must be a secret:// handle")?;
    let key = vault
        .resolve(key_name, "provider")
        .await
        .context("missing provider key; run `karta onboard provider`")?;
    let provider = Arc::new(Backend::from_config(&config, key)?);
    Ok((config, vault, provider))
}

/// The agents' memory, the models it is searched with, and a note for the owner
/// if that isn't their first choice any more.
pub async fn open_memory(
    config: &KartaConfig,
    provider: &Arc<Backend>,
    chat: Arc<dyn Provider>,
    dir: &Path,
    db: &Path,
    souls: BTreeMap<String, PathBuf>,
) -> anyhow::Result<(Arc<Memory>, Option<Arc<SearchModels>>, Option<String>)> {
    let search = SearchModels::open(&config.models, provider)?;
    let models = config.models.list("background");
    let memory = Memory::open(dir, db, search.clone().map(|s| s as _), chat, models, souls)?;
    let note = match &search {
        Some(s) => s.choose(&memory).await?,
        None => None,
    };
    Ok((memory, search, note))
}

pub struct Runtime {
    pub paths: KartaPaths,
    pub config: KartaConfig,
    pub vault: Arc<FileVault>,
    pub provider: Arc<Backend>,
    /// Answers with the owner's lists of models.
    pub chat: Arc<Backups>,
    /// The models for memory search, if any.
    pub search: Option<Arc<SearchModels>>,
    /// See [`AgentSpec::context_chars`].
    pub context_chars: usize,
    /// The time agents are told.
    pub clock: Clock,
    pub tools: ToolRegistry,
    sandbox: Arc<dyn karta_tools::Sandbox>,
    pub agents: Vec<AgentDef>,
    pub gateway: Arc<Gateway>,
    pub directory: Arc<AgentDirectory>,
    pub memory: Arc<Memory>,
    pub skills: Arc<SkillStore>,
    pub mcp: Arc<McpHub>,
    pub browsers: Arc<Browsers>,
    pub scheduler: Arc<Scheduler>,
    audit: Arc<JsonLog>,
    trace: Arc<JsonLog>,
}

impl Runtime {
    pub async fn load(paths: KartaPaths) -> anyhow::Result<Self> {
        let (config, vault, provider) = connect(&paths).await?;
        let policy = Policy::new(Sites::open(paths.sites_file()));
        Self::assemble(Parts { paths, config, vault, chat: provider.clone(), provider, policy }).await
    }

    pub async fn assemble(parts: Parts) -> anyhow::Result<Self> {
        let Parts { paths, config, vault, provider, chat, policy } = parts;
        let chat = Backups::new(chat, &config.models);
        let agents = load_agents(&config.agents_dir())?;
        if agents.is_empty() {
            bail!("no agents in {}; run `karta onboard team`", config.agents_dir().display());
        }

        let ws = config.workspace_dir();
        let projects = ws.join("projects");
        std::fs::create_dir_all(&projects)?;
        let skills_dir = ws.join("skills");
        std::fs::create_dir_all(&skills_dir)?;
        let state = paths.state_dir();

        let previews = PreviewManager::new(config.gateway.clone(), projects.clone());
        let ports = previews.ports.clone();
        let gateway =
            Gateway::new(config.gateway.clone(), vault.clone(), previews, state.clone(), policy.clone());

        let sandbox = {
            let network = Network::from_config(&config.network)?;
            if matches!(network, Network::Shared) {
                tracing::warn!(
                    "agents' commands can contact any site (`commands = \"open\"` in config.toml)"
                );
            }
            karta_tools::detect_sandbox(&state, std::slice::from_ref(&skills_dir), network)
        };
        let vision = Arc::new(Vision { provider: chat.clone(), model: config.models.resolve("vision") });
        let skills = SkillStore::new(
            &skills_dir,
            agents.iter().map(|a| (a.file.name.clone(), a.file.skills.clone())).collect(),
        );
        let mcp = McpHub::new(ws.join("mcp.toml"), &projects, sandbox.clone(), vault.clone(), policy.clone());
        let souls: BTreeMap<_, _> =
            agents.iter().map(|a| (a.file.name.clone(), a.dir.join("SOUL.md"))).collect();
        let (memory, search, note) = open_memory(
            &config,
            &provider,
            chat.clone(),
            &ws.join("memory"),
            &state.join("memory.db"),
            souls,
        )
        .await?;
        note.into_iter().for_each(|n| chat.tell(n));
        // Their approvals and schedules may name what the owner wants forgotten.
        let mut places = vec![projects.clone(), skills_dir.clone()];
        places.extend(["schedule.json", "audit.jsonl", "audit.old.jsonl"].map(|f| state.join(f)));
        memory.look_in(places);
        // After a change of model, don't wait for the night.
        if search.as_ref().is_some_and(|s| s.is_built_in()) {
            memory.fill_in().await; // takes no time
        } else if search.is_some() {
            let memory = memory.clone();
            tokio::spawn(async move { memory.fill_in().await });
        }
        let browsers = Browsers::new(state.join("browser"), policy.clone(), ports);
        let scheduler = Scheduler::open(state.join("schedule.json"));
        let directory = AgentDirectory::new();

        let mut tools = ToolRegistry::new();
        karta_tools::register_builtin(
            &mut tools,
            sandbox.clone(),
            chat.web_search(provider.clone()),
            vision.clone(),
            policy,
        );
        karta_gateway::tools::register(&mut tools, gateway.clone(), sandbox.clone());
        karta_skills::register(&mut tools, skills.clone());
        karta_mcp::register(&mut tools, mcp.clone());
        karta_memory::register(&mut tools, memory.clone());
        karta_browser::register(&mut tools, browsers.clone(), vision);
        karta_scheduler::register(&mut tools, scheduler.clone());
        tools.register(Arc::new(Delegate { dir: directory.clone() }));

        Ok(Self {
            audit: Arc::new(JsonLog::new(state.join("audit.jsonl"))),
            trace: Arc::new(JsonLog::new(state.join("turns.jsonl"))),
            paths,
            config,
            vault,
            provider,
            chat,
            search,
            context_chars: 0,
            clock: Clock::default(),
            tools,
            sandbox,
            agents,
            gateway,
            directory,
            memory,
            skills,
            mcp,
            browsers,
            scheduler,
        })
    }

    /// Who to ask when a local MCP server contacts a new site.
    pub fn ask_about_servers(&self, guard: Arc<dyn Guard>) {
        self.mcp.ask_through(Arc::new(AuditGuard::new(guard, self.audit.clone())));
    }

    /// Whether commands run in a sandbox that holds them back.
    pub fn isolated(&self) -> bool {
        self.sandbox.isolated()
    }

    /// Build a live agent with the given guard.
    pub fn build_agent(
        &self,
        def: &AgentDef,
        guard: Arc<dyn Guard>,
        notifier: Arc<dyn Notifier>,
    ) -> anyhow::Result<Arc<Agent>> {
        self.build_agent_on(self.chat.clone(), def, guard, notifier)
    }

    /// The same, answered by another provider.
    pub fn build_agent_on(
        &self,
        chat: Arc<dyn Provider>,
        def: &AgentDef,
        guard: Arc<dyn Guard>,
        notifier: Arc<dyn Notifier>,
    ) -> anyhow::Result<Arc<Agent>> {
        let ctx = ToolCtx {
            agent: def.file.name.clone(),
            workspace: self.config.workspace_dir().join("projects"),
            guard: Arc::new(AuditGuard::new(guard, self.audit.clone())),
            secrets: self.vault.clone(),
            notifier,
            origin: None,
            notes: Default::default(),
            seen: Default::default(),
        };
        let spec = AgentSpec {
            name: def.file.name.clone(),
            role: def.file.role.clone(),
            model: self.config.models.resolve(&def.file.model),
            small_model: Some(self.config.models.resolve("small")),
            soul: def.soul.clone(),
            soul_path: Some(def.dir.join("SOUL.md")),
            max_steps: def.file.max_steps,
            context_chars: self.context_chars,
            clock: self.clock.clone(),
        };
        let mut allow = def.file.tools.clone();
        allow.extend(BASE_TOOLS.iter().map(|s| s.to_string()));
        if def.file.basic_tools {
            allow.extend(BASIC_TOOLS.iter().map(|s| s.to_string()));
        }
        if !def.file.delegates_to.is_empty() {
            allow.push("delegate".into());
        }
        let mut tools = self.tools.filtered(&allow);
        if def.file.delegates_to.is_empty() {
            tools.remove("delegate");
        }
        // Everyone can show their work, but starting a server runs a command.
        let given = |t: &str| def.file.tools.iter().any(|a| a == t);
        if !def.file.basic_tools && !["*", "shell", "show_preview"].into_iter().any(given) {
            for t in
                karta_gateway::tools::previews_without_servers(self.gateway.clone(), self.sandbox.clone())
            {
                tools.register(t);
            }
        }
        let team = TeamSection {
            me: def.file.name.clone(),
            lines: self
                .agents
                .iter()
                .filter(|a| def.file.delegates_to.contains(&a.file.name))
                .map(|a| format!("- {}: {}", a.file.name, a.file.role))
                .collect(),
        };
        let agent = Arc::new(
            Agent::new(spec, chat, tools, ctx)
                .with_memory(self.memory.clone())
                .with_trace(self.trace.clone())
                .with_section(Arc::new(team))
                .with_section(self.skills.clone())
                .with_section(self.mcp.clone()),
        );
        self.directory.insert(agent.clone(), def.file.delegates_to.clone());
        Ok(agent)
    }

    pub fn find_agent(&self, name: Option<&str>) -> anyhow::Result<&AgentDef> {
        match name {
            Some(n) => {
                self.agents.iter().find(|a| a.file.name == n).with_context(|| format!("no agent named `{n}`"))
            }
            None => Ok(self.agents.iter().find(|a| a.file.lead).unwrap_or(&self.agents[0])),
        }
    }
}

/// Tells an agent who it can delegate to.
struct TeamSection {
    me: String,
    lines: Vec<String>,
}

impl karta_core::hooks::PromptSection for TeamSection {
    fn section(&self, agent: &str) -> String {
        if self.lines.is_empty() || agent != self.me {
            return String::new();
        }
        format!("Your teammates (hand them work with `delegate`):\n{}", self.lines.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use karta_core::config::CHAT_ROLES;
    use karta_core::guard::AllowAll;
    use karta_core::notify::StderrNotifier;
    use secrecy::SecretString;

    async fn runtime(dir: &std::path::Path, agent_toml: &str) -> Runtime {
        let paths = KartaPaths::at(dir.join("home"));
        let mut cfg = KartaConfig { workspace: dir.join("ws").display().to_string(), ..Default::default() };
        CHAT_ROLES.iter().for_each(|r| cfg.models.choose(r, &["m".into()]));
        cfg.save(&paths.config_file()).unwrap();
        let (vault, _) = FileVault::open_in(&paths.home, true).unwrap();
        vault
            .put("synthetic", SecretString::from("sk-test".to_string()), vec!["provider".into()])
            .await
            .unwrap();
        std::fs::create_dir_all(dir.join("ws/agents/a")).unwrap();
        std::fs::write(dir.join("ws/agents/a/agent.toml"), agent_toml).unwrap();
        Runtime::load(paths).await.unwrap()
    }

    #[tokio::test]
    async fn onboarding_knows_every_tool() {
        let dir = tempfile::tempdir().unwrap();
        let rt = runtime(dir.path(), "name = \"a\"\n").await;
        assert_eq!(rt.tools.names(), karta_onboard::steps::TOOL_NAMES);
    }

    /// A new tool counts as outside until someone decides otherwise.
    #[tokio::test]
    async fn only_these_tools_speak_for_karta() {
        let dir = tempfile::tempdir().unwrap();
        let rt = runtime(dir.path(), "name = \"a\"\n").await;
        let own: Vec<String> = rt
            .tools
            .names()
            .into_iter()
            .filter(|n| rt.tools.get(n).unwrap().output() == karta_core::tool::Output::Own)
            .collect();
        assert_eq!(
            own,
            [
                "cancel_scheduled",
                "edit_file",
                "forget",
                "list_secrets",
                "remember",
                "request_secret",
                "revoke_secret",
                "save_skill",
                "schedule_task",
                "send_message",
                "stop_preview",
                "update_profile",
                "use_skill",
                "write_file",
            ]
        );
        // These decide themselves whether a conversation now has outside text.
        let mixed: Vec<String> = rt
            .tools
            .names()
            .into_iter()
            .filter(|n| rt.tools.get(n).unwrap().output() == karta_core::tool::Output::Mixed)
            .collect();
        assert_eq!(mixed, ["delegate", "list_scheduled", "recall"]);
    }

    #[tokio::test]
    async fn allowlists_keep_base_tools_and_drop_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let toml = "name = \"a\"\ntools = [\"read_file\"]\n";
        let rt = runtime(dir.path(), toml).await;
        let names = |rt: &Runtime| {
            rt.build_agent(&rt.agents[0], Arc::new(AllowAll), Arc::new(StderrNotifier)).unwrap().tool_names()
        };
        let basic = names(&rt);
        assert!(BASIC_TOOLS.iter().all(|t| basic.contains(&t.to_string())), "{basic:?}");
        assert!(!basic.contains(&"browser_open".into()));

        let rt = runtime(tempfile::tempdir().unwrap().path(), &format!("{toml}basic_tools = false\n")).await;
        let names = names(&rt);
        assert!(names.contains(&"read_file".into()) && names.contains(&"remember".into()));
        assert!(names.contains(&"show_preview".into()));
        assert!(!names.contains(&"shell".into()) && !names.contains(&"delegate".into()));
    }
}
