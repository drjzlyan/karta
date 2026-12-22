//! Model providers.
//!
//! [`OpenAiCompat`] speaks the OpenAI chat-completions wire format, which is
//! what Synthetic (`https://api.synthetic.new/openai/v1`) exposes. It adds a
//! token-bucket limiter (Standard plan rate limits) and retries on 429/5xx.

mod limiter;

use std::time::Duration;

use anyhow::{Context, bail};
use async_trait::async_trait;
use karta_core::llm::{ChatRequest, ChatResponse, Message, Provider, Role, ToolCall, Usage};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::warn;

pub use limiter::RateLimiter;

pub const SYNTHETIC_BASE_URL: &str = "https://api.synthetic.new/openai/v1";

pub struct OpenAiCompat {
    name: String,
    base_url: String,
    api_key: SecretString,
    http: reqwest::Client,
    limiter: RateLimiter,
    max_retries: u32,
}

impl OpenAiCompat {
    pub fn new(
        name: impl Into<String>,
        base_url: impl Into<String>,
        api_key: SecretString,
        requests_per_minute: u32,
    ) -> Self {
        Self {
            name: name.into(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(300))
                .user_agent(concat!("karta/", env!("CARGO_PKG_VERSION")))
                .build()
                .expect("http client"),
            limiter: RateLimiter::per_minute(requests_per_minute),
            max_retries: 3,
        }
    }

    pub fn synthetic(api_key: SecretString, requests_per_minute: u32) -> Self {
        Self::new(
            "synthetic",
            SYNTHETIC_BASE_URL,
            api_key,
            requests_per_minute,
        )
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> anyhow::Result<Value> {
        let mut attempt = 0;
        loop {
            self.limiter.acquire().await;
            let r = req
                .try_clone()
                .expect("cloneable request")
                .bearer_auth(self.api_key.expose_secret())
                .send()
                .await;
            let retry_after = match r {
                Ok(resp) if resp.status().is_success() => {
                    return resp.json().await.context("decoding provider response");
                }
                Ok(resp) => {
                    let status = resp.status();
                    let wait = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.parse::<u64>().ok())
                        .map(Duration::from_secs);
                    let body = resp.text().await.unwrap_or_default();
                    if !(status.as_u16() == 429 || status.is_server_error())
                        || attempt >= self.max_retries
                    {
                        bail!("{} returned {status}: {}", self.name, truncate(&body, 500));
                    }
                    warn!(provider = %self.name, %status, attempt, "retrying");
                    wait
                }
                Err(e) if attempt < self.max_retries && (e.is_timeout() || e.is_connect()) => {
                    warn!(provider = %self.name, attempt, "network error, retrying: {e}");
                    None
                }
                Err(e) => return Err(e).context(format!("calling {}", self.name)),
            };
            attempt += 1;
            tokio::time::sleep(
                retry_after.unwrap_or(Duration::from_millis(500 * 2u64.pow(attempt))),
            )
            .await;
        }
    }

    /// `GET /models`: model ids available to this key.
    pub async fn list_models(&self) -> anyhow::Result<Vec<String>> {
        let v = self
            .send(self.http.get(format!("{}/models", self.base_url)))
            .await?;
        Ok(v["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["id"].as_str().map(String::from))
            .collect())
    }

    /// Synthetic's `GET /quotas`. The exact path is unverified against a live
    /// key; onboarding treats a failure here as non-fatal.
    pub async fn quotas(&self) -> anyhow::Result<Value> {
        self.send(self.http.get(format!("{}/quotas", self.base_url)))
            .await
    }
}

fn truncate(s: &str, n: usize) -> &str {
    let mut cut = s.len().min(n);
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    &s[..cut]
}

// ---- wire format -------------------------------------------------------

#[derive(Serialize)]
struct WireRequest<'a> {
    model: &'a str,
    messages: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
}

#[derive(Deserialize)]
struct WireResponse {
    choices: Vec<WireChoice>,
    #[serde(default)]
    usage: Option<WireUsage>,
}

#[derive(Deserialize)]
struct WireChoice {
    message: WireMessage,
}

#[derive(Deserialize)]
struct WireMessage {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<WireToolCall>,
}

#[derive(Deserialize)]
struct WireToolCall {
    id: String,
    function: WireFunction,
}

#[derive(Deserialize)]
struct WireFunction {
    name: String,
    #[serde(default)]
    arguments: Value,
}

#[derive(Deserialize)]
struct WireUsage {
    #[serde(default)]
    prompt_tokens: u32,
    #[serde(default)]
    completion_tokens: u32,
}

fn to_wire(m: &Message) -> Value {
    let role = match m.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    };
    let mut v = json!({ "role": role, "content": m.content });
    if !m.tool_calls.is_empty() {
        v["tool_calls"] = m
            .tool_calls
            .iter()
            .map(|c| json!({"id": c.id, "type": "function", "function": {"name": c.name, "arguments": c.arguments}}))
            .collect();
        if m.content.is_empty() {
            v["content"] = Value::Null;
        }
    }
    if let Some(id) = &m.tool_call_id {
        v["tool_call_id"] = json!(id);
    }
    v
}

#[async_trait]
impl Provider for OpenAiCompat {
    fn name(&self) -> &str {
        &self.name
    }

    async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
        let body = WireRequest {
            model: &req.model,
            messages: req.messages.iter().map(to_wire).collect(),
            tools: req
                .tools
                .iter()
                .map(|t| json!({"type": "function", "function": {"name": t.name, "description": t.description, "parameters": t.parameters}}))
                .collect(),
            max_tokens: req.max_tokens,
        };
        let raw = self
            .send(
                self.http
                    .post(format!("{}/chat/completions", self.base_url))
                    .json(&body),
            )
            .await?;
        let wire: WireResponse =
            serde_json::from_value(raw).context("unexpected chat completion shape")?;
        let choice = wire
            .choices
            .into_iter()
            .next()
            .context("provider returned no choices")?;
        let tool_calls = choice
            .message
            .tool_calls
            .into_iter()
            .map(|c| ToolCall {
                id: c.id,
                name: c.function.name,
                // Some backends send arguments as an object instead of a string.
                arguments: match c.function.arguments {
                    Value::String(s) => s,
                    Value::Null => "{}".into(),
                    other => other.to_string(),
                },
            })
            .collect();
        let usage = wire
            .usage
            .map(|u| Usage {
                prompt_tokens: u.prompt_tokens,
                completion_tokens: u.completion_tokens,
            })
            .unwrap_or_default();
        Ok(ChatResponse {
            message: Message {
                role: Role::Assistant,
                content: choice.message.content.unwrap_or_default(),
                tool_calls,
                tool_call_id: None,
            },
            usage,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use karta_core::llm::ToolSpec;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn provider(server: &MockServer) -> OpenAiCompat {
        OpenAiCompat::new(
            "test",
            format!("{}/openai/v1", server.uri()),
            SecretString::from("sk-test".to_string()),
            6000,
        )
    }

    #[tokio::test]
    async fn sends_tools_and_parses_tool_calls() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/openai/v1/chat/completions"))
            .and(header("authorization", "Bearer sk-test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"a.txt\"}"}}
                ]}, "finish_reason": "tool_calls"}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let req = ChatRequest {
            model: "syn:large:text".into(),
            messages: vec![Message::system("s"), Message::user("read a.txt")],
            tools: vec![ToolSpec {
                name: "read_file".into(),
                description: "d".into(),
                parameters: json!({"type":"object"}),
            }],
            max_tokens: None,
        };
        let resp = provider(&server).chat(req).await.unwrap();
        assert_eq!(resp.message.tool_calls.len(), 1);
        assert_eq!(resp.message.tool_calls[0].name, "read_file");
        assert_eq!(resp.message.tool_calls[0].arguments, r#"{"path":"a.txt"}"#);
        assert_eq!(resp.usage.prompt_tokens, 10);

        let body: Value =
            serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
        assert_eq!(body["model"], "syn:large:text");
        assert_eq!(body["tools"][0]["function"]["name"], "read_file");
    }

    #[tokio::test]
    async fn retries_on_429_then_succeeds() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"choices": [{"message": {"content": "hi"}}]})),
            )
            .mount(&server)
            .await;
        let req = ChatRequest {
            model: "m".into(),
            messages: vec![Message::user("x")],
            tools: vec![],
            max_tokens: None,
        };
        assert_eq!(
            provider(&server).chat(req).await.unwrap().message.content,
            "hi"
        );
    }

    #[tokio::test]
    async fn client_errors_are_not_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401).set_body_string("bad key"))
            .expect(1)
            .mount(&server)
            .await;
        let req = ChatRequest {
            model: "m".into(),
            messages: vec![Message::user("x")],
            tools: vec![],
            max_tokens: None,
        };
        let err = provider(&server).chat(req).await.unwrap_err().to_string();
        assert!(err.contains("401") && err.contains("bad key"), "{err}");
    }

    #[test]
    fn assistant_tool_call_messages_serialize_with_null_content() {
        let m = Message {
            role: Role::Assistant,
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: "1".into(),
                name: "x".into(),
                arguments: "{}".into(),
            }],
            tool_call_id: None,
        };
        let v = to_wire(&m);
        assert!(v["content"].is_null());
        assert_eq!(v["tool_calls"][0]["type"], "function");
        assert_eq!(
            to_wire(&Message::tool_result("1", "ok"))["tool_call_id"],
            "1"
        );
    }
}
