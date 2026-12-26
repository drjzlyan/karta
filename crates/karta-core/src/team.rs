//! Teams: a directory of live agents and the `delegate` tool.
//!
//! A delegated turn runs on the teammate with `channel = "delegate"`. It gets
//! its own conversation history (so the two agents never wait on each other's
//! locks) and can't delegate again, so delegation can't loop.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::agent::{Agent, Incoming};
use crate::llm::ToolSpec;
use crate::notify::Origin;
use crate::tool::{Output, Tool, ToolCtx};

/// Told about every handoff, so the owner can follow the team's work.
#[async_trait]
pub trait HandoffWatcher: Send + Sync {
    /// `by` says `text` to a teammate: the task, or the answer to it. `origin`
    /// is the conversation the work started in. Secrets are already removed.
    async fn said(&self, origin: &Origin, by: &str, text: &str);
}

#[derive(Default)]
pub struct AgentDirectory {
    watcher: OnceLock<Arc<dyn HandoffWatcher>>,
    agents: RwLock<HashMap<String, Arc<Agent>>>,
    /// agent → teammates it may delegate to.
    allowed: RwLock<HashMap<String, Vec<String>>>,
}

impl AgentDirectory {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn watch(&self, watcher: Arc<dyn HandoffWatcher>) {
        let _ = self.watcher.set(watcher);
    }

    /// `by` tells `to` something, as part of work that started at `origin`.
    async fn tell(&self, origin: &Origin, by: &Agent, to: &str, text: &str) {
        if let Some(w) = self.watcher.get() {
            w.said(origin, &by.spec.name, &by.redact(&format!("→ {to}: {text}")).await).await;
        }
    }

    pub fn insert(&self, agent: Arc<Agent>, delegates_to: Vec<String>) {
        let name = agent.spec.name.clone();
        self.allowed.write().expect("lock").insert(name.clone(), delegates_to);
        self.agents.write().expect("lock").insert(name, agent);
    }

    pub fn get(&self, name: &str) -> Option<Arc<Agent>> {
        self.agents.read().expect("lock").get(name).cloned()
    }

    pub fn may_delegate(&self, from: &str, to: &str) -> bool {
        self.allowed.read().expect("lock").get(from).is_some_and(|v| v.iter().any(|t| t == to || t == "*"))
    }

    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.agents.read().expect("lock").keys().cloned().collect();
        v.sort();
        v
    }
}

/// How a task from `from` reaches a teammate.
pub fn handed_over(from: &str, task: &str) -> String {
    format!("[Task from {from}]\n{task}")
}

pub struct Delegate {
    pub dir: Arc<AgentDirectory>,
}

#[async_trait]
impl Tool for Delegate {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "delegate".into(),
            description: "Hand a self-contained task to a teammate and get their result back. \
                          Give them everything they need in `task`; they don't see this chat."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "to": {"type": "string", "description": "Teammate name"},
                    "task": {"type": "string"}
                },
                "required": ["to", "task"]
            }),
        }
    }

    /// Outside text if the teammate has read any.
    fn output(&self) -> Output {
        Output::Mixed
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let to = args["to"].as_str().unwrap_or_default();
        let task = args["task"].as_str().unwrap_or_default();
        let origin = ctx.origin()?;
        if origin.channel == "delegate" {
            anyhow::bail!("delegated tasks can't be delegated again; do it yourself or report back");
        }
        if !self.dir.may_delegate(&ctx.agent, to) {
            anyhow::bail!("you can't delegate to `{to}`. Teammates: {}", self.dir.names().join(", "));
        }
        let agent = self.dir.get(to).ok_or_else(|| anyhow::anyhow!("no teammate `{to}`"))?;
        let sub = Origin::new("delegate", to, origin.chat.clone());
        if let Some(me) = self.dir.get(&ctx.agent) {
            self.dir.tell(origin, &me, to, task).await;
        }
        // Addresses that one of them really found stay found, both ways.
        let mut found = crate::seen::urls_in(task, false);
        found.retain(|u| ctx.has_seen(u));
        agent.may_open(&sub, found);
        let text = handed_over(&ctx.agent, task);
        let reply =
            agent.handle(&sub, Incoming { outside: ctx.outside(), ..Incoming::automatic(text) }).await;
        // Also when it failed: the error can quote what it read.
        if let Some(from) = agent.outside(&sub) {
            ctx.expose(&from);
        }
        let news = match &reply {
            Ok(r) => r.clone(),
            Err(e) => format!("⚠️ I couldn't do it: {e:#}"),
        };
        self.dir.tell(origin, &agent, &ctx.agent, &news).await;
        let reply = reply?;
        ctx.saw(agent.found(&sub, &reply));
        Ok(format!("{to} replied:\n{reply}"))
    }
}
