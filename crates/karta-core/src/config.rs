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
        let home =
            std::env::var_os("KARTA_HOME").map(PathBuf::from).unwrap_or_else(|| home_dir().join(".karta"));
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
    /// Sites agents may contact. Outside the workspace, so they can't change it.
    pub fn sites_file(&self) -> PathBuf {
        self.home.join("sites.toml")
    }
    pub fn state_dir(&self) -> PathBuf {
        self.home.join("state")
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkConfig {
    #[serde(default)]
    pub commands: Commands,
}

/// What agents' shell commands, previews and local MCP servers can reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Commands {
    /// Approved sites only.
    #[default]
    Approved,
    /// Every site, and this machine's own services. For when something can't
    /// work through a proxy.
    Open,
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

/// The `embedding` model that ships with Karta, for providers without one.
pub const BUILT_IN_EMBEDDING: &str = "built-in";

/// Named model roles → model ids. Agents refer to roles ("main") or to a raw id.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelsConfig {
    #[serde(flatten)]
    pub roles: BTreeMap<String, String>,
    /// For each role, who steps in if its model doesn't answer, in this order.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub backup: BTreeMap<String, Vec<String>>,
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
        Self { roles, backup: BTreeMap::new() }
    }
}

impl ModelsConfig {
    /// Resolve a role name to a model id; anything not a role is used as-is.
    pub fn resolve(&self, role_or_id: &str) -> String {
        self.roles.get(role_or_id).cloned().unwrap_or_else(|| role_or_id.to_string())
    }

    /// The models of a role, in the order they are tried: its own, then the
    /// owner's list.
    pub fn list(&self, role: &str) -> Vec<String> {
        let first = self.resolve(role);
        let backup = match (self.backup.get(role), first.strip_prefix("infinite:")) {
            (Some(own), _) => own.iter().map(|m| self.resolve(m)).collect(),
            (None, _) if role != "background" => vec![],
            // The owner never chose for the nightly work. Not every Synthetic plan
            // has the `infinite:` models, but all have the same ones without it.
            // (A model id has its own prefix.)
            (None, Some(id)) if id.starts_with("hf:") => vec![id.to_string()],
            (None, Some(alias)) => vec![format!("syn:{alias}")],
            (None, None) => vec![self.resolve("small")],
        };
        let mut all = vec![first];
        for m in backup {
            if !all.contains(&m) {
                all.push(m);
            }
        }
        all
    }
}

/// The gateway serves previews, generated files and the key-entry page. It
/// listens on localhost only; `tailscale serve` publishes it on the tailnet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayConfig {
    /// Local address the gateway binds (never a public interface).
    #[serde(default = "default_listen")]
    pub listen: String,
    /// Tailnet HTTPS port that `tailscale serve` maps to `listen`.
    #[serde(default = "default_public_port")]
    pub public_port: u16,
    /// MagicDNS name of this machine (set by `karta onboard`).
    #[serde(default)]
    pub public_host: Option<String>,
    /// Tailscale logins allowed to use the gateway (`user@example.com`).
    #[serde(default)]
    pub allowed_logins: Vec<String>,
    /// Require the `Tailscale-User-Login` header. Only disable for local dev.
    #[serde(default = "default_true")]
    pub require_tailscale_identity: bool,
}

fn default_listen() -> String {
    "127.0.0.1:18080".into()
}
fn default_public_port() -> u16 {
    8080
}
fn default_true() -> bool {
    true
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            listen: default_listen(),
            public_port: default_public_port(),
            public_host: None,
            allowed_logins: Vec::new(),
            require_tailscale_identity: true,
        }
    }
}

impl GatewayConfig {
    /// Base URL people open: the tailnet URL once onboarded, else the local one.
    pub fn public_base(&self) -> String {
        match &self.public_host {
            Some(h) if !h.is_empty() => format!("https://{h}:{}", self.public_port),
            _ => format!("http://{}", self.listen),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramConfig {
    /// Telegram user ids allowed to talk to the bots. Filled by pairing.
    #[serde(default)]
    pub owners: Vec<u64>,
    #[serde(default = "default_approval_timeout")]
    pub approval_timeout_secs: u64,
    /// A self-hosted Bot API server instead of api.telegram.org.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_url: Option<String>,
    /// The team's group chat, so `karta onboard group` can add agents to it later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<i64>,
    /// Also show handoffs in the group when the work started in a private chat.
    /// Off, because everyone in the group could read them.
    #[serde(default)]
    pub show_private_handoffs: bool,
}

impl Default for TelegramConfig {
    fn default() -> Self {
        Self {
            owners: Vec::new(),
            approval_timeout_secs: default_approval_timeout(),
            api_url: None,
            group: None,
            show_private_handoffs: false,
        }
    }
}

fn default_approval_timeout() -> u64 {
    600
}

/// What Karta does on its own.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AutomationConfig {
    /// Local time (HH:MM) of the nightly memory consolidation; empty = off.
    pub sleep_at: String,
    /// Every this many minutes, agents with a `HEARTBEAT.md` go through it.
    /// 0 = off (each run uses model calls).
    pub heartbeat_minutes: u64,
    /// How often to run the doctor checks and report new problems; 0 = off.
    pub doctor_hours: u64,
}

impl Default for AutomationConfig {
    fn default() -> Self {
        Self { sleep_at: "03:30".into(), heartbeat_minutes: 0, doctor_hours: 6 }
    }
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
    #[serde(default)]
    pub gateway: GatewayConfig,
    #[serde(default)]
    pub automation: AutomationConfig,
    #[serde(default)]
    pub network: NetworkConfig,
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
            gateway: GatewayConfig::default(),
            automation: AutomationConfig::default(),
            network: NetworkConfig::default(),
        }
    }
}

impl KartaConfig {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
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
    /// Also give it web search, files, the command line, and finding and using
    /// skills and MCP servers. Off = only what `tools` lists.
    #[serde(default = "default_true")]
    pub basic_tools: bool,
    /// Secret handle of this member's Telegram bot token.
    #[serde(default)]
    pub telegram_bot: Option<String>,
    #[serde(default = "default_max_steps")]
    pub max_steps: usize,
    /// Teammates this agent may hand work to with the `delegate` tool.
    #[serde(default)]
    pub delegates_to: Vec<String>,
    /// Only these skills are shown to the agent (empty = all).
    #[serde(default)]
    pub skills: Vec<String>,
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

impl AgentDef {
    /// Persist a changed `agent.toml`.
    pub fn save(&self) -> anyhow::Result<()> {
        std::fs::write(self.dir.join("agent.toml"), toml::to_string_pretty(&self.file)?)?;
        Ok(())
    }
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

/// The user's home. Under `sudo` this is the invoking user's home, not root's,
/// so `sudo karta ...` works on the same config and vault.
pub fn home_dir() -> PathBuf {
    if let Ok(user) = std::env::var("SUDO_USER")
        && user != "root"
        && let Ok(passwd) = std::fs::read_to_string("/etc/passwd")
        && let Some(home) = passwd_home(&passwd, &user)
    {
        return home;
    }
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

fn passwd_home(passwd: &str, user: &str) -> Option<PathBuf> {
    passwd.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.len() >= 6 && f[0] == user).then(|| PathBuf::from(f[5]))
    })
}

pub fn expand_tilde(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => home_dir().join(rest),
        None if p == "~" => home_dir(),
        None => PathBuf::from(p),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_role_has_the_owners_list() {
        let of = |text: &str| toml::from_str::<ModelsConfig>(text).unwrap();
        // Nothing chosen: only the nightly work has a second model.
        let new = ModelsConfig::default();
        assert_eq!(new.list("background"), ["infinite:small:vision", "syn:small:vision"]);
        assert_eq!(new.list("main"), ["syn:large:text"]);
        assert_eq!(of("background = \"infinite:hf:a/b\"").list("background"), ["infinite:hf:a/b", "hf:a/b"]);
        assert_eq!(of("background = \"a\"\nsmall = \"s\"").list("background"), ["a", "s"]);
        assert_eq!(
            of("background = \"s\"\nsmall = \"s\"").list("background"),
            ["s"],
            "not the same one twice"
        );

        let own = of("main = \"m\"\nsmall = \"s\"\nbackground = \"infinite:a\"\nembedding = \"e\"\n\
             [backup]\nmain = [\"b\", \"m\", \"small\"]\nbackground = []\nembedding = [\"built-in\"]");
        let saved = of(&toml::to_string(&own).unwrap());
        for m in [&own, &saved] {
            assert_eq!(m.list("main"), ["m", "b", "s"], "in this order");
            assert_eq!(m.list("background"), ["infinite:a"], "nobody is a choice, too");
            assert_eq!(m.list("embedding"), ["e", "built-in"]);
            assert!(!m.roles.contains_key("backup"));
        }
        let all: KartaConfig =
            toml::from_str(&toml::to_string(&KartaConfig { models: own, ..Default::default() }).unwrap())
                .unwrap();
        assert_eq!(all.models.list("main"), ["m", "b", "s"]);
    }

    #[test]
    fn config_roundtrip_and_model_roles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let cfg = KartaConfig::default();
        cfg.save(&path).unwrap();
        let back = KartaConfig::load(&path).unwrap();
        assert_eq!(back.models.resolve("main"), "syn:large:text");
        assert_eq!(back.models.resolve("hf:zai-org/GLM-5.3"), "hf:zai-org/GLM-5.3");
        assert_eq!(back.provider.api_key, "secret://synthetic");
    }

    /// New agents get more, but those without a number keep what they had.
    #[test]
    fn a_file_without_a_step_limit_means_24() {
        assert_eq!(toml::from_str::<AgentFile>("name = \"a\"").unwrap().max_steps, 24);
    }

    #[test]
    fn finds_sudo_users_home() {
        let p = "root:x:0:0:root:/root:/bin/bash\nkim:x:1000:1000:Kim,,,:/home/kim:/bin/bash\n";
        assert_eq!(passwd_home(p, "kim"), Some(PathBuf::from("/home/kim")));
        assert_eq!(passwd_home(p, "nobody"), None);
    }

    #[test]
    fn loads_agents_from_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("forge");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::write(a.join("agent.toml"), "name = \"forge\"\nrole = \"builder\"\n").unwrap();
        std::fs::write(a.join("SOUL.md"), "You build things.").unwrap();
        let agents = load_agents(dir.path()).unwrap();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].file.model, "main");
        assert_eq!(agents[0].soul, "You build things.");
    }
}
