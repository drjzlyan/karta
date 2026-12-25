//! Tools the model can call.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::guard::{Action, Decision, Guard, Risk};
use crate::llm::ToolSpec;
use crate::notify::{Notifier, Origin};
use crate::secret::SecretStore;

/// Everything a tool may use while running. Tools never get raw access to the
/// provider or the channel: side effects go through `guard`, secrets through
/// `secrets` (scope-checked).
#[derive(Clone)]
pub struct ToolCtx {
    pub agent: String,
    /// The only directory file tools may touch.
    pub workspace: PathBuf,
    pub guard: Arc<dyn Guard>,
    pub secrets: Arc<dyn SecretStore>,
    /// Posts back into the chat the current turn came from.
    pub notifier: Arc<dyn Notifier>,
    /// Set by the agent for each turn.
    pub origin: Option<Origin>,
}

impl ToolCtx {
    /// The turn's origin, or an error for tools that need a chat to reply into.
    pub fn origin(&self) -> anyhow::Result<&Origin> {
        self.origin.as_ref().ok_or_else(|| anyhow::anyhow!("this tool needs a chat to reply into"))
    }

    /// Ask the guard; turn a denial into an error the model can read.
    pub async fn authorize(&self, tool: &str, summary: impl Into<String>, risk: Risk) -> anyhow::Result<()> {
        let action =
            Action { agent: self.agent.clone(), tool: tool.to_string(), summary: summary.into(), risk };
        match self.guard.check(&action).await {
            Decision::Allow => Ok(()),
            Decision::Deny(why) => anyhow::bail!("action not allowed: {why}"),
        }
    }
}

/// Who wrote what a tool returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output {
    /// Possibly someone else: a web page, a file, a command, another agent.
    Outside,
    /// Karta itself, and nothing in it was copied from elsewhere.
    Own,
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    /// The agent marks everything that isn't `Own` as outside text.
    fn output(&self) -> Output {
        Output::Outside
    }
    /// Run the tool. The returned string goes back to the model
    /// (after secret redaction, and marked as [`Tool::output`] says), so keep it compact and informative.
    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String>;
}

#[derive(Default, Clone)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.spec().name, tool);
    }

    pub fn remove(&mut self, name: &str) {
        self.tools.remove(name);
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.get(name)
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|t| t.spec()).collect()
    }

    /// Keep only the named tools (an agent's allowlist). `*` keeps all.
    pub fn filtered(&self, allow: &[String]) -> Self {
        if allow.iter().any(|a| a == "*") {
            return self.clone();
        }
        Self {
            tools: self
                .tools
                .iter()
                .filter(|(k, _)| allow.contains(k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        }
    }

    pub fn names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }
}
