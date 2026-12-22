//! On-disk configuration.
//!
//! ```text
//! $KARTA_HOME (default ~/.karta)/
//!   config.toml        global settings (provider, models, telegram owners)
//!   vault.enc          encrypted secrets
//!   vault.key          vault key in dev; on Ubuntu it comes from systemd-creds
//! <workspace> (default ~/karta-workspace)/
//!   agents/<name>/agent.toml + SOUL.md
//!   projects/          where agents do their work
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone)]
pub struct KartaPaths {
    pub home: PathBuf,
}

impl KartaPaths {
    /// `$KARTA_HOME`, else `~/.karta`.
    pub fn discover() -> Self {
        let home = std::env::var_os("KARTA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                dirs::home_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join(".karta")
            });
        Self { home }
    }
    pub fn at(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }
    pub fn config_file(&self) -> PathBuf {
        self.home.join("config.toml")
    }
    pub fn vault_file(&self) -> PathBuf {
        self.home.join("vault.enc")
    }
    pub fn state_dir(&self) -> PathBuf {
        self.home.join("state")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderConfig {
    #[serde(default = "default_provider_kind")]
    pub kind: String,
    #[serde(default = "default_base_url")]
    pub base_url: String,
    /// A secret handle, e.g. `secret://synthetic`.
    #[serde(default = "default_api_key_handle")]
    pub api_key: String,
    /// Requests per minute the token bucket allows.
    #[serde(default = "default_rpm")]
    pub requests_per_minute: u32,
}

fn default_provider_kind() -> String {
    "synthetic".into()
}
fn default_base_url() -> String {
    "https://api.synthetic.new/openai/v1".into()
}
fn default_api_key_handle() -> String {
    "secret://synthetic".into()
}
fn default_rpm() -> u32 {
    60
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            kind: default_provider_kind(),
            base_url: default_base_url(),
            api_key: default_api_key_handle(),
            requests_per_minute: default_rpm(),
        }
    }
}

/// Named model roles → model ids. Agents refer to roles ("main") or to a raw id.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelsConfig {
    #[serde(flatten)]
    pub roles: BTreeMap<String, String>,
}

impl Default for ModelsConfig {
    fn default() -> Self {
        let roles = [
            ("main", "syn:large:text"),
            ("small", "syn:small:text"),
            ("vision", "syn:large:vision"),
            ("background", "infinite:small:vision"),
            ("embedding", "hf:nomic-ai/nomic-embed-text-v1.5"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        Self { roles }
    }
}

impl ModelsConfig {
    /// Resolve a role name to a model id; anything not a role is used as-is.
    pub fn resolve(&self, role_or_id: &str) -> String {
        self.roles
            .get(role_or_id)
            .cloned()
            .unwrap_or_else(|| role_or_id.to_string())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelegramConfig {
    /// Telegram user ids allowed to talk to the bots. Filled by pairing.
    #[serde(default)]
    pub owners: Vec<u64>,
    #[serde(default = "default_approval_timeout")]
    pub approval_timeout_secs: u64,
}

fn default_approval_timeout() -> u64 {
    600
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KartaConfig {
    #[serde(default = "default_workspace")]
    pub workspace: String,
    #[serde(default)]
    pub provider: ProviderConfig,
    #[serde(default)]
    pub models: ModelsConfig,
    #[serde(default)]
    pub telegram: TelegramConfig,
}

fn default_workspace() -> String {
    "~/karta-workspace".into()
}

impl Default for KartaConfig {
    fn default() -> Self {
        Self {
            workspace: default_workspace(),
            provider: ProviderConfig::default(),
            models: ModelsConfig::default(),
            telegram: TelegramConfig::default(),
        }
    }
}

impl KartaConfig {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let raw =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        toml::from_str(&raw).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, toml::to_string_pretty(self)?)?;
        Ok(())
    }

    pub fn workspace_dir(&self) -> PathBuf {
        expand_tilde(&self.workspace)
    }

    pub fn agents_dir(&self) -> PathBuf {
        self.workspace_dir().join("agents")
    }
}

/// `agents/<name>/agent.toml`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentFile {
    pub name: String,
    #[serde(default)]
    pub role: String,
    /// The lead receives messages addressed to the team.
    #[serde(default)]
    pub lead: bool,
    /// Model role name (see `[models]`) or raw model id.
    #[serde(default = "default_agent_model")]
    pub model: String,
    /// Tool allowlist; `*` = every registered tool.
    #[serde(default = "default_agent_tools")]
    pub tools: Vec<String>,
    /// Secret handle of this member's Telegram bot token.
    #[serde(default)]
    pub telegram_bot: Option<String>,
    #[serde(default = "default_max_steps")]
    pub max_steps: usize,
}

fn default_agent_model() -> String {
    "main".into()
}
fn default_agent_tools() -> Vec<String> {
    vec!["*".into()]
}
fn default_max_steps() -> usize {
    24
}

/// An agent definition loaded from disk: its config plus `SOUL.md`.
#[derive(Debug, Clone)]
pub struct AgentDef {
    pub file: AgentFile,
    pub soul: String,
    pub dir: PathBuf,
}

/// Load every `agents/*/agent.toml`, sorted by name.
pub fn load_agents(agents_dir: &Path) -> anyhow::Result<Vec<AgentDef>> {
    let mut out = Vec::new();
    if !agents_dir.exists() {
        return Ok(out);
    }
    for entry in std::fs::read_dir(agents_dir)? {
        let dir = entry?.path();
        let toml_path = dir.join("agent.toml");
        if !toml_path.is_file() {
            continue;
        }
        let raw = std::fs::read_to_string(&toml_path)?;
        let file: AgentFile =
            toml::from_str(&raw).with_context(|| format!("parsing {}", toml_path.display()))?;
        let soul = std::fs::read_to_string(dir.join("SOUL.md")).unwrap_or_default();
        out.push(AgentDef { file, soul, dir });
    }
    out.sort_by(|a, b| a.file.name.cmp(&b.file.name));
    Ok(out)
}

pub fn expand_tilde(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => dirs::home_dir().unwrap_or_default().join(rest),
        None if p == "~" => dirs::home_dir().unwrap_or_default(),
        None => PathBuf::from(p),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_roundtrip_and_model_roles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let cfg = KartaConfig::default();
        cfg.save(&path).unwrap();
        let back = KartaConfig::load(&path).unwrap();
        assert_eq!(back.models.resolve("main"), "syn:large:text");
        assert_eq!(
            back.models.resolve("hf:zai-org/GLM-5.3"),
            "hf:zai-org/GLM-5.3"
        );
        assert_eq!(back.provider.api_key, "secret://synthetic");
    }

    #[test]
    fn loads_agents_from_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("forge");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::write(
            a.join("agent.toml"),
            "name = \"forge\"\nrole = \"builder\"\n",
        )
        .unwrap();
        std::fs::write(a.join("SOUL.md"), "You build things.").unwrap();
        let agents = load_agents(dir.path()).unwrap();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].file.model, "main");
        assert_eq!(agents[0].soul, "You build things.");
    }
}
