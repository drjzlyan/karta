//! Tools the model can call.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::Value;

use crate::guard::{Action, Decision, Guard, Private, Risk};
use crate::llm::ToolSpec;
use crate::notify::{Notifier, Origin};
use crate::secret::SecretStore;
use crate::seen::Seen;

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
    /// See [`ToolCtx::note`]. New for each call.
    pub notes: Arc<Mutex<Vec<String>>>,
    /// Addresses the agent didn't make up, for each conversation.
    pub seen: Arc<Seen>,
}

/// The guard said no. The agent passes this on as Karta's own words.
#[derive(Debug)]
pub struct Refused(String);

impl Refused {
    /// `why` must be Karta's own words.
    pub fn new(why: impl Into<String>) -> Self {
        Self(why.into())
    }

    pub fn why(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "action not allowed: {}", self.0)
    }
}

impl std::error::Error for Refused {}

impl ToolCtx {
    /// The turn's origin, or an error for tools that need a chat to reply into.
    pub fn origin(&self) -> anyhow::Result<&Origin> {
        self.origin.as_ref().ok_or_else(|| anyhow::anyhow!("this tool needs a chat to reply into"))
    }

    /// Ask the guard; turn a denial into an error the model can read.
    pub async fn authorize(&self, tool: &str, summary: impl Into<String>, risk: Risk) -> anyhow::Result<()> {
        self.ask(tool, summary.into(), None, risk).await
    }

    /// The same, for a summary that only the owner in this chat should see. The log gets
    /// `log`, and the question goes once it is answered.
    pub async fn authorize_private(
        &self,
        tool: &str,
        summary: impl Into<String>,
        log: impl Into<String>,
        risk: Risk,
    ) -> anyhow::Result<()> {
        let chat = self.origin.as_ref().map(|o| o.chat.clone()).unwrap_or_default();
        self.ask(tool, summary.into(), Some(Private { log: log.into(), chat }), risk).await
    }

    async fn ask(
        &self,
        tool: &str,
        summary: String,
        private: Option<Private>,
        risk: Risk,
    ) -> anyhow::Result<()> {
        let action = Action {
            agent: self.agent.clone(),
            tool: tool.to_string(),
            summary,
            risk,
            offer_always: false,
            private,
        };
        match self.guard.check(&action).await {
            Decision::Allow | Decision::AllowAlways => Ok(()),
            Decision::Deny(why) => Err(Refused(why).into()),
        }
    }

    fn conversation(&self) -> String {
        self.origin.as_ref().map(Origin::key).unwrap_or_default()
    }

    /// The agent found these in a search result or on a public page.
    pub fn saw(&self, urls: impl IntoIterator<Item = url::Url>) {
        self.seen.add(&self.conversation(), urls);
    }

    pub fn has_seen(&self, url: &url::Url) -> bool {
        self.seen.has(&self.conversation(), url)
    }

    /// Someone else's text enters this conversation. `from` says where it came
    /// from. Only for [`Output::Mixed`]; the agent does it for `Outside`.
    pub fn expose(&self, from: &str) {
        self.seen.mark_outside(&self.conversation(), from);
    }

    /// Where outside text in this conversation last came from, if there is any.
    pub fn outside(&self) -> Option<String> {
        self.seen.outside(&self.conversation())
    }

    /// Tell the model something from Karta itself, like how to read on. It goes
    /// after the tool's output, outside the marks, so never put outside text in it.
    pub fn note(&self, text: impl Into<String>) {
        self.notes.lock().expect("not poisoned").push(text.into());
    }
}

/// Who wrote what a tool returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output {
    /// Possibly someone else: a web page, a file, a command, another agent.
    Outside,
    /// Marked like `Outside`, but it can also be the owner's or the agent's own.
    /// The tool calls [`ToolCtx::expose`] when it isn't.
    Mixed,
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
