//! Teams: a directory of live agents and the `delegate` tool.
//!
//! A delegated turn runs on the teammate with `channel = "delegate"`. It gets
//! its own conversation history (so the two agents never wait on each other's
//! locks) and can't delegate again, so delegation can't loop.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::agent::Agent;
use crate::llm::ToolSpec;
use crate::notify::Origin;
use crate::tool::{Tool, ToolCtx};

#[derive(Default)]
pub struct AgentDirectory {
    agents: RwLock<HashMap<String, Arc<Agent>>>,
    /// agent → teammates it may delegate to.
    allowed: RwLock<HashMap<String, Vec<String>>>,
}

impl AgentDirectory {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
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
        let reply = agent.handle(&sub, &format!("[Task from {}]\n{task}", ctx.agent)).await?;
        Ok(format!("{to} replied:\n{reply}"))
    }
}
