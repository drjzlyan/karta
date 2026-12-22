//! Collects an SSE chat-completion stream into one response.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, bail};
use karta_core::llm::{ChatResponse, Message, ToolCall, Usage};
use serde::Deserialize;

use crate::WireUsage;

#[derive(Deserialize)]
struct Chunk {
    #[serde(default)]
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<WireUsage>,
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Choice {
    #[serde(default)]
    delta: Delta,
}

#[derive(Deserialize, Default)]
struct Delta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<CallDelta>>,
}

#[derive(Deserialize)]
struct CallDelta {
    #[serde(default)]
    index: usize,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: FnDelta,
}

#[derive(Deserialize, Default)]
struct FnDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Default)]
struct Acc {
    content: String,
    calls: BTreeMap<usize, ToolCall>,
    usage: Usage,
    done: bool,
}

impl Acc {
    fn line(&mut self, line: &str) -> anyhow::Result<()> {
        let Some(data) = line.strip_prefix("data:").map(str::trim) else { return Ok(()) };
        if data == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        let chunk: Chunk = serde_json::from_str(data).context("bad stream chunk")?;
        if let Some(e) = chunk.error {
            bail!("provider stream error: {e}");
        }
        if let Some(u) = chunk.usage {
            self.usage = u.into();
        }
        for c in chunk.choices {
            self.content.push_str(c.delta.content.as_deref().unwrap_or(""));
            for t in c.delta.tool_calls.unwrap_or_default() {
                let call = self.calls.entry(t.index).or_insert_with(|| ToolCall {
                    id: format!("call_{}", t.index),
                    name: String::new(),
                    arguments: String::new(),
                });
                if let Some(id) = t.id.filter(|i| !i.is_empty()) {
                    call.id = id;
                }
                call.name.push_str(t.function.name.as_deref().unwrap_or(""));
                call.arguments.push_str(t.function.arguments.as_deref().unwrap_or(""));
            }
        }
        Ok(())
    }
}

pub async fn collect(mut resp: reqwest::Response, idle: Duration) -> anyhow::Result<ChatResponse> {
    let mut acc = Acc::default();
    // Split on bytes, not text: a chunk can end in the middle of a character.
    let mut buf: Vec<u8> = Vec::new();
    while !acc.done {
        let chunk = tokio::time::timeout(idle, resp.chunk()).await.context("stream went silent")??;
        let Some(chunk) = chunk else { break };
        buf.extend_from_slice(&chunk);
        while let Some(nl) = buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = buf.drain(..=nl).collect();
            acc.line(String::from_utf8_lossy(&line).trim())?;
        }
    }
    if !acc.done && acc.content.is_empty() && acc.calls.is_empty() {
        bail!("the stream ended without an answer");
    }
    Ok(ChatResponse {
        message: Message { tool_calls: acc.calls.into_values().collect(), ..Message::assistant(acc.content) },
        usage: acc.usage,
    })
}
