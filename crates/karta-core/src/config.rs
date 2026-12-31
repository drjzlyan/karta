//! On-disk configuration.
//!
//! ```text
//! $KARTA_HOME (default ~/.karta)/
//!   config.toml        global settings (provider, models, telegram owners)
//!   vault.enc          encrypted secrets
//!   vault.key          vault key in dev; on Ubuntu it comes from systemd-creds
//! <workspace> (default $KARTA_HOME; ~/karta-workspace in older installs)/
//!   agents/<name>/agent.toml + SOUL.md
//!   projects/          where agents do their work, the only folder they can write to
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

/// The roles an owner chooses models for. Memory search needs a model of its own
/// kind; the others can share one.
pub const CHAT_ROLES: [&str; 4] = ["main", "small", "vision", "background"];
pub const MODEL_ROLES: [&str; 5] = ["main", "small", "vision", "background", "embedding"];

/// Named model roles → model ids. Agents refer to roles ("main") or to a raw id.
/// Empty until the owner chooses: Karta never picks a model by itself.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelsConfig {
    #[serde(flatten)]
    pub roles: BTreeMap<String, String>,
    /// For each role, who steps in if its model doesn't answer, in this order.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub backup: BTreeMap<String, Vec<String>>,
}

impl ModelsConfig {
    /// Resolve a role name to a model id; anything not a role is used as-is.
    pub fn resolve(&self, role_or_id: &str) -> String {
        self.roles.get(role_or_id).cloned().unwrap_or_else(|| role_or_id.to_string())
    }

    /// The owner's models for a role, in the order they are tried. Empty if
    /// they haven't chosen.
    pub fn list(&self, role: &str) -> Vec<String> {
        if !self.chosen(role) && MODEL_ROLES.contains(&role) {
            return vec![];
        }
        let mut all = vec![self.resolve(role)];
        for m in self.backup.get(role).into_iter().flatten().map(|m| self.resolve(m)) {
            if !all.contains(&m) {
                all.push(m);
            }
        }
        all
    }

    /// Use these for a role, the first one first.
    pub fn choose(&mut self, role: &str, list: &[String]) {
        let Some((first, others)) = list.split_first() else { return };
        self.roles.insert(role.into(), first.clone());
        self.backup.insert(role.into(), others.to_vec());
    }

    fn chosen(&self, role: &str) -> bool {
        self.roles.get(role).is_some_and(|m| !m.trim().is_empty())
    }

    /// Roles the owner still has to choose a model for.
    pub fn missing(&self) -> Vec<&'static str> {
        MODEL_ROLES.into_iter().filter(|r| !self.chosen(r)).collect()
    }

    /// Agents need a model for every task: one list for all, or one for each.
    /// Without one for memory search, words have to do.
    pub fn ready(&self) -> anyhow::Result<()> {
        let open: Vec<&str> = CHAT_ROLES.into_iter().filter(|r| !self.chosen(r)).collect();
        anyhow::ensure!(
            open.is_empty(),
            "no model is chosen for `{}`; run `karta onboard models`",
            open.join("`, `")
        );
        Ok(())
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
    /// `public_host`, unless it is missing or empty.
    pub fn tailnet_host(&self) -> Option<&str> {
        self.public_host.as_deref().filter(|h| !h.is_empty())
    }

    /// Where the owner can open Karta's pages. None: nowhere yet, because
    /// Tailscale isn't set up.
    pub fn owner_base(&self) -> Option<String> {
        (self.tailnet_host().is_some() || !self.require_tailscale_identity).then(|| self.public_base())
    }

    /// Base URL people open: the tailnet URL once onboarded, else the local one.
    pub fn public_base(&self) -> String {
        match self.tailnet_host() {
            Some(h) => format!("https://{h}:{}", self.public_port),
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
    /// Local time (HH:MM) of the nightly memory consolidation; empty = nothing
    /// is learned from chats, by day either.
    pub sleep_at: String,
    /// Learn from a chat once it was quiet for this many minutes; 0 = only at
    /// night (each time uses model calls).
    pub learn_after_minutes: u64,
    /// Every this many minutes, agents with a `HEARTBEAT.md` go through it.
    /// 0 = off (each run uses model calls).
    pub heartbeat_minutes: u64,
    /// How often to run the doctor checks and report new problems; 0 = off.
    pub doctor_hours: u64,
}

impl Default for AutomationConfig {
    fn default() -> Self {
        Self { sleep_at: "03:30".into(), learn_after_minutes: 15, heartbeat_minutes: 0, doctor_hours: 6 }
    }
}

impl AutomationConfig {
    /// How long a chat is quiet before Karta learns from it. `None`: not by day.
    pub fn learn_after(&self) -> Option<std::time::Duration> {
        let on = self.learn_after_minutes > 0 && !self.sleep_at.is_empty();
        on.then(|| std::time::Duration::from_secs(self.learn_after_minutes.saturating_mul(60)))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KartaConfig {
    /// Filled in by [`KartaConfig::load`] if the file doesn't name it.
    #[serde(default)]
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

/// The workspace folder of installs from before everything was in one folder.
pub const OLD_WORKSPACE: &str = "~/karta-workspace";

/// `path` as the owner would write it: with `~/` if it is in `user_home`.
fn as_written(path: &Path, user_home: &Path) -> String {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    match path.strip_prefix(user_home) {
        Ok(rest) if rest != Path::new("") => format!("~/{}", rest.display()),
        _ => path.display().to_string(),
    }
}

/// The workspace of an install in `home` whose config.toml doesn't name it.
fn missing_workspace(home: &Path, user_home: &Path) -> String {
    let old = OLD_WORKSPACE.trim_start_matches("~/");
    if user_home.join(old).is_dir() { OLD_WORKSPACE.into() } else { as_written(home, user_home) }
}

impl Default for KartaConfig {
    fn default() -> Self {
        Self {
            workspace: "~/.karta".into(),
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
    /// The settings of a new install in `home`: everything is in that folder.
    pub fn new(home: &Path) -> Self {
        Self { workspace: as_written(home, &home_dir()), ..Default::default() }
    }

    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut cfg: Self = toml::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;
        if cfg.workspace.trim().is_empty() {
            cfg.workspace = missing_workspace(path.parent().unwrap_or(Path::new(".")), &home_dir());
        }
        Ok(cfg)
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
    fn pages_need_a_tailnet_name() {
        let on =
            |host: Option<&str>| GatewayConfig { public_host: host.map(String::from), ..Default::default() };
        assert_eq!(on(None).owner_base(), None);
        assert_eq!(on(Some("")).owner_base(), None);
        let base = on(Some("box.tail1.ts.net")).owner_base();
        assert_eq!(base.as_deref(), Some("https://box.tail1.ts.net:8080"));
        // Local development: the local address works.
        let dev = GatewayConfig { require_tailscale_identity: false, ..on(None) };
        assert_eq!(dev.owner_base().as_deref(), Some("http://127.0.0.1:18080"));
    }

    #[test]
    fn every_role_has_the_owners_list() {
        let of = |text: &str| toml::from_str::<ModelsConfig>(text).unwrap();
        // Only what the owner chose, also for the nightly work.
        assert_eq!(of("background = \"infinite:a\"\nsmall = \"s\"").list("background"), ["infinite:a"]);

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
    fn learning_by_day_can_be_turned_off() {
        let of = |text: &str| toml::from_str::<KartaConfig>(text).unwrap().automation.learn_after();
        let quarter = Some(std::time::Duration::from_secs(900));
        assert_eq!(of(""), quarter);
        assert_eq!(of("[automation]\nsleep_at = \"04:00\"\n"), quarter, "from before there was this");
        assert_eq!(of("[automation]\nlearn_after_minutes = 0\n"), None);
        assert_eq!(of("[automation]\nsleep_at = \"\"\n"), None, "the owner turned learning off");
    }

    #[test]
    fn a_new_install_is_one_folder() {
        assert_eq!(KartaConfig::new(Path::new("/srv/k")).workspace, "/srv/k");
        let user = Path::new("/home/kim");
        assert_eq!(as_written(Path::new("/home/kim/.karta"), user), "~/.karta");
        assert_eq!(as_written(user, user), "/home/kim");
        assert_eq!(as_written(Path::new("/home/kimono/k"), user), "/home/kimono/k");
    }

    #[test]
    fn an_old_install_stays_where_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let (user, home) = (dir.path(), dir.path().join(".karta"));
        assert_eq!(missing_workspace(&home, user), "~/.karta");
        std::fs::create_dir(user.join("karta-workspace")).unwrap();
        assert_eq!(missing_workspace(&home, user), "~/karta-workspace");
        // A file that names the folder is right, whatever else exists.
        let file = dir.path().join("config.toml");
        std::fs::write(&file, "workspace = \"/srv/agents\"\n").unwrap();
        assert_eq!(KartaConfig::load(&file).unwrap().workspace, "/srv/agents");
        std::fs::write(&file, "").unwrap();
        assert!(!KartaConfig::load(&file).unwrap().workspace.is_empty());
    }

    #[test]
    fn config_roundtrip_and_model_roles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let cfg = KartaConfig::default();
        cfg.save(&path).unwrap();
        let back = KartaConfig::load(&path).unwrap();
        assert_eq!(back.models.missing(), MODEL_ROLES, "nothing is chosen for the owner");
        assert!(MODEL_ROLES.iter().all(|r| back.models.list(r).is_empty()));
        let mut models = back.models.clone();
        for (i, role) in CHAT_ROLES.into_iter().enumerate() {
            let why = models.ready().unwrap_err().to_string();
            assert!(why.contains(&format!("`{role}`")) && why.contains("karta onboard models"), "{why}");
            assert_eq!(why.matches('`').count(), 2 * (4 - i) + 2, "only what is missing: {why}");
            models.choose(role, &["m".into()]);
        }
        models.ready().unwrap();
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
