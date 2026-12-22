//! The agent loop: user message → model turn → tool calls → … → final reply.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::Mutex;
use tracing::{debug, warn};

use crate::llm::{ChatRequest, Message, Provider, Role};
use crate::secret::redact;
use crate::tool::{ToolCtx, ToolRegistry};

/// Max chars of a single tool result fed back to the model.
const MAX_TOOL_OUTPUT: usize = 16_000;
/// Messages kept per conversation before older turns are dropped.
/// (Phase 4 replaces this with compaction into episodic memory.)
const MAX_HISTORY: usize = 80;

/// Static description of an agent.
#[derive(Debug, Clone)]
pub struct AgentSpec {
    pub name: String,
    pub role: String,
    /// Resolved model id.
    pub model: String,
    /// Contents of SOUL.md.
    pub soul: String,
    pub max_steps: usize,
}

pub struct Agent {
    pub spec: AgentSpec,
    provider: Arc<dyn Provider>,
    tools: ToolRegistry,
    ctx: ToolCtx,
    conversations: Mutex<HashMap<String, Arc<Mutex<Vec<Message>>>>>,
}

impl Agent {
    pub fn new(
        spec: AgentSpec,
        provider: Arc<dyn Provider>,
        tools: ToolRegistry,
        ctx: ToolCtx,
    ) -> Self {
        Self {
            spec,
            provider,
            tools,
            ctx,
            conversations: Mutex::new(HashMap::new()),
        }
    }

    pub fn tool_names(&self) -> Vec<String> {
        self.tools.names()
    }

    fn system_prompt(&self) -> String {
        let mut p = String::new();
        if !self.spec.soul.trim().is_empty() {
            p.push_str(self.spec.soul.trim());
            p.push_str("\n\n");
        }
        p.push_str(&format!(
            "You are {name}{role}, an always-on agent in the Karta system, talking with your owner over Telegram.\n\
             Workspace: {ws}. File and shell tools are confined to it.\n\
             Rules:\n\
             - Use tools to act; don't claim you did something you didn't.\n\
             - Never ask for API keys or passwords in chat. Secrets are referenced as secret://name handles.\n\
             - Risky actions may need owner approval; if denied, explain and propose an alternative.\n\
             - Keep replies short and suited to a phone screen.\n\
             Current time: {now}.",
            name = self.spec.name,
            role = if self.spec.role.is_empty() { String::new() } else { format!(" ({})", self.spec.role) },
            ws = self.ctx.workspace.display(),
            now = chrono_like_now(),
        ));
        p
    }

    async fn conversation(&self, key: &str) -> Arc<Mutex<Vec<Message>>> {
        self.conversations
            .lock()
            .await
            .entry(key.to_string())
            .or_default()
            .clone()
    }

    /// Scrub any known secret value out of text bound for a human or a log.
    pub async fn redact(&self, text: &str) -> String {
        redact(text, &self.ctx.secrets.values_for_redaction().await)
    }

    /// Forget a conversation's history.
    pub async fn reset(&self, key: &str) {
        self.conversations.lock().await.remove(key);
    }

    /// Run one user turn to completion and return the final reply text.
    /// Turns in the same conversation are serialized.
    pub async fn handle(&self, conversation: &str, text: &str) -> anyhow::Result<String> {
        let conv = self.conversation(conversation).await;
        let mut history = conv.lock().await;
        history.push(Message::user(text));

        let tools = self.tools.specs();
        for step in 0..self.spec.max_steps {
            let mut messages = Vec::with_capacity(history.len() + 1);
            messages.push(Message::system(self.system_prompt()));
            messages.extend(history.iter().cloned());

            let req = ChatRequest {
                model: self.spec.model.clone(),
                messages,
                tools: tools.clone(),
                max_tokens: None,
            };
            let resp = self.provider.chat(req).await?;
            let msg = resp.message;
            debug!(agent = %self.spec.name, step, calls = msg.tool_calls.len(), "model turn");

            if msg.tool_calls.is_empty() {
                let reply = msg.content.clone();
                history.push(msg);
                trim_history(&mut history);
                return Ok(reply);
            }

            let calls = msg.tool_calls.clone();
            history.push(msg);
            for call in calls {
                let out = self.run_tool(&call.name, &call.arguments).await;
                history.push(Message::tool_result(call.id, out));
            }
        }

        let note = format!(
            "I stopped after {} steps without finishing. Tell me how to continue.",
            self.spec.max_steps
        );
        history.push(Message::assistant(note.clone()));
        trim_history(&mut history);
        Ok(note)
    }

    async fn run_tool(&self, name: &str, raw_args: &str) -> String {
        let Some(tool) = self.tools.get(name) else {
            return format!(
                "error: unknown tool `{name}`. Available: {}",
                self.tools.names().join(", ")
            );
        };
        let args: Value = match serde_json::from_str(if raw_args.trim().is_empty() {
            "{}"
        } else {
            raw_args
        }) {
            Ok(v) => v,
            Err(e) => {
                return format!(
                    "error: arguments are not valid JSON ({e}). Retry with a JSON object."
                );
            }
        };
        let out = match tool.call(&self.ctx, args).await {
            Ok(s) => s,
            Err(e) => {
                let msg = format!("error: {e:#}");
                warn!(agent = %self.spec.name, tool = name, "tool {}", self.redact(&msg).await);
                msg
            }
        };
        let secrets = self.ctx.secrets.values_for_redaction().await;
        truncate(&redact(&out, &secrets), MAX_TOOL_OUTPUT)
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut cut = max;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}\n…[truncated {} bytes]", &s[..cut], s.len() - cut)
}

/// Drop the oldest messages, then make sure history starts at a user message
/// (never with an orphaned tool result).
fn trim_history(h: &mut Vec<Message>) {
    if h.len() <= MAX_HISTORY {
        return;
    }
    let mut start = h.len() - MAX_HISTORY;
    while start < h.len() && h[start].role != Role::User {
        start += 1;
    }
    h.drain(..start);
}

fn chrono_like_now() -> String {
    // Seconds since epoch is enough for the model to reason about "now"
    // without pulling a date crate into core; channels can add local time.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("unix {secs}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guard::AllowAll;
    use crate::llm::{ChatResponse, ToolCall, ToolSpec, Usage};
    use crate::secret::{SecretMeta, SecretStore};
    use crate::tool::Tool;
    use async_trait::async_trait;
    use secrecy::SecretString;
    use std::sync::Mutex as StdMutex;

    /// Replays scripted responses and records requests.
    struct Scripted {
        replies: StdMutex<Vec<Message>>,
        seen: StdMutex<Vec<ChatRequest>>,
    }

    #[async_trait]
    impl Provider for Scripted {
        fn name(&self) -> &str {
            "scripted"
        }
        async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
            self.seen.lock().unwrap().push(req);
            let msg = self.replies.lock().unwrap().remove(0);
            Ok(ChatResponse {
                message: msg,
                usage: Usage::default(),
            })
        }
    }

    struct Echo;
    #[async_trait]
    impl Tool for Echo {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "echo".into(),
                description: "echo".into(),
                parameters: serde_json::json!({"type":"object"}),
            }
        }
        async fn call(&self, _ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
            Ok(format!(
                "echo:{} key=sk-secret-value",
                args["text"].as_str().unwrap_or("")
            ))
        }
    }

    struct OneSecret;
    #[async_trait]
    impl SecretStore for OneSecret {
        async fn resolve(&self, _: &str, _: &str) -> anyhow::Result<SecretString> {
            anyhow::bail!("none")
        }
        async fn put(&self, _: &str, _: SecretString, _: Vec<String>) -> anyhow::Result<()> {
            Ok(())
        }
        async fn list(&self) -> anyhow::Result<Vec<SecretMeta>> {
            Ok(vec![])
        }
        async fn remove(&self, _: &str) -> anyhow::Result<bool> {
            Ok(false)
        }
        async fn values_for_redaction(&self) -> Vec<SecretString> {
            vec![SecretString::from("sk-secret-value".to_string())]
        }
    }

    #[tokio::test]
    async fn full_turn_with_tool_call_and_redaction() {
        let call = Message {
            role: Role::Assistant,
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: "c1".into(),
                name: "echo".into(),
                arguments: r#"{"text":"hi"}"#.into(),
            }],
            tool_call_id: None,
        };
        let provider = Arc::new(Scripted {
            replies: StdMutex::new(vec![call, Message::assistant("done")]),
            seen: StdMutex::new(vec![]),
        });
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(Echo));
        let ctx = ToolCtx {
            agent: "t".into(),
            workspace: std::env::temp_dir(),
            guard: Arc::new(AllowAll),
            secrets: Arc::new(OneSecret),
        };
        let spec = AgentSpec {
            name: "t".into(),
            role: String::new(),
            model: "m".into(),
            soul: "Be kind.".into(),
            max_steps: 4,
        };
        let agent = Agent::new(spec, provider.clone(), tools, ctx);

        assert_eq!(agent.handle("chat1", "say hi").await.unwrap(), "done");

        let seen = provider.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].messages[0].content.starts_with("Be kind."));
        assert_eq!(seen[0].tools.len(), 1);
        let tool_msg = seen[1].messages.last().unwrap();
        assert_eq!(tool_msg.role, Role::Tool);
        assert_eq!(tool_msg.tool_call_id.as_deref(), Some("c1"));
        assert_eq!(tool_msg.content, "echo:hi key=[REDACTED]");
    }

    #[test]
    fn trim_keeps_user_first() {
        let mut h: Vec<Message> = (0..100)
            .map(|i| {
                if i % 2 == 0 {
                    Message::user("u")
                } else {
                    Message::tool_result("x", "t")
                }
            })
            .collect();
        trim_history(&mut h);
        assert!(h.len() <= MAX_HISTORY);
        assert_eq!(h[0].role, Role::User);
    }
}
