//! Claude, through Anthropic's Messages API.
//!
//! Written against the HTTP API, because the official Rust SDK needs a newer
//! compiler than this workspace supports, and the limiter and retries exist.
//!
//! Claude signs its thinking and wants it back unchanged, so an answer is kept
//! as it came (`Message::native`) and replayed. The signature also covers the
//! system prompt and the messages before it. Karta changes its system prompt
//! every turn and summarizes old messages, so it asks the API to drop thinking
//! that no longer fits instead of refusing the request.

use anyhow::{Context, bail};
use karta_core::llm::{ChatRequest, ChatResponse, Message, Role, SearchHit, ToolCall, Usage};
use serde_json::{Value, json};

use crate::stream::{self, STREAM_IDLE};
use crate::{Backend, Cost};

pub const VERSION: &str = "2026-10-21";
const BETAS: &str = "thinking-binding-controls-2026-08-01,server-side-fallback-2026-07-01";
/// Thinking counts towards the limit, so a small one would cut the answer off.
const MIN_TOKENS: u32 = 16_000;
const MAX_TOKENS: u32 = 64_000;

/// Models that decide themselves how much to think (Claude 4.6 and later).
fn adaptive(model: &str) -> bool {
    !["claude-3", "-4-5", "-4-1", "-4-0", "-4-2025"].iter().any(|old| model.contains(old))
}

/// Models for which the API can ask another one when a safety check stops them.
fn has_fallback(model: &str) -> bool {
    ["claude-fable-5", "claude-opus-5", "claude-sonnet-5-5", "claude-sonnet-5-6"]
        .iter()
        .any(|m| model.starts_with(m))
}

fn text_block(text: &str) -> Value {
    // Empty text is refused.
    json!({"type": "text", "text": if text.trim().is_empty() { "(nothing)" } else { text }})
}

fn blocks(m: &Message, replay: bool) -> Vec<Value> {
    if let Some(id) = &m.tool_call_id {
        return vec![json!({"type": "tool_result", "tool_use_id": id, "content": m.content})];
    }
    if replay
        && let Some(n) = m.native.as_ref().filter(|n| n["by"] == "anthropic")
        && let Some(content) = n["content"].as_array()
    {
        return content.clone();
    }
    let mut out = Vec::new();
    for url in &m.images {
        if let Some((mime, data)) = url.strip_prefix("data:").and_then(|u| u.split_once(";base64,")) {
            out.push(
                json!({"type": "image", "source": {"type": "base64", "media_type": mime, "data": data}}),
            );
        }
    }
    if !m.content.trim().is_empty() || m.tool_calls.is_empty() {
        out.push(text_block(&m.content));
    }
    for c in &m.tool_calls {
        let input = serde_json::from_str::<Value>(&c.arguments).ok().filter(Value::is_object);
        out.push(
            json!({"type": "tool_use", "id": c.id, "name": c.name, "input": input.unwrap_or(json!({}))}),
        );
    }
    out
}

fn body(req: &ChatRequest) -> Value {
    let modern = adaptive(&req.model);
    let mut system = String::new();
    let mut messages: Vec<Value> = Vec::new();
    for m in &req.messages {
        let role = match m.role {
            Role::System => {
                system.push_str(&m.content);
                system.push_str("\n\n");
                continue;
            }
            Role::Assistant => "assistant",
            Role::User | Role::Tool => "user",
        };
        let content = blocks(m, modern);
        // Results of parallel calls belong in one message.
        match messages.last_mut() {
            Some(last) if last["role"] == role => {
                last["content"].as_array_mut().expect("made below").extend(content)
            }
            _ => messages.push(json!({"role": role, "content": content})),
        }
    }
    // Claude can't be forced to call a tool while it thinks; it can be told.
    if let Some(t) = &req.tool_choice {
        system.push_str(&format!("Answer only by calling the tool `{t}`. Never answer in text."));
    }
    let mut b = json!({
        "model": req.model,
        "max_tokens": req.max_tokens.unwrap_or(MAX_TOKENS).max(MIN_TOKENS),
        "messages": messages,
        "stream": true,
        "cache_control": {"type": "ephemeral"},
    });
    if !system.trim().is_empty() {
        // The start that stays the same gets a mark of its own, so it is reused
        // even when the rest, such as the time, has changed.
        let split = req.fixed_prefix.and_then(|n| system.split_at_checked(n));
        b["system"] = match split {
            Some((fixed, rest)) if !fixed.trim().is_empty() && !rest.trim().is_empty() => json!([
                {"type": "text", "text": fixed, "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": rest.trim_end()},
            ]),
            _ => json!(system.trim()),
        };
    }
    if !req.tools.is_empty() {
        b["tools"] = req
            .tools
            .iter()
            .map(|t| json!({"name": t.name, "description": t.description, "input_schema": t.parameters}))
            .collect();
    }
    if modern {
        b["thinking"] =
            json!({"type": "adaptive", "block_binding": {"prefix_mismatch_behavior": "drop_block"}});
        b["output_config"] = json!({"effort": "medium"});
    }
    if has_fallback(&req.model) {
        b["fallbacks"] = json!("default");
    }
    b
}

/// An answer put together from its events.
#[derive(Default)]
struct Answer {
    content: Vec<Value>,
    /// Arguments of the open tool call, which arrive as pieces of JSON.
    input: String,
    stop: String,
    category: String,
    usage: Usage,
}

impl Answer {
    /// Returns true at the end.
    fn event(&mut self, e: &Value) -> anyhow::Result<bool> {
        match e["type"].as_str().unwrap_or_default() {
            "message_start" => {
                let u = &e["message"]["usage"];
                let n = |k: &str| u[k].as_u64().unwrap_or(0) as u32;
                self.usage.prompt_tokens =
                    n("input_tokens") + n("cache_read_input_tokens") + n("cache_creation_input_tokens");
            }
            "content_block_start" => {
                self.content.push(e["content_block"].clone());
                self.input.clear();
            }
            "content_block_delta" => {
                let d = &e["delta"];
                let block = self.content.last_mut().context("a delta without a block")?;
                let mut add = |key: &str| {
                    let more = d[key].as_str().unwrap_or_default();
                    block[key] = json!(format!("{}{more}", block[key].as_str().unwrap_or_default()));
                };
                match d["type"].as_str().unwrap_or_default() {
                    "text_delta" => add("text"),
                    "thinking_delta" => add("thinking"),
                    "signature_delta" => block["signature"] = d["signature"].clone(),
                    "input_json_delta" => self.input.push_str(d["partial_json"].as_str().unwrap_or_default()),
                    "citations_delta" => match block["citations"].as_array_mut() {
                        Some(list) => list.push(d["citation"].clone()),
                        None => block["citations"] = json!([d["citation"]]),
                    },
                    _ => {}
                }
            }
            "content_block_stop" => {
                if let Some(block) = self.content.last_mut()
                    && matches!(block["type"].as_str(), Some("tool_use" | "server_tool_use"))
                    && !self.input.trim().is_empty()
                {
                    block["input"] = serde_json::from_str(&self.input).unwrap_or(json!({}));
                }
            }
            "message_delta" => {
                if let Some(s) = e["delta"]["stop_reason"].as_str() {
                    self.stop = s.into();
                }
                if let Some(c) = e["delta"]["stop_details"]["category"].as_str() {
                    self.category = c.into();
                }
                if let Some(n) = e["usage"]["output_tokens"].as_u64() {
                    self.usage.completion_tokens = n as u32;
                }
            }
            "error" => bail!("Claude stopped: {}", e["error"]["message"].as_str().unwrap_or("unknown error")),
            "message_stop" => return Ok(true),
            _ => {}
        }
        Ok(false)
    }

    /// If another model took over half-way, what the first one was thinking and
    /// calling no longer counts.
    fn after_handover(&mut self) {
        let Some(at) = self.content.iter().rposition(|b| b["type"] == "fallback") else { return };
        let mut i = 0;
        self.content.retain(|b| {
            i += 1;
            let dead = ["tool_use", "thinking", "redacted_thinking", "connector_text"];
            i > at || !dead.iter().any(|t| b["type"] == *t)
        });
    }

    fn text(&self) -> String {
        self.content.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect()
    }

    fn finish(mut self) -> anyhow::Result<ChatResponse> {
        self.after_handover();
        let calls = |c: &[Value]| -> Vec<ToolCall> {
            let s = |b: &Value, k: &str| b[k].as_str().unwrap_or_default().to_string();
            c.iter()
                .filter(|b| b["type"] == "tool_use")
                .map(|b| ToolCall { id: s(b, "id"), name: s(b, "name"), arguments: b["input"].to_string() })
                .collect()
        };
        let mut text = self.text();
        let tool_calls = calls(&self.content);
        match self.stop.as_str() {
            "end_turn" | "stop_sequence" | "pause_turn" => {}
            "tool_use" if !tool_calls.is_empty() => {}
            "refusal" => {
                let why =
                    if self.category.is_empty() { String::new() } else { format!(" ({})", self.category) };
                bail!("Claude's safety check stopped this answer{why}. Try asking for it differently");
            }
            // A call that was cut off must not run.
            "max_tokens" | "model_context_window_exceeded"
                if tool_calls.is_empty() && !text.trim().is_empty() =>
            {
                text.push_str("\n\n(cut off here, it got too long)")
            }
            "max_tokens" | "model_context_window_exceeded" => {
                bail!("the answer got too long and was cut off; ask for it in smaller parts")
            }
            other => bail!("Claude stopped without a usable answer ({other})"),
        }
        let native = json!({"by": "anthropic", "content": self.content});
        // Nothing to send back would be refused in the next request.
        let native = (!self.content.is_empty()).then_some(native);
        Ok(ChatResponse {
            message: Message { tool_calls, native, ..Message::assistant(text) },
            usage: self.usage,
        })
    }
}

impl Backend {
    async fn ask_claude(&self, body: &Value, cost: Cost) -> anyhow::Result<Answer> {
        let http =
            self.http.post(format!("{}/messages", self.base_url)).header("anthropic-beta", BETAS).json(body);
        let mut a = Answer::default();
        let mut done = false;
        stream::read(self.send(http, cost, None).await?, STREAM_IDLE, |data| {
            done = a.event(&serde_json::from_str(data).context("bad stream event")?)?;
            Ok(done)
        })
        .await?;
        anyhow::ensure!(done, "the connection to Claude broke before the answer was complete");
        Ok(a)
    }

    pub(crate) async fn claude_chat(&self, mut req: ChatRequest, cost: Cost) -> anyhow::Result<ChatResponse> {
        let r = self.ask_claude(&body(&req), cost).await?.finish()?;
        let Some(tool) = &req.tool_choice else { return Ok(r) };
        if r.message.tool_calls.iter().any(|c| c.name == *tool) {
            return Ok(r);
        }
        let again = format!("Call the tool `{tool}` now, with your answer as its arguments.");
        req.messages.extend([r.message, Message::user(again)]);
        self.ask_claude(&body(&req), cost).await?.finish()
    }

    /// Claude searches by itself and answers with its sources.
    pub(crate) async fn claude_search(&self, model: &str, query: &str) -> anyhow::Result<Vec<SearchHit>> {
        let mut b = body(&ChatRequest {
            model: model.into(),
            messages: vec![Message::user(format!(
                "Search the web for: {query}\n\nThen say what the results tell, in at most 150 words, with sources."
            ))],
            ..Default::default()
        });
        b["tools"] = json!([{"type": "web_search_20260318", "name": "web_search", "max_uses": 3, "allowed_callers": ["direct"]}]);
        let mut found: Vec<Value> = Vec::new();
        for _ in 0..3 {
            let a = self.ask_claude(&b, Cost::Interactive).await?;
            let paused = a.stop == "pause_turn";
            found.extend(a.content.iter().cloned());
            if !paused {
                a.finish()?;
                break;
            }
            // A long search continues when it gets its own words back.
            let turn = json!({"role": "assistant", "content": a.content});
            b["messages"].as_array_mut().expect("made in body()").push(turn);
        }
        let mut hits: Vec<SearchHit> = Vec::new();
        let mut answer = String::new();
        let mut failed = None;
        for block in &found {
            answer.push_str(block["text"].as_str().unwrap_or_default());
            if block["type"] == "web_search_tool_result" {
                failed = block["content"]["error_code"].as_str().or(failed);
                for r in block["content"].as_array().into_iter().flatten() {
                    hits.push(SearchHit {
                        url: r["url"].as_str().unwrap_or_default().into(),
                        title: r["title"].as_str().unwrap_or_default().into(),
                        ..Default::default()
                    });
                }
            }
        }
        for c in found.iter().filter_map(|b| b["citations"].as_array()).flatten() {
            if let Some(h) = hits.iter_mut().find(|h| c["url"] == h.url.as_str()) {
                h.text.push_str(c["cited_text"].as_str().unwrap_or_default());
                h.text.push('\n');
            }
        }
        if let Some(code) = failed.filter(|_| hits.is_empty()) {
            bail!("Claude's web search failed: {code}");
        }
        // Pages it used come first.
        hits.sort_by_key(|h| h.text.is_empty());
        Ok(crate::with_answer(answer, hits))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use karta_core::llm::{Provider, ToolSpec, WebSearch};
    use secrecy::SecretString;
    use wiremock::matchers::{header, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn sse(events: &[Value]) -> ResponseTemplate {
        let text: String =
            events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect();
        ResponseTemplate::new(200).set_body_raw(text, "text/event-stream")
    }

    /// Events for finished blocks and a stop reason.
    fn answer(blocks: &[Value], stop: &str) -> ResponseTemplate {
        let mut e = vec![
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 5, "cache_read_input_tokens": 7}}}),
        ];
        for (i, b) in blocks.iter().enumerate() {
            e.push(json!({"type": "content_block_start", "index": i, "content_block": b}));
            e.push(json!({"type": "content_block_stop", "index": i}));
        }
        e.push(
            json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 9}}),
        );
        e.push(json!({"type": "message_stop"}));
        sse(&e)
    }

    async fn reply(s: &MockServer, r: ResponseTemplate) {
        Mock::given(path("/v1/messages"))
            .and(header("x-api-key", "sk-ant"))
            .and(header("anthropic-version", VERSION))
            .respond_with(r)
            .up_to_n_times(1)
            .mount(s)
            .await;
    }

    fn claude(s: &MockServer) -> Backend {
        let key = SecretString::from("sk-ant".to_string());
        Backend::new("anthropic", format!("{}/v1", s.uri()), key, 6000)
            .with_search_models(vec!["claude-haiku-5-5".into()])
    }

    #[test]
    fn the_part_that_stays_the_same_is_marked() {
        let whole = "be brief\n\nCurrent time: noon.";
        let with = |fixed_prefix| {
            body(&ChatRequest { fixed_prefix, ..req(vec![Message::system(whole), Message::user("x")]) })
        };
        let b = with(Some(8));
        assert_eq!(b["system"][0]["text"], "be brief");
        assert_eq!(b["system"][0]["cache_control"], json!({"type": "ephemeral"}));
        assert!(b["system"][1].get("cache_control").is_none());
        let text = |i: usize| b["system"][i]["text"].as_str().unwrap().to_string();
        assert_eq!(text(0) + &text(1), whole);
        assert_eq!(b["cache_control"], json!({"type": "ephemeral"}), "the chat is still reused too");
        for n in [None, Some(0), Some(whole.len()), Some(9_999)] {
            assert_eq!(with(n)["system"], whole, "{n:?}");
        }
    }

    fn req(messages: Vec<Message>) -> ChatRequest {
        let tool = |n: &str| ToolSpec {
            name: n.into(),
            description: "d".into(),
            parameters: json!({"type": "object"}),
        };
        ChatRequest {
            model: "claude-opus-5-6".into(),
            messages,
            tools: vec![tool("read"), tool("list")],
            ..Default::default()
        }
    }

    async fn sent(s: &MockServer) -> Vec<Value> {
        s.received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn a_tool_turn_goes_back_as_it_came() {
        let s = MockServer::start().await;
        let start = |b: Value| json!({"type": "content_block_start", "index": 0, "content_block": b});
        let delta = |d: Value| json!({"type": "content_block_delta", "index": 0, "delta": d});
        let stop = json!({"type": "content_block_stop", "index": 0});
        reply(
            &s,
            sse(&[
                json!({"type": "message_start", "message": {"usage": {"input_tokens": 5}}}),
                start(json!({"type": "thinking", "thinking": "", "signature": ""})),
                delta(json!({"type": "signature_delta", "signature": "sig"})),
                stop.clone(),
                start(json!({"type": "tool_use", "id": "t1", "name": "read", "input": {}})),
                delta(json!({"type": "input_json_delta", "partial_json": "{\"path\":"})),
                delta(json!({"type": "input_json_delta", "partial_json": "\"a\"}"})),
                stop.clone(),
                start(json!({"type": "tool_use", "id": "t2", "name": "list", "input": {}})),
                stop,
                json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 9}}),
                json!({"type": "message_stop"}),
            ]),
        )
        .await;
        reply(&s, answer(&[json!({"type": "text", "text": "done"})], "end_turn")).await;
        let p = claude(&s);
        let mut h = vec![
            Message::system("be brief"),
            Message::user("go").with_images(vec!["data:image/png;base64,QUJD".into()]),
        ];
        let r = p.chat(req(h.clone())).await.unwrap();
        assert_eq!(r.message.tool_calls[0].arguments, r#"{"path":"a"}"#);
        assert_eq!(r.message.tool_calls[1].arguments, "{}");
        h.extend([r.message, Message::tool_result("t1", "A"), Message::tool_result("t2", "")]);
        let r = p.chat(req(h)).await.unwrap();
        assert_eq!((r.message.content.as_str(), r.usage.prompt_tokens), ("done", 12));

        let b = sent(&s).await;
        assert_eq!(b[0]["system"], "be brief");
        assert_eq!(b[0]["messages"][0]["content"][0]["source"]["media_type"], "image/png");
        assert!(b[0].get("tool_choice").is_none() && b[0]["fallbacks"] == "default");
        let m = &b[1]["messages"];
        assert_eq!(m[1]["content"][0], json!({"type": "thinking", "thinking": "", "signature": "sig"}));
        assert_eq!(m[2]["content"].as_array().unwrap().len(), 2, "both results in one message");
        assert_eq!(m.as_array().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_needed_tool_is_asked_for_twice() {
        let s = MockServer::start().await;
        reply(&s, answer(&[json!({"type": "text", "text": "sure"})], "end_turn")).await;
        reply(
            &s,
            answer(&[json!({"type": "tool_use", "id": "t", "name": "read", "input": {"a": 1}})], "tool_use"),
        )
        .await;
        let r = ChatRequest {
            tool_choice: Some("read".into()),
            max_tokens: Some(100),
            ..req(vec![Message::user("x")])
        };
        assert_eq!(claude(&s).chat(r).await.unwrap().message.tool_calls.len(), 1);
        let b = sent(&s).await;
        assert!(b[0]["system"].as_str().unwrap().contains("`read`"));
        assert_eq!(b[0]["max_tokens"], MIN_TOKENS);
        assert_eq!(b[1]["messages"].as_array().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn answers_that_must_not_be_used() {
        let call = json!({"type": "tool_use", "id": "t", "name": "read", "input": {}});
        for (blocks, stop, want) in [
            (vec![json!({"type": "text", "text": "x"})], "refusal", "safety check"),
            (vec![call.clone()], "max_tokens", "too long"),
            (vec![call.clone()], "schema_enforcement_failed", "without a usable answer"),
        ] {
            let s = MockServer::start().await;
            reply(&s, answer(&blocks, stop)).await;
            let e = claude(&s).chat(req(vec![Message::user("x")])).await.unwrap_err().to_string();
            assert!(e.contains(want), "{e}");
        }
        // Another model took over: the first one's call is void.
        let s = MockServer::start().await;
        let handover = json!({"type": "fallback", "from": {"model": "a"}, "to": {"model": "b"}});
        reply(&s, answer(&[call, handover, json!({"type": "text", "text": "ok"})], "end_turn")).await;
        let m = claude(&s).chat(req(vec![Message::user("x")])).await.unwrap().message;
        assert!(m.tool_calls.is_empty() && m.content == "ok");
        assert_eq!(m.native.unwrap()["content"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_broken_stream_is_an_error() {
        let s = MockServer::start().await;
        reply(&s, sse(&[json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": "half"}})])).await;
        assert!(claude(&s).chat(req(vec![Message::user("x")])).await.is_err());
    }

    #[tokio::test]
    async fn searches_with_sources() {
        let s = MockServer::start().await;
        let results = json!({"type": "web_search_tool_result", "content": [
            {"type": "web_search_result", "url": "https://a", "title": "A"}, {"type": "web_search_result", "url": "https://b", "title": "B"}]});
        let text = json!({"type": "text", "text": "It is so.", "citations": [{"url": "https://b", "cited_text": "so"}]});
        reply(&s, answer(&[results], "pause_turn")).await;
        reply(&s, answer(&[text], "end_turn")).await;
        let hits = claude(&s).search("is it?").await.unwrap();
        assert_eq!(hits[0].text, "It is so.");
        assert_eq!((hits[1].url.as_str(), hits[1].text.trim(), hits.len()), ("https://b", "so", 3));
    }

    #[test]
    fn older_models_get_no_new_settings() {
        let b = body(&ChatRequest { model: "claude-haiku-4-5".into(), ..req(vec![Message::user("x")]) });
        assert!(
            b.get("thinking").is_none() && b.get("fallbacks").is_none() && b.get("output_config").is_none()
        );
    }
}
