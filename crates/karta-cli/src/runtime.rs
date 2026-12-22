//! Wiring: config + vault + provider + tools → agents.

use std::sync::Arc;

use anyhow::{Context, bail};
use karta_core::config::{AgentDef, KartaConfig, KartaPaths, load_agents};
use karta_core::guard::Guard;
use karta_core::secret::parse_handle;
use karta_core::{Agent, AgentSpec, Provider, SecretStore, ToolCtx, ToolRegistry};
use karta_providers::OpenAiCompat;
use karta_tools::shell::ShellOptions;
use karta_vault::FileVault;

pub struct Runtime {
    pub paths: KartaPaths,
    pub config: KartaConfig,
    pub vault: Arc<FileVault>,
    pub provider: Arc<dyn Provider>,
    pub tools: ToolRegistry,
    pub agents: Vec<AgentDef>,
}

impl Runtime {
    pub async fn load(paths: KartaPaths) -> anyhow::Result<Self> {
        let config = KartaConfig::load(&paths.config_file())
            .context("no config found; run `karta init` first")?;
        let (vault, _) = FileVault::open_in(&paths.home, false)?;
        let vault = Arc::new(vault);

        let key_name = parse_handle(&config.provider.api_key)
            .context("provider.api_key must be a secret:// handle")?;
        let key = vault.resolve(key_name, "provider").await.with_context(|| {
            format!("missing provider key; run `karta secret add {key_name} --scope provider`")
        })?;
        let provider: Arc<dyn Provider> = match config.provider.kind.as_str() {
            "synthetic" | "openai-compatible" => Arc::new(OpenAiCompat::new(
                config.provider.kind.clone(),
                config.provider.base_url.clone(),
                key,
                config.provider.requests_per_minute,
            )),
            other => bail!("unknown provider kind `{other}`"),
        };

        let mut tools = ToolRegistry::new();
        karta_tools::register_builtin(
            &mut tools,
            karta_tools::detect_sandbox(),
            ShellOptions::default(),
        );

        let agents = load_agents(&config.agents_dir())?;
        if agents.is_empty() {
            bail!(
                "no agents in {}; run `karta init`",
                config.agents_dir().display()
            );
        }
        Ok(Self {
            paths,
            config,
            vault,
            provider,
            tools,
            agents,
        })
    }

    /// Build a live agent with the given guard.
    pub fn build_agent(&self, def: &AgentDef, guard: Arc<dyn Guard>) -> anyhow::Result<Arc<Agent>> {
        let workspace = self.config.workspace_dir().join("projects");
        std::fs::create_dir_all(&workspace)?;
        let ctx = ToolCtx {
            agent: def.file.name.clone(),
            workspace,
            guard,
            secrets: self.vault.clone(),
        };
        let spec = AgentSpec {
            name: def.file.name.clone(),
            role: def.file.role.clone(),
            model: self.config.models.resolve(&def.file.model),
            soul: def.soul.clone(),
            max_steps: def.file.max_steps,
        };
        Ok(Arc::new(Agent::new(
            spec,
            self.provider.clone(),
            self.tools.filtered(&def.file.tools),
            ctx,
        )))
    }

    pub fn find_agent(&self, name: Option<&str>) -> anyhow::Result<&AgentDef> {
        match name {
            Some(n) => self
                .agents
                .iter()
                .find(|a| a.file.name == n)
                .with_context(|| format!("no agent named `{n}`")),
            None => Ok(self
                .agents
                .iter()
                .find(|a| a.file.lead)
                .unwrap_or(&self.agents[0])),
        }
    }
}
