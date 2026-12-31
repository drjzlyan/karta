//! The tailnet gateway.
//!
//! It listens on localhost only (`127.0.0.1:18080` by default) and
//! `tailscale serve` publishes it on the tailnet (`https://<box>.ts.net:8080`).
//!
//! # Who is trusted
//! `tailscale serve` adds `Tailscale-User-Login` to requests coming from the
//! tailnet and strips forged copies. But commands the agent runs share the
//! machine's network, so they could reach the local port directly and set that
//! header themselves. So:
//! - Read-only pages (previews, files, diffs, dashboard) need an allowlisted
//!   login.
//! - Anything that changes state (saving a key, linking a device) also needs a
//!   one-time token. Tokens are only ever sent to the owner over Telegram, never
//!   to the model, tool output, the workspace or the logs, and are used up on POST.

pub mod preview;
mod proxy;
pub mod screenshot;
pub mod tools;
pub mod web;

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use karta_core::config::GatewayConfig;
use karta_core::secret::SecretStore;
use karta_net::policy::Policy;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, oneshot};

pub use preview::PreviewManager;

/// How long a key-entry or link token stays valid.
pub const TOKEN_TTL: Duration = Duration::from_secs(10 * 60);

/// A pending `request_secret`.
pub struct SecretRequest {
    pub name: String,
    pub scopes: Vec<String>,
    pub reason: String,
    pub agent: String,
    pub expires: Instant,
    pub done: Option<oneshot::Sender<Vec<String>>>,
}

/// Something the gateway serves read-only.
#[derive(Debug, Clone)]
pub enum Artifact {
    /// A file or a directory inside the workspace.
    Path { path: PathBuf, title: String },
    /// A pre-rendered HTML page (e.g. a diff).
    Html { html: String, title: String },
}

#[derive(Serialize, Deserialize, Default)]
struct LoginsFile {
    logins: BTreeSet<String>,
}

pub struct Gateway {
    pub cfg: GatewayConfig,
    pub vault: Arc<dyn SecretStore>,
    pub previews: PreviewManager,
    pub policy: Arc<Policy>,
    state_dir: PathBuf,
    logins: Mutex<BTreeSet<String>>,
    secret_requests: Mutex<HashMap<String, SecretRequest>>,
    /// Commands for adding a key that the owner was sent, and when.
    told: Mutex<HashMap<String, Instant>>,
    link_tokens: Mutex<HashMap<String, Instant>>,
    artifacts: Mutex<HashMap<String, Artifact>>,
    /// How each preview was made, so it can be refreshed.
    made: Mutex<HashMap<String, serde_json::Value>>,
    /// Tailscale login → the preview it sees at `/`.
    open_previews: Mutex<HashMap<String, String>>,
}

pub fn new_token() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

pub fn short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..10].to_string()
}

impl Gateway {
    pub fn new(
        cfg: GatewayConfig,
        vault: Arc<dyn SecretStore>,
        previews: PreviewManager,
        state_dir: impl Into<PathBuf>,
        policy: Arc<Policy>,
    ) -> Arc<Self> {
        let state_dir = state_dir.into();
        let mut logins: BTreeSet<String> = cfg.allowed_logins.iter().cloned().collect();
        if let Some(f) = std::fs::read_to_string(state_dir.join("logins.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<LoginsFile>(&s).ok())
        {
            logins.extend(f.logins);
        }
        Arc::new(Self {
            cfg,
            vault,
            previews,
            policy,
            state_dir,
            logins: Mutex::new(logins),
            secret_requests: Mutex::new(HashMap::new()),
            told: Mutex::new(HashMap::new()),
            link_tokens: Mutex::new(HashMap::new()),
            artifacts: Mutex::new(HashMap::new()),
            made: Mutex::new(HashMap::new()),
            open_previews: Mutex::new(HashMap::new()),
        })
    }

    /// Is Karta's own tailnet login list still empty (nobody linked yet)?
    pub async fn unlinked(&self) -> bool {
        self.cfg.require_tailscale_identity && self.logins.lock().await.is_empty()
    }

    pub fn base_url(&self) -> String {
        self.cfg.public_base()
    }

    pub async fn login_allowed(&self, login: &str) -> bool {
        self.logins.lock().await.contains(login)
    }

    pub async fn logins(&self) -> Vec<String> {
        self.logins.lock().await.iter().cloned().collect()
    }

    async fn add_login(&self, login: &str) -> anyhow::Result<()> {
        let mut l = self.logins.lock().await;
        l.insert(login.to_string());
        std::fs::create_dir_all(&self.state_dir)?;
        std::fs::write(
            self.state_dir.join("logins.json"),
            serde_json::to_string_pretty(&LoginsFile { logins: l.clone() })?,
        )?;
        Ok(())
    }

    /// Start a key request. Returns the one-time URL (for the owner only) and a
    /// receiver that fires with the saved scopes when the owner submits.
    pub async fn open_secret_request(
        &self,
        name: &str,
        scopes: Vec<String>,
        reason: &str,
        agent: &str,
    ) -> (String, oneshot::Receiver<Vec<String>>) {
        let token = new_token();
        let (tx, rx) = oneshot::channel();
        let mut reqs = self.secret_requests.lock().await;
        reqs.retain(|_, r| r.expires > Instant::now());
        reqs.insert(
            token.clone(),
            SecretRequest {
                name: name.into(),
                scopes,
                reason: reason.into(),
                agent: agent.into(),
                expires: Instant::now() + TOKEN_TTL,
                done: Some(tx),
            },
        );
        (format!("{}/vault/new/{token}", self.base_url()), rx)
    }

    /// Names (never tokens) of keys currently being asked for.
    pub async fn pending_secret_names(&self) -> Vec<(String, String)> {
        let now = Instant::now();
        self.secret_requests
            .lock()
            .await
            .values()
            .filter(|r| r.expires > now)
            .map(|r| (r.name.clone(), r.agent.clone()))
            .collect()
    }

    /// A one-time link that records the visitor's Tailscale login as allowed.
    pub async fn open_link_token(&self) -> String {
        let token = new_token();
        let mut l = self.link_tokens.lock().await;
        l.retain(|_, exp| *exp > Instant::now());
        l.insert(token.clone(), Instant::now() + TOKEN_TTL);
        format!("{}/link/{token}", self.base_url())
    }

    pub async fn add_artifact(&self, a: Artifact) -> String {
        let id = short_id();
        self.put_artifact(&id, a).await;
        id
    }

    /// Serve `a` at an address that may already be in use, in place of what
    /// was there.
    pub async fn put_artifact(&self, id: &str, a: Artifact) {
        self.artifacts.lock().await.insert(id.into(), a);
    }

    pub async fn artifact(&self, id: &str) -> Option<Artifact> {
        self.artifacts.lock().await.get(id).cloned()
    }

    pub async fn artifacts(&self) -> Vec<(String, String)> {
        self.artifacts
            .lock()
            .await
            .iter()
            .map(|(id, a)| {
                let title = match a {
                    Artifact::Path { title, .. } | Artifact::Html { title, .. } => title.clone(),
                };
                (id.clone(), title)
            })
            .collect()
    }
}

/// Bind the local listener and serve until the process stops.
pub async fn serve(gw: Arc<Gateway>) -> anyhow::Result<()> {
    serve_with(gw, axum::Router::new()).await
}

/// Like [`serve`], with more pages next to the gateway's own.
pub async fn serve_with(gw: Arc<Gateway>, more: axum::Router) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(&gw.cfg.listen).await?;
    let addr = listener.local_addr()?;
    if !addr.ip().is_loopback() {
        anyhow::bail!("gateway.listen must be a loopback address, got {addr}");
    }
    tracing::info!(%addr, public = %gw.base_url(), "gateway listening");
    axum::serve(listener, web::router(gw).merge(more)).await?;
    Ok(())
}
