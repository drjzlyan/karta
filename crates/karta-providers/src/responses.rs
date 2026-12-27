//! OpenAI's Responses API. Its newest models call tools only here, not in chat
//! completions. Nothing is stored at OpenAI: the reasoning comes back encrypted
//! and is replayed (`Message::native`) as long as the model stays the same.

use anyhow::{Context, bail};
use karta_core::llm::{ChatRequest, ChatResponse, Message, Role, SearchHit, ToolCall, Usage};
use serde_json::{Value, json};

use crate::stream::{self, STREAM_IDLE};
use crate::{Backend, Cost};

/// Reasoning counts towards the limit, so a small one would cut the answer off.
const MIN_TOKENS: u32 = 16_000;

fn items(m: &Message, model: &str, out: &mut Vec<Value>) {
    if let Some(id) = &m.tool_call_id {
        out.push(json!({"type": "function_call_output", "call_id": id, "output": m.content}));
        return;
    }
    if let Some(n) = m.native.as_ref().filter(|n| n["by"] == "openai" && n["model"] == model)
        && let Some(list) = n["output"].as_array()
    {
        out.extend(list.iter().cloned());
        return;
    }
    let role = if m.role == Role::Assistant { "assistant" } else { "user" };
    if !m.images.is_empty() {
        let mut parts = vec![json!({"type": "input_text", "text": m.content})];
        parts.extend(m.images.iter().map(|u| json!({"type": "input_image", "image_url": u})));
        out.push(json!({"role": role, "content": parts}));
    } else if !m.content.is_empty() || m.tool_calls.is_empty() {
        out.push(json!({"role": role, "content": m.content}));
    }
    for c in &m.tool_calls {
        out.push(json!({"type": "function_call", "call_id": c.id, "name": c.name, "arguments": c.arguments}));
    }
}

fn body(req: &ChatRequest) -> Value {
    let mut input = Vec::new();
    let mut system = Vec::new();
    for m in &req.messages {
        if m.role == Role::System {
            system.push(m.content.as_str());
        } else {
            items(m, &req.model, &mut input);
        }
    }
    let mut b = json!({"model": req.model, "input": input, "store": false, "stream": true});
    if !system.is_empty() {
        b["instructions"] = json!(system.join("\n\n"));
    }
    if !req.tools.is_empty() {
        b["tools"] = req
            .tools
            .iter()
            .map(|t| json!({"type": "function", "name": t.name, "description": t.description, "parameters": t.parameters, "strict": false}))
            .collect();
    }
    if let Some(n) = &req.tool_choice {
        b["tool_choice"] = json!({"type": "function", "name": n});
    }
    if let Some(n) = req.max_tokens {
        b["max_output_tokens"] = json!(n.max(MIN_TOKENS));
    }
    b
}

fn parts(r: &Value) -> impl Iterator<Item = &Value> {
    let messages = r["output"].as_array().into_iter().flatten().filter(|i| i["type"] == "message");
    messages.filter_map(|m| m["content"].as_array()).flatten()
}

fn text(r: &Value) -> String {
    parts(r).filter_map(|c| c["text"].as_str().or(c["refusal"].as_str())).collect()
}

fn finish(r: Value, model: &str) -> anyhow::Result<ChatResponse> {
    let mut text = text(&r);
    let s = |i: &Value, k: &str| i[k].as_str().unwrap_or_default().to_string();
    let calls = r["output"].as_array().into_iter().flatten().filter(|i| i["type"] == "function_call");
    let tool_calls: Vec<ToolCall> = calls
        .map(|i| ToolCall { id: s(i, "call_id"), name: s(i, "name"), arguments: s(i, "arguments") })
        .collect();
    if r["status"] == "incomplete" {
        let why = r["incomplete_details"]["reason"].as_str().unwrap_or("unknown reason");
        // A call that was cut off must not run.
        if why != "max_output_tokens" || !tool_calls.is_empty() || text.trim().is_empty() {
            bail!("OpenAI stopped before the answer was complete ({why})");
        }
        text.push_str("\n\n(cut off here, it got too long)");
    }
    let n = |k: &str| r["usage"][k].as_u64().unwrap_or(0) as u32;
    let usage = Usage { prompt_tokens: n("input_tokens"), completion_tokens: n("output_tokens") };
    let native = json!({"by": "openai", "model": model, "output": r["output"]});
    Ok(ChatResponse {
        message: Message { tool_calls, native: Some(native), ..Message::assistant(text) },
        usage,
    })
}

impl Backend {
    async fn ask_openai(&self, body: &Value, cost: Cost) -> anyhow::Result<Value> {
        let http = self.http.post(format!("{}/responses", self.base_url)).json(body);
        let mut result = None;
        stream::read(self.send(http, cost, None).await?, STREAM_IDLE, |data| {
            if data == "[DONE]" {
                return Ok(true);
            }
            let mut e: Value = serde_json::from_str(data).context("bad stream event")?;
            match e["type"].as_str().unwrap_or_default() {
                "response.completed" | "response.incomplete" => result = Some(e["response"].take()),
                "response.failed" => {
                    bail!(
                        "OpenAI failed: {}",
                        e["response"]["error"]["message"].as_str().unwrap_or("unknown error")
                    )
                }
                "error" => {
                    let why = e["message"].as_str().or(e["error"]["message"].as_str());
                    bail!("OpenAI failed: {}", why.unwrap_or("unknown error"))
                }
                _ => {}
            }
            Ok(result.is_some())
        })
        .await?;
        result.context("the connection to OpenAI broke before the answer was complete")
    }

    pub(crate) async fn openai_chat(&self, req: ChatRequest, cost: Cost) -> anyhow::Result<ChatResponse> {
        finish(self.ask_openai(&body(&req), cost).await?, &req.model)
    }

    pub(crate) async fn openai_search(&self, model: &str, query: &str) -> anyhow::Result<Vec<SearchHit>> {
        let mut b = body(&ChatRequest {
            model: model.into(),
            messages: vec![Message::user(format!(
                "Search the web for: {query}\n\nThen say what the results tell, in at most 150 words, with sources."
            ))],
            ..Default::default()
        });
        b["tools"] = json!([{"type": "web_search", "user_location": {"type": "approximate"}}]);
        let r = self.ask_openai(&b, Cost::Interactive).await?;
        let mut hits: Vec<SearchHit> = Vec::new();
        for a in parts(&r).filter_map(|c| c["annotations"].as_array()).flatten() {
            let url = a["url"].as_str().unwrap_or_default();
            if a["type"] == "url_citation" && !hits.iter().any(|h| h.url == url) {
                let title = a["title"].as_str().unwrap_or_default().into();
                hits.push(SearchHit { url: url.into(), title, ..Default::default() });
            }
        }
        Ok(crate::with_answer(text(&r), hits))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use karta_core::llm::{Provider, ToolSpec};
    use secrecy::SecretString;
    use wiremock::matchers::{header, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn reply(s: &MockServer, kind: &str, response: Value) {
        let text = format!(
            "event: x\ndata: {}\n\nevent: x\ndata: {}\n\n",
            json!({"type": "response.output_text.delta", "delta": "…"}),
            json!({"type": kind, "response": response})
        );
        Mock::given(path("/v1/responses"))
            .and(header("authorization", "Bearer sk-o"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(text, "text/event-stream"))
            .up_to_n_times(1)
            .mount(s)
            .await;
    }

    fn openai(s: &MockServer) -> Backend {
        let key = SecretString::from("sk-o".to_string());
        Backend::new("openai", format!("{}/v1", s.uri()), key, 6000).with_search_model("gpt-6-luna")
    }

    fn message(text: &str) -> Value {
        json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text,
            "annotations": [{"type": "url_citation", "url": "https://a", "title": "A"}, {"type": "url_citation", "url": "https://a", "title": "A"}]}]})
    }

    #[tokio::test]
    async fn a_tool_turn_goes_back_with_its_reasoning() {
        let s = MockServer::start().await;
        let output = json!([{"type": "reasoning", "id": "rs", "encrypted_content": "x"},
            {"type": "function_call", "call_id": "c1", "name": "read", "arguments": "{\"path\":\"a\"}"}]);
        reply(&s, "response.completed", json!({"status": "completed", "output": output, "usage": {"input_tokens": 3, "output_tokens": 4}})).await;
        reply(&s, "response.completed", json!({"status": "completed", "output": [message("done")]})).await;
        reply(&s, "response.completed", json!({"status": "completed", "output": [message("done")]})).await;
        let p = openai(&s);
        let tool =
            ToolSpec { name: "read".into(), description: "d".into(), parameters: json!({"type": "object"}) };
        let req = |model: &str, messages: &[Message]| ChatRequest {
            model: model.into(),
            messages: messages.to_vec(),
            tools: vec![tool.clone()],
            tool_choice: Some("read".into()),
            max_tokens: Some(100),
            ..Default::default()
        };
        let mut h = vec![Message::system("s"), Message::user("go")];
        let r = p.chat(req("gpt-6.2-sol", &h)).await.unwrap();
        assert_eq!((r.message.tool_calls[0].id.as_str(), r.usage.prompt_tokens), ("c1", 3));
        h.extend([r.message, Message::tool_result("c1", "A")]);
        assert_eq!(p.chat(req("gpt-6.2-sol", &h)).await.unwrap().message.content, "done");
        p.chat(req("gpt-6-luna", &h)).await.unwrap();

        let b: Vec<Value> = s
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        assert_eq!((&b[0]["instructions"], &b[0]["store"]), (&json!("s"), &json!(false)));
        assert_eq!(b[0]["tool_choice"], json!({"type": "function", "name": "read"}));
        assert_eq!(b[0]["max_output_tokens"], MIN_TOKENS);
        assert_eq!(b[1]["input"][1]["encrypted_content"], "x");
        assert_eq!(b[1]["input"][3], json!({"type": "function_call_output", "call_id": "c1", "output": "A"}));
        assert_eq!(b[2]["input"][1]["type"], "function_call", "another model can't read the reasoning");
    }

    #[tokio::test]
    async fn failures_and_cut_off_calls() {
        let call = json!({"type": "function_call", "call_id": "c", "name": "read", "arguments": "{\"pa"});
        for (kind, r) in [
            ("response.failed", json!({"error": {"message": "boom"}})),
            (
                "response.incomplete",
                json!({"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}, "output": [call]}),
            ),
        ] {
            let s = MockServer::start().await;
            reply(&s, kind, r).await;
            let req =
                ChatRequest { model: "m".into(), messages: vec![Message::user("x")], ..Default::default() };
            assert!(openai(&s).chat(req).await.is_err(), "{kind}");
        }
    }

    #[tokio::test]
    async fn searches_with_sources() {
        let s = MockServer::start().await;
        reply(
            &s,
            "response.completed",
            json!({"status": "completed", "output": [{"type": "web_search_call"}, message("It is so.")]}),
        )
        .await;
        // Not on this plan. The next one in the owner's list searches.
        wiremock::Mock::given(wiremock::matchers::body_partial_json(json!({"model": "gone"})))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .with_priority(1)
            .expect(1)
            .mount(&s)
            .await;
        let mut models = karta_core::config::ModelsConfig::default();
        models.roles.insert("small".into(), "gone".into());
        models.backup.insert("small".into(), vec!["gpt-6-luna".into()]);
        let backend = std::sync::Arc::new(openai(&s));
        let backups = crate::Backups::new(backend.clone(), &models);
        let hits = backups.web_search(backend).search("x").await.unwrap();
        let notes = backups.notes();
        assert!(
            notes.len() == 1 && notes[0].contains("`gone`") && notes[0].contains("`gpt-6-luna`"),
            "{notes:?}"
        );
        assert_eq!((hits[0].text.as_str(), hits[1].url.as_str(), hits.len()), ("It is so.", "https://a", 2));
    }
}
