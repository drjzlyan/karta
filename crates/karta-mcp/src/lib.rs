//! MCP servers, the "Code Mode" way: instead of putting every MCP tool into
//! the prompt, each server becomes a TypeScript API. The model reads the API
//! of the servers it needs (`mcp_api`) and writes one script (`run_code`) that
//! chains the calls. The script runs in a sandboxed JS engine; its host calls
//! go through the guard and get secrets injected here, never in the script.
//!
//! Servers are listed in `<workspace>/mcp.toml`, outside the folder agents can
//! write to:
//!
//! ```toml
//! [servers.github]
//! url = "https://api.githubcopilot.com/mcp/"
//! auth = "secret://github"
//!
//! [servers.files]
//! command = "npx"
//! args = ["-y", "@modelcontextprotocol/server-filesystem", "."]
//! ```

pub mod api;
pub mod registry;
pub mod script;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, bail};
use async_trait::async_trait;
use karta_core::guard::{Action, Decision, Guard};
use karta_core::hooks::PromptSection;
use karta_core::secret::{SecretStore, parse_handle};
use karta_core::{Risk, Tool, ToolCtx, ToolRegistry, ToolSpec};
use karta_net::command::{Asked, Caller, Connection, within};
use karta_net::policy::Policy;
use karta_tools::Sandbox;
use rmcp::model::CallToolRequestParams;
use rmcp::service::RunningService;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{RoleClient, ServiceExt};
use secrecy::ExposeSecret;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use api::{ToolInfo, ident, typescript};
use script::{HostCall, Namespaces};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(90);
const CALL_TIMEOUT: Duration = Duration::from_secs(180);
const SCRIPT_CPU: Duration = Duration::from_secs(10);

/// When calls to a server need the owner's approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Approve {
    /// Ask unless the server marks the tool as read-only.
    #[default]
    Writes,
    Always,
    Never,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// Streamable HTTP server...
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// ...with an optional bearer token handle (`secret://name`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<String>,
    /// Or a local server started as a child process, inside the sandbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Values may be `secret://` handles.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub approve: Approve,
}

#[derive(Default, Serialize, Deserialize)]
struct McpFile {
    #[serde(default)]
    servers: BTreeMap<String, ServerConfig>,
}

pub fn load_config(path: &Path) -> anyhow::Result<BTreeMap<String, ServerConfig>> {
    match std::fs::read_to_string(path) {
        Ok(s) => {
            Ok(toml::from_str::<McpFile>(&s).with_context(|| format!("parsing {}", path.display()))?.servers)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

struct Conn {
    client: RunningService<RoleClient, ()>,
    tools: Vec<ToolInfo>,
    /// Questions about sites a local server contacts.
    asked: Asked,
    /// Its way out; it ends with the server.
    _connection: Option<Connection>,
}

/// Until Karta has a chat to ask in.
struct Nobody;

#[async_trait]
impl Guard for Nobody {
    async fn check(&self, _: &Action) -> Decision {
        Decision::Deny("there is nobody to ask here".into())
    }
}

/// One server's connection, locked separately from the others.
type Slot = Arc<Mutex<Option<Arc<Conn>>>>;

pub struct McpHub {
    config: PathBuf,
    workspace: PathBuf,
    sandbox: Arc<dyn Sandbox>,
    secrets: Arc<dyn SecretStore>,
    conns: Mutex<BTreeMap<String, Slot>>,
    /// Server → its tool names, for the prompt (filled once connected).
    known: RwLock<BTreeMap<String, Vec<String>>>,
    policy: Arc<Policy>,
    /// Asks the owner about sites. Servers outlive any one conversation, so
    /// this isn't an agent's guard.
    guard: RwLock<Arc<dyn Guard>>,
}

impl McpHub {
    pub fn new(
        config: impl Into<PathBuf>,
        workspace: impl Into<PathBuf>,
        sandbox: Arc<dyn Sandbox>,
        secrets: Arc<dyn SecretStore>,
        policy: Arc<Policy>,
    ) -> Arc<Self> {
        Arc::new(Self {
            config: config.into(),
            workspace: workspace.into(),
            sandbox,
            secrets,
            conns: Mutex::default(),
            known: RwLock::default(),
            policy,
            guard: RwLock::new(Arc::new(Nobody)),
        })
    }

    /// Who to ask when a local server contacts a new site. Set it before connecting.
    pub fn ask_through(&self, guard: Arc<dyn Guard>) {
        *self.guard.write().expect("lock") = guard;
    }

    pub fn servers(&self) -> anyhow::Result<BTreeMap<String, ServerConfig>> {
        load_config(&self.config)
    }

    /// Connect to everything once, so tool names show up in the prompt.
    pub async fn warm_up(&self) -> BTreeMap<String, anyhow::Result<usize>> {
        let servers = match self.servers() {
            Ok(s) => s,
            Err(e) => return [("mcp.toml".to_string(), Err(e))].into(),
        };
        let all = servers.keys().map(async |n| (n.clone(), self.conn(n).await.map(|c| c.tools.len())));
        let mut out = BTreeMap::new();
        for f in all {
            let (name, r) = f.await;
            if let Err(e) = &r {
                tracing::warn!(server = %name, "mcp: {e:#}");
            }
            out.insert(name, r);
        }
        out
    }

    async fn conn(&self, name: &str) -> anyhow::Result<Arc<Conn>> {
        // One lock per server: a slow server must not block the others.
        let slot = self.conns.lock().await.entry(name.to_string()).or_default().clone();
        let mut slot = slot.lock().await;
        if let Some(c) = slot.as_ref().filter(|c| !c.client.is_closed()) {
            return Ok(c.clone());
        }
        let cfg = self
            .servers()?
            .remove(name)
            .with_context(|| format!("no MCP server `{name}` in {}", self.config.display()))?;
        let caller = Caller {
            guard: self.guard.read().expect("lock").clone(),
            agent: format!("the MCP server {name}"),
            server: Some(name.into()),
            why: "An approval is only for this server. Karta can't see what is sent there.".into(),
        };
        let asked = Asked::new(self.policy.clone(), caller);
        let c = within(CONNECT_TIMEOUT, Some(&asked), self.connect(name, &cfg, &asked))
            .await
            .with_context(|| {
                format!("MCP server `{name}` did not answer within {}s", CONNECT_TIMEOUT.as_secs())
            })?
            .with_context(|| {
                let sites = asked.report().iter().map(|r| format!("; {r}")).collect::<String>();
                // Its own output isn't shown: it may hold a key.
                let hint = cfg.command.as_ref().map(|command| {
                    let line =
                        std::iter::once(command).chain(&cfg.args).cloned().collect::<Vec<_>>().join(" ");
                    format!("; if it stops at once, run `{line}` in a terminal to see why")
                });
                format!("connecting to MCP server `{name}`{sites}{}", hint.unwrap_or_default())
            })?;
        let c = Arc::new(c);
        self.known
            .write()
            .expect("lock")
            .insert(name.into(), c.tools.iter().map(|t| ident(&t.name)).collect());
        *slot = Some(c.clone());
        Ok(c)
    }

    async fn secret(&self, value: &str, server: &str) -> anyhow::Result<String> {
        match parse_handle(value) {
            Some(n) => Ok(self.secrets.resolve(n, server).await?.expose_secret().to_string()),
            None => Ok(value.to_string()),
        }
    }

    async fn connect(&self, name: &str, cfg: &ServerConfig, asked: &Asked) -> anyhow::Result<Conn> {
        let mut connection = None;
        let client = match (&cfg.url, &cfg.command) {
            (Some(url), None) => {
                let mut t = StreamableHttpClientTransportConfig::with_uri(url.as_str());
                if let Some(a) = &cfg.auth {
                    t = t.auth_header(self.secret(a, name).await?);
                }
                ().serve(StreamableHttpClientTransport::from_config(t)).await?
            }
            (None, Some(command)) => {
                let mut env = BTreeMap::new();
                for (k, v) in &cfg.env {
                    env.insert(k.clone(), self.secret(v, name).await?);
                }
                std::fs::create_dir_all(&self.workspace)?;
                let ws = self.workspace.canonicalize()?;
                let script = std::iter::once(command)
                    .chain(&cfg.args)
                    .map(|a| format!("'{}'", a.replace('\'', r"'\''")))
                    .collect::<Vec<_>>()
                    .join(" ");
                let (sandbox, script) = (self.sandbox.as_ref(), format!("exec {script}"));
                let job = karta_tools::sandbox::prepare(sandbox, &script, &ws, &ws, &env, Some(asked), None)
                    .await?;
                connection = job.connection;
                let (transport, _) =
                    TokioChildProcess::builder(job.command).stderr(std::process::Stdio::null()).spawn()?;
                ().serve(transport).await?
            }
            _ => bail!("set exactly one of `url` or `command`"),
        };
        let tools = client
            .list_all_tools()
            .await?
            .into_iter()
            .map(|t| ToolInfo {
                name: t.name.to_string(),
                description: t.description.as_deref().unwrap_or_default().to_string(),
                input: (*t.input_schema).clone(),
                output: t.output_schema.as_deref().cloned(),
                read_only: t.annotations.as_ref().and_then(|a| a.read_only_hint).unwrap_or(false),
            })
            .collect();
        Ok(Conn { client, tools, asked: asked.clone(), _connection: connection })
    }

    pub async fn api(&self, name: &str) -> anyhow::Result<String> {
        Ok(typescript(name, &self.conn(name).await?.tools))
    }

    async fn call(&self, ctx: &ToolCtx, server: &str, tool: &str, args: Value) -> anyhow::Result<Value> {
        let approve = self.servers()?.get(server).map(|c| c.approve).unwrap_or(Approve::Always);
        let conn = self.conn(server).await?;
        let info = conn.tools.iter().find(|t| t.name == tool).with_context(|| format!("no tool `{tool}`"))?;
        let risk = match approve {
            Approve::Never => Risk::Low,
            Approve::Writes if info.read_only => Risk::Low,
            _ => Risk::High,
        };
        let pretty = serde_json::to_string_pretty(&args).unwrap_or_default();
        ctx.authorize(&format!("{server}.{tool}"), pretty, risk).await?;
        let mut req = CallToolRequestParams::new(tool.to_string());
        if let Value::Object(m) = args {
            req = req.with_arguments(m);
        }
        let r = within(CALL_TIMEOUT, Some(&conn.asked), conn.client.call_tool(req)).await;
        conn.asked.report().into_iter().for_each(|line| ctx.note(format!("{server}: {line}")));
        let r = r.with_context(|| format!("{server}.{tool} timed out"))??;
        simplify(serde_json::to_value(r)?)
    }

    /// Add or change a server. The next use connects again.
    pub async fn put_server(&self, name: &str, cfg: ServerConfig) -> anyhow::Result<()> {
        if ident(name) != name {
            bail!("`{name}`: use letters, digits and _ only");
        }
        if cfg.url.is_some() == cfg.command.is_some() {
            bail!("give either a URL or a command");
        }
        if cfg.auth.as_deref().is_some_and(|a| parse_handle(a).is_none()) {
            bail!("the key must be a handle like secret://name");
        }
        let mut servers = self.servers()?;
        servers.insert(name.into(), cfg);
        self.write(servers)?;
        self.disconnect(name).await;
        Ok(())
    }

    pub async fn remove_server(&self, name: &str) -> anyhow::Result<()> {
        let mut servers = self.servers()?;
        servers.remove(name).with_context(|| format!("no MCP server `{name}`"))?;
        self.write(servers)?;
        self.disconnect(name).await;
        Ok(())
    }

    /// Connect now and list the tools: name, description, read-only.
    pub async fn tools(&self, name: &str) -> anyhow::Result<Vec<(String, String, bool)>> {
        let c = self.conn(name).await?;
        Ok(c.tools.iter().map(|t| (t.name.clone(), t.description.clone(), t.read_only)).collect())
    }

    fn write(&self, servers: BTreeMap<String, ServerConfig>) -> anyhow::Result<()> {
        let tmp = self.config.with_extension("tmp");
        std::fs::write(&tmp, toml::to_string_pretty(&McpFile { servers })?)?;
        std::fs::rename(tmp, &self.config)?;
        Ok(())
    }

    async fn disconnect(&self, name: &str) {
        self.conns.lock().await.remove(name);
        self.known.write().expect("lock").remove(name);
    }

    /// Add a server to `mcp.toml` and connect to it; undone if it can't connect.
    pub async fn add_server(&self, name: &str, cfg: ServerConfig) -> anyhow::Result<String> {
        if ident(name) != name {
            bail!("`{name}`: use letters, digits and _ only");
        }
        let old = std::fs::read_to_string(&self.config).ok();
        let mut servers = self.servers()?;
        if servers.insert(name.into(), cfg).is_some() {
            bail!("there is already a server called `{name}`");
        }
        self.write(servers)?;
        match self.api(name).await {
            Ok(api) => Ok(api),
            Err(e) => {
                match old {
                    Some(o) => std::fs::write(&self.config, o)?,
                    None => std::fs::remove_file(&self.config)?,
                }
                Err(e)
            }
        }
    }
}

/// MCP result → what a script wants to see: the structured value if there is
/// one, else the text (parsed when it is JSON).
fn simplify(r: Value) -> anyhow::Result<Value> {
    let text = r["content"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| match c["type"].as_str() {
            Some("text") => c["text"].as_str().unwrap_or_default().to_string(),
            Some("resource") => c["resource"]["text"].as_str().unwrap_or("[binary resource]").to_string(),
            Some(other) => format!("[{other} content]"),
            None => String::new(),
        })
        .collect::<Vec<_>>()
        .join("\n");
    if r["isError"].as_bool() == Some(true) {
        bail!("{}", if text.is_empty() { "the tool reported an error".into() } else { text });
    }
    if let Some(s) = r.get("structuredContent").filter(|s| !s.is_null()) {
        return Ok(s.clone());
    }
    Ok(serde_json::from_str(&text).unwrap_or(Value::String(text)))
}

impl PromptSection for McpHub {
    fn section(&self, _agent: &str) -> String {
        let Ok(servers) = self.servers() else { return String::new() };
        if servers.is_empty() {
            return String::new();
        }
        let known = self.known.read().expect("lock");
        let mut s = String::from(
            "MCP servers (read the types with mcp_api, then call them from one script with run_code):\n",
        );
        for name in servers.keys() {
            let tools = known.get(name).map_or("not connected yet".into(), |t| {
                let more = if t.len() > 30 { format!(", … ({} in total)", t.len()) } else { String::new() };
                t.iter().take(30).cloned().collect::<Vec<_>>().join(", ") + &more
            });
            s.push_str(&format!("- {}: {tools}\n", ident(name)));
        }
        s
    }
}

pub struct McpApi(pub Arc<McpHub>);

#[async_trait]
impl Tool for McpApi {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "mcp_api".into(),
            description: "Get the TypeScript API of a connected MCP server, to use in run_code.".into(),
            parameters: json!({"type": "object", "properties": {"server": {"type": "string"}}, "required": ["server"]}),
        }
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        self.0.api(args["server"].as_str().context("missing `server`")?).await
    }
}

pub struct RunCode(pub Arc<McpHub>);

struct Bridge {
    hub: Arc<McpHub>,
    ctx: ToolCtx,
}

#[async_trait]
impl HostCall for Bridge {
    async fn call(&self, server: &str, tool: &str, args: Value) -> anyhow::Result<Value> {
        self.hub.call(&self.ctx, server, tool, args).await
    }
}

#[async_trait]
impl Tool for RunCode {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "run_code".into(),
            description: "Run JavaScript (not TypeScript) in a sandbox with the MCP servers as global objects, e.g. \
                          `const r = await github.search_issues({q: 'bug'}); return r.items.map(i => i.title)`. Top-level await \
                          works; chain, filter and loop over calls in one script and `return` only what you need. console.log is \
                          captured. No network, files or timers. Also good for exact calculations."
                .into(),
            parameters: json!({"type": "object", "properties": {"code": {"type": "string"}}, "required": ["code"]}),
        }
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let code = args["code"].as_str().context("missing `code`")?;
        let mut ns: Namespaces = Vec::new();
        for name in self.0.servers()?.keys() {
            // Only connect to servers the script mentions.
            if code.contains(&ident(name)) {
                let conn = self.0.conn(name).await?;
                ns.push((
                    ident(name),
                    name.clone(),
                    conn.tools.iter().map(|t| (ident(&t.name), t.name.clone())).collect(),
                ));
            }
        }
        let bridge = Arc::new(Bridge { hub: self.0.clone(), ctx: ctx.clone() });
        let o = script::run(code.to_string(), ns, bridge, SCRIPT_CPU).await?;
        let result = match &o.result {
            Value::String(s) => s.clone(),
            v => v.to_string(),
        };
        Ok(if o.logs.is_empty() {
            result
        } else {
            format!("Output:\n{}\nReturned: {result}", o.logs.trim_end())
        })
    }
}

pub struct AddMcpServer(pub Arc<McpHub>);

#[async_trait]
impl Tool for AddMcpServer {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "add_mcp_server".into(),
            description: "Connect a new MCP server for good (the owner approves it). Give `url` for a remote server, or `command` + \
                          `args` for a local one. If it needs a key, first get it with request_secret using the server's name as \
                          scope, then pass the handle in `auth` (bearer token) or `env`."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "letters, digits, _"},
                    "url": {"type": "string"},
                    "auth": {"type": "string", "description": "secret://name"},
                    "command": {"type": "string"},
                    "args": {"type": "array", "items": {"type": "string"}},
                    "env": {"type": "object", "additionalProperties": {"type": "string"}}
                },
                "required": ["name"]
            }),
        }
    }

    async fn call(&self, ctx: &ToolCtx, mut args: Value) -> anyhow::Result<String> {
        let name = args["name"].as_str().context("missing `name`")?.to_string();
        let obj = args.as_object_mut().context("arguments must be an object")?;
        obj.remove("name");
        // Whether calls need approval is the owner's decision, not the model's.
        obj.remove("approve");
        obj.retain(|_, v| !v.is_null() && v.as_str() != Some(""));
        let cfg: ServerConfig = serde_json::from_value(args).context("bad server settings")?;
        if cfg.auth.as_deref().is_some_and(|a| parse_handle(a).is_none()) {
            bail!("`auth` must be a secret:// handle");
        }
        let what = format!("add MCP server `{name}`:\n{}", toml::to_string_pretty(&cfg)?);
        ctx.authorize("add_mcp_server", what, Risk::High).await?;
        Ok(format!("connected.\n{}", self.0.add_server(&name, cfg).await?))
    }
}

pub fn register(reg: &mut ToolRegistry, hub: Arc<McpHub>) {
    reg.register(Arc::new(McpApi(hub.clone())));
    reg.register(Arc::new(RunCode(hub.clone())));
    reg.register(Arc::new(registry::FindMcpServers(Default::default())));
    reg.register(Arc::new(AddMcpServer(hub)));
}
