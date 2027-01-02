//! Model providers.
//!
//! [`Backend`] talks to one of them: Synthetic or anything else that speaks
//! OpenAI's chat completions (here, plus Synthetic's own `/v2/quotas` and
//! `/v2/search`), OpenAI itself (`responses.rs`) or Claude (`claude.rs`). They
//! share a token-bucket limiter that favors interactive turns, and retries on
//! 429/5xx.
//!
//! `infinite:` models must be streamed (long pauses would time out a plain
//! request), so those go through the SSE path automatically.

mod backup;
mod claude;
mod kind;
mod limiter;
mod responses;
mod stream;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, bail};
use async_trait::async_trait;
use karta_core::config::{BUILT_IN_EMBEDDING, KartaConfig};
use karta_core::llm::{
    ChatRequest, ChatResponse, Closeness, Embedder, Message, Provider, Role, SearchHit, ToolCall, Usage,
    WebSearch,
};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::warn;

pub use backup::Backups;
pub use kind::{CHOICES, Choice, Kind, Listed, NO_EMBEDDING, Offer, choice, forget_models, switch_to};
pub use limiter::RateLimiter;
use stream::STREAM_IDLE;

pub struct Backend {
    kind: Kind,
    name: String,
    base_url: String,
    api_key: SecretString,
    http: reqwest::Client,
    limiter: RateLimiter,
    max_retries: u32,
    embedding_model: String,
    /// Searches the web for providers whose models do that themselves.
    search_model: String,
    saving: AtomicBool,
}

#[derive(Clone, Copy, PartialEq)]
enum Cost {
    Interactive,
    Background,
    /// Doesn't count against the subscription (embeddings, quotas, models).
    Free,
}

impl Backend {
    pub fn new(
        name: impl Into<String>,
        base_url: impl Into<String>,
        api_key: SecretString,
        requests_per_minute: u32,
    ) -> Self {
        let name = name.into();
        Self {
            kind: Kind::parse(&name).unwrap_or(Kind::Compatible),
            name,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key,
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(20))
                .user_agent(concat!("karta/", env!("CARGO_PKG_VERSION")))
                .build()
                .expect("http client"),
            limiter: RateLimiter::per_minute(requests_per_minute),
            max_retries: 3,
            embedding_model: NO_EMBEDDING.into(),
            search_model: String::new(),
            saving: AtomicBool::new(false),
        }
    }

    pub fn with_embedding_model(mut self, model: impl Into<String>) -> Self {
        self.embedding_model = model.into();
        self
    }

    /// The provider and models from the owner's settings.
    pub fn from_config(cfg: &KartaConfig, api_key: SecretString) -> anyhow::Result<Self> {
        let p = &cfg.provider;
        if Kind::parse(&p.kind).is_none() {
            bail!(
                "unknown provider kind `{}`; use synthetic, openai, anthropic or openai-compatible",
                p.kind
            );
        }
        // Someone edited only `kind`. Going on would send one provider's key to
        // another.
        if p.kind != "synthetic" && choice(&p.kind).is_some() && p.base_url == CHOICES[0].base_url {
            bail!("`kind` is {} but the address is Synthetic's; run `karta onboard provider`", p.kind);
        }
        Ok(Self::new(p.kind.clone(), p.base_url.clone(), api_key, p.requests_per_minute)
            .with_embedding_model(cfg.models.list("embedding").first().map_or(NO_EMBEDDING, |m| m))
            .with_search_model(cfg.models.resolve("small")))
    }

    pub fn with_search_model(mut self, model: impl Into<String>) -> Self {
        self.search_model = model.into();
        self
    }

    /// Memory search by a certain model of this provider.
    pub fn embedder(self: &Arc<Self>, model: &str) -> Arc<dyn Embedder> {
        Arc::new(EmbeddingModel(self.clone(), model.into()))
    }

    /// Whether this provider has models that turn text into vectors.
    pub fn can_embed(&self) -> bool {
        self.kind != Kind::Claude
    }

    /// Whether memory search uses this provider.
    pub fn embeds(&self) -> bool {
        self.can_embed() && ![NO_EMBEDDING, BUILT_IN_EMBEDDING].contains(&self.embedding_model.as_str())
    }

    /// While on, background requests that count against the plan are refused,
    /// so what is left goes to the owner's messages.
    pub fn set_saving(&self, on: bool) {
        self.saving.store(on, Ordering::Relaxed);
    }

    pub fn saving(&self) -> bool {
        self.saving.load(Ordering::Relaxed)
    }

    /// Send with retries; returns the successful response, body unread.
    async fn send(
        &self,
        req: reqwest::RequestBuilder,
        cost: Cost,
        timeout: Option<Duration>,
    ) -> anyhow::Result<reqwest::Response> {
        let mut attempt = 0;
        loop {
            match cost {
                Cost::Interactive => self.limiter.acquire().await,
                Cost::Background => self.limiter.acquire_background().await,
                Cost::Free => {}
            }
            let r = req.try_clone().context("request can't be retried")?;
            let key = self.api_key.expose_secret();
            let mut r = match self.kind {
                Kind::Claude => r.header("x-api-key", key).header("anthropic-version", claude::VERSION),
                _ => r.bearer_auth(key),
            };
            if let Some(t) = timeout {
                r = r.timeout(t);
            }
            let retry_after = match r.send().await {
                Ok(resp) if resp.status().is_success() => return Ok(resp),
                Ok(resp) => {
                    let status = resp.status();
                    let wait = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.parse::<u64>().ok())
                        .map(Duration::from_secs);
                    let body = resp.text().await.unwrap_or_default();
                    let retryable = status.as_u16() == 429 || status.is_server_error();
                    // A quota that renews in hours isn't worth holding a turn for.
                    let too_long = wait.is_some_and(|w| w > Duration::from_secs(120));
                    if !retryable || too_long || attempt >= self.max_retries {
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
            tokio::time::sleep(retry_after.unwrap_or(Duration::from_millis(500 * 2u64.pow(attempt)))).await;
        }
    }

    async fn send_json(&self, req: reqwest::RequestBuilder, cost: Cost) -> anyhow::Result<Value> {
        self.send(req, cost, Some(Duration::from_secs(300)))
            .await?
            .json()
            .await
            .context("decoding provider response")
    }

    /// Synthetic's own endpoints live at the API root, beside `/openai/v1`.
    fn root(&self) -> &str {
        self.base_url.trim_end_matches("/v1").trim_end_matches("/openai")
    }

    fn models_url(&self) -> String {
        let all = if self.kind == Kind::Claude { "?limit=1000" } else { "" };
        format!("{}/models{all}", self.base_url)
    }

    /// `GET /models`: model ids available to this key.
    pub async fn list_models(&self) -> anyhow::Result<Vec<String>> {
        Ok(self.listed().await?.into_iter().map(|m| m.id).collect())
    }

    /// The same, with what the provider says about each.
    pub async fn listed(&self) -> anyhow::Result<Vec<Listed>> {
        let v = self.send_json(self.http.get(self.models_url()), Cost::Free).await?;
        let has = |v: &Value, what: &str| Some(v.as_array()?.iter().any(|m| m == what));
        let all = v["data"].as_array().into_iter().flatten().filter_map(|m| {
            let id = m["id"].as_str()?.to_string();
            let vectors =
                ["embedding", "embeddings"].iter().any(|w| has(&m["output_modalities"], w) == Some(true));
            let embeds = self.can_embed() && (vectors || id.contains("embed"));
            Some(Listed { sees: has(&m["input_modalities"], "image"), embeds, id })
        });
        Ok(all.collect())
    }

    /// Fails if the key is wrong. Synthetic lists its models to anyone, so only
    /// the quota call proves the key; other providers have no such endpoint.
    pub async fn check_key(&self) -> anyhow::Result<()> {
        if self.kind != Kind::Compatible {
            return self.list_models().await.map(drop);
        }
        match self.quotas().await {
            Err(e) if format!("{e:#}").contains("returned 404") => self.list_models().await.map(drop),
            r => r.map(drop),
        }
    }

    /// `GET /v2/quotas`, e.g. `{"subscription": {"limit": 135, "requests": 0, "renewsAt": "..."}}`.
    pub async fn quotas(&self) -> anyhow::Result<Value> {
        if self.kind != Kind::Compatible {
            bail!("{} bills by use and has no plan to use up", self.name);
        }
        self.send_json(self.http.get(format!("{}/v2/quotas", self.root())), Cost::Free).await
    }
}

/// Search results of a model that searched by itself: what it found out first,
/// then its sources.
fn with_answer(answer: String, mut sources: Vec<SearchHit>) -> Vec<SearchHit> {
    if !answer.trim().is_empty() {
        sources.insert(
            0,
            SearchHit { title: "What the search found".into(), text: answer, ..Default::default() },
        );
    }
    sources
}

/// `2026-12-27T17:52:27.000Z` as `on 2026-12-27 at 17:52 UTC`.
fn readable(time: &str) -> String {
    match (time.get(..10), time.get(11..16), time.ends_with('Z')) {
        (Some(day), Some(minute), true) => format!("on {day} at {minute} UTC"),
        _ => format!("at {time}"),
    }
}

/// What is left of a plan, 0.0 to 1.0, and that in words.
fn tightest(q: &Value) -> Option<(f64, String)> {
    let counted = || {
        let s = &q["subscription"];
        let (used, limit) = (s["requests"].as_f64()?, s["limit"].as_f64().filter(|l| *l > 0.0)?);
        let renews = s["renewsAt"].as_str().unwrap_or("later");
        Some((1.0 - used / limit, format!("{used} of {limit} requests used, renews {renews}")))
    };
    // Synthetic's newer plans. They fill up again bit by bit.
    let weekly = || {
        let w = &q["planWeeklyLimit"];
        let left = w["percentRemaining"].as_f64()?;
        let more = match (w["nextRegenPercent"].as_f64(), w["nextRegenAt"].as_str()) {
            (Some(p), Some(at)) => format!(", {p}% more {}", readable(at)),
            _ => String::new(),
        };
        Some((left / 100.0, format!("{left:.1}% of the week left{more}")))
    };
    // Such a plan still has the old counter, but doesn't count there.
    [weekly(), counted()].into_iter().flatten().min_by(|a, b| a.0.total_cmp(&b.0))
}

/// One line for `/status` and onboarding.
pub fn describe_quota(q: &Value) -> Option<String> {
    tightest(q).map(|t| t.1)
}

/// Share of the plan still unused, 0.0 to 1.0.
pub fn quota_left(q: &Value) -> Option<f64> {
    tightest(q).map(|t| t.0.clamp(0.0, 1.0))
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
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<Value>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    stream: bool,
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
    /// Backends send `null`, `[]` or nothing at all when there are no calls.
    #[serde(default)]
    tool_calls: Option<Vec<WireToolCall>>,
}

#[derive(Deserialize)]
struct WireToolCall {
    #[serde(default)]
    id: Option<String>,
    function: WireFunction,
}

#[derive(Deserialize)]
struct WireFunction {
    name: String,
    #[serde(default)]
    arguments: Value,
}

#[derive(Deserialize, Default)]
struct WireUsage {
    #[serde(default)]
    prompt_tokens: u32,
    #[serde(default)]
    completion_tokens: u32,
}

impl From<WireUsage> for Usage {
    fn from(u: WireUsage) -> Self {
        Usage { prompt_tokens: u.prompt_tokens, completion_tokens: u.completion_tokens }
    }
}

fn to_wire(m: &Message) -> Value {
    let role = match m.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    };
    let mut v = json!({ "role": role, "content": m.content });
    if !m.images.is_empty() {
        let mut parts = vec![json!({"type": "text", "text": m.content})];
        parts.extend(m.images.iter().map(|u| json!({"type": "image_url", "image_url": {"url": u}})));
        v["content"] = Value::Array(parts);
    }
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
impl Provider for Backend {
    fn name(&self) -> &str {
        &self.name
    }

    async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
        let infinite = self.kind == Kind::Compatible && req.model.starts_with("infinite:");
        let cost = match (infinite, req.background) {
            (true, _) => Cost::Free,
            (_, true) => Cost::Background,
            _ => Cost::Interactive,
        };
        if cost == Cost::Background && self.saving() {
            bail!("few requests are left on your plan, so background work waits until it renews");
        }
        match self.kind {
            Kind::Compatible => {}
            Kind::OpenAi => return self.openai_chat(req, cost).await,
            Kind::Claude => return self.claude_chat(req, cost).await,
        }
        let body = WireRequest {
            model: &req.model,
            messages: req.messages.iter().map(to_wire).collect(),
            tools: req
                .tools
                .iter()
                .map(|t| json!({"type": "function", "function": {"name": t.name, "description": t.description, "parameters": t.parameters}}))
                .collect(),
            max_tokens: req.max_tokens,
            tool_choice: req.tool_choice.as_ref().map(|n| json!({"type": "function", "function": {"name": n}})),
            stream: infinite,
        };
        let http = self.http.post(format!("{}/chat/completions", self.base_url)).json(&body);
        if infinite {
            return stream::collect(self.send(http, cost, None).await?, STREAM_IDLE).await;
        }
        let raw = self.send_json(http, cost).await?;
        let wire: WireResponse = serde_json::from_value(raw).context("unexpected chat completion shape")?;
        let choice = wire.choices.into_iter().next().context("provider returned no choices")?;
        let tool_calls = choice
            .message
            .tool_calls
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(i, c)| ToolCall {
                id: c.id.filter(|i| !i.is_empty()).unwrap_or_else(|| format!("call_{i}")),
                name: c.function.name,
                // Some backends send arguments as an object instead of a string.
                arguments: match c.function.arguments {
                    Value::String(s) => s,
                    Value::Null => "{}".into(),
                    other => other.to_string(),
                },
            })
            .collect();
        Ok(ChatResponse {
            message: Message { tool_calls, ..Message::assistant(choice.message.content.unwrap_or_default()) },
            usage: wire.usage.unwrap_or_default().into(),
        })
    }
}

/// One model of a provider for memory search.
struct EmbeddingModel(Arc<Backend>, String);

#[async_trait]
impl Embedder for EmbeddingModel {
    fn closeness(&self) -> Closeness {
        closeness(&self.1)
    }

    async fn embed(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        self.0.embed_with(&self.1, texts).await
    }
}

fn closeness(model: &str) -> Closeness {
    // OpenAI's scores are much lower than nomic's for the same texts.
    if model.starts_with("text-embedding-3") {
        return Closeness { found: 0.3, related: 0.55, prefixes: ["", ""] };
    }
    Closeness::default()
}

impl Backend {
    pub async fn embed_with(&self, model: &str, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        #[derive(Deserialize)]
        struct Resp {
            data: Vec<Item>,
        }
        #[derive(Deserialize)]
        struct Item {
            index: usize,
            embedding: Vec<f32>,
        }
        if !self.can_embed() || [NO_EMBEDDING, BUILT_IN_EMBEDDING].contains(&model) {
            bail!("{} has no embeddings", self.name);
        }
        let body = json!({"model": model, "input": texts});
        let raw = self
            .send_json(self.http.post(format!("{}/embeddings", self.base_url)).json(&body), Cost::Free)
            .await?;
        let mut r: Resp = serde_json::from_value(raw).context("unexpected embeddings shape")?;
        if r.data.len() != texts.len() {
            bail!("asked for {} embeddings, got {}", texts.len(), r.data.len());
        }
        r.data.sort_by_key(|i| i.index);
        Ok(r.data.into_iter().map(|i| i.embedding).collect())
    }
}

#[async_trait]
impl Embedder for Backend {
    fn closeness(&self) -> Closeness {
        closeness(&self.embedding_model)
    }

    async fn embed(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        self.embed_with(&self.embedding_model, texts).await
    }
}

impl Backend {
    /// Whether a model searches the web here, and not a service.
    fn searches_by_model(&self) -> bool {
        self.kind != Kind::Compatible
    }

    async fn search_with(&self, model: &str, query: &str) -> anyhow::Result<Vec<SearchHit>> {
        match self.kind {
            Kind::Compatible => {}
            Kind::OpenAi => return self.openai_search(model, query).await,
            Kind::Claude => return self.claude_search(model, query).await,
        }
        let req = self.http.post(format!("{}/v2/search", self.root())).json(&json!({"query": query}));
        let v = self.send_json(req, Cost::Interactive).await?;
        serde_json::from_value(v["results"].clone()).context("unexpected search response")
    }
}

#[async_trait]
impl WebSearch for Backend {
    async fn search(&self, query: &str) -> anyhow::Result<Vec<SearchHit>> {
        self.search_with(&self.search_model, query).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use karta_core::llm::ToolSpec;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn provider(server: &MockServer) -> Backend {
        Backend::new(
            "test",
            format!("{}/openai/v1", server.uri()),
            SecretString::from("sk-test".to_string()),
            6000,
        )
        .with_embedding_model("e")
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
            ..Default::default()
        };
        let resp = provider(&server).chat(req).await.unwrap();
        assert_eq!(resp.message.tool_calls.len(), 1);
        assert_eq!(resp.message.tool_calls[0].name, "read_file");
        assert_eq!(resp.message.tool_calls[0].arguments, r#"{"path":"a.txt"}"#);
        assert_eq!(resp.usage.prompt_tokens, 10);

        let body: Value = serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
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
        let req = ChatRequest { model: "m".into(), messages: vec![Message::user("x")], ..Default::default() };
        assert_eq!(provider(&server).chat(req).await.unwrap().message.content, "hi");
    }

    #[tokio::test]
    async fn client_errors_are_not_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401).set_body_string("bad key"))
            .expect(1)
            .mount(&server)
            .await;
        let req = ChatRequest { model: "m".into(), messages: vec![Message::user("x")], ..Default::default() };
        let err = provider(&server).chat(req).await.unwrap_err().to_string();
        assert!(err.contains("401") && err.contains("bad key"), "{err}");
    }

    #[test]
    fn assistant_tool_call_messages_serialize_with_null_content() {
        let m = Message {
            tool_calls: vec![ToolCall { id: "1".into(), name: "x".into(), arguments: "{}".into() }],
            ..Message::assistant("")
        };
        let v = to_wire(&m);
        assert!(v["content"].is_null());
        assert_eq!(v["tool_calls"][0]["type"], "function");
        assert_eq!(to_wire(&Message::tool_result("1", "ok"))["tool_call_id"], "1");
    }

    #[tokio::test]
    async fn null_tool_calls_are_fine() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"choices": [{"message": {"content": "hi", "tool_calls": null}}], "usage": null}),
            ))
            .mount(&server)
            .await;
        let req = ChatRequest { model: "m".into(), messages: vec![Message::user("x")], ..Default::default() };
        assert_eq!(provider(&server).chat(req).await.unwrap().message.content, "hi");
    }

    #[tokio::test]
    async fn infinite_models_are_streamed() {
        let server = MockServer::start().await;
        let sse = concat!(
            ": keep-alive\n\n",
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"né\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"w\",\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"save\",\"arguments\":\"{\\\"a\\\"\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\":1}\"}}]}}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":4}}\n\n",
            "data: [DONE]\n\n"
        );
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
            .mount(&server)
            .await;
        let req = ChatRequest {
            model: "infinite:small:vision".into(),
            messages: vec![Message::user("x")],
            ..Default::default()
        };
        let r = provider(&server).chat(req).await.unwrap();
        assert_eq!(r.message.content, "néw");
        assert_eq!(r.message.tool_calls[0].name, "save");
        assert_eq!(r.message.tool_calls[0].arguments, "{\"a\":1}");
        assert_eq!(r.usage.completion_tokens, 4);
        let body: Value = serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
        assert_eq!(body["stream"], true);
    }

    #[tokio::test]
    async fn background_work_stops_when_the_quota_is_low() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"choices": [{"message": {"content": "hi"}}]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let p = provider(&server);
        p.set_saving(true);
        let req = ChatRequest { model: "m".into(), messages: vec![Message::user("x")], ..Default::default() };
        assert!(p.chat(ChatRequest { background: true, ..req.clone() }).await.is_err());
        assert!(p.chat(req).await.is_ok());
        assert_eq!(quota_left(&json!({"subscription": {"limit": 100, "requests": 75}})), Some(0.25));
        assert_eq!(quota_left(&json!({})), None);
        assert_eq!(describe_quota(&json!({})), None);

        // Synthetic's weekly plans, as answered in December 2026. The old counter
        // is still there and stays at 0.
        let weekly = |percent: f64| {
            json!({
                "planWeeklyLimit": {
                    "nextRegenAt": "2026-12-27T17:52:27.000Z", "nextRegenPercent": 2, "percentRemaining": percent
                },
                "search": {"hourly": {"limit": 250, "renewsAt": "2026-12-27T18:35:20.296Z", "requests": 0}},
                "subscription": {"limit": 500, "renewsAt": "2026-12-27T22:35:20.296Z", "requests": 0}
            })
        };
        assert_eq!(quota_left(&weekly(8.0)), Some(0.08));
        assert_eq!(
            describe_quota(&weekly(99.52146903304774)).unwrap(),
            "99.5% of the week left, 2% more on 2026-12-27 at 17:52 UTC"
        );
        // If both count, the one that is nearly used up matters.
        let mut both = weekly(80.0);
        both["subscription"]["requests"] = json!(450);
        assert!((quota_left(&both).unwrap() - 0.1).abs() < 1e-9);
        assert!(describe_quota(&both).unwrap().starts_with("450 of 500 requests used"));
    }

    #[tokio::test]
    async fn a_model_list_does_not_prove_the_key() {
        let server = MockServer::start().await;
        Mock::given(path("/openai/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "m"}]})))
            .mount(&server)
            .await;
        let quotas = |status| Mock::given(path("/v2/quotas")).respond_with(ResponseTemplate::new(status));
        quotas(401).up_to_n_times(1).mount(&server).await;
        quotas(404).mount(&server).await;
        assert!(provider(&server).check_key().await.is_err());
        assert!(provider(&server).check_key().await.is_ok(), "providers without quotas");
    }

    #[tokio::test]
    async fn the_list_says_which_models_see() {
        let server = MockServer::start().await;
        let list = json!({"data": [{"id": "a", "input_modalities": ["text", "image"]},
            {"id": "b", "input_modalities": ["text"]}, {"id": "c"}, {"id": "d", "output_modalities": ["embeddings"]}]});
        Mock::given(path("/openai/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(list))
            .mount(&server)
            .await;
        let o = Offer::new(provider(&server).listed().await.unwrap(), true);
        assert_eq!(
            (o.chat.join(""), o.vision.join(""), o.search[0].as_str()),
            ("abc".into(), "ac".into(), "d")
        );
    }

    #[tokio::test]
    async fn synthetic_endpoints_live_at_the_api_root() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v2/quotas"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"subscription": {"limit": 135, "requests": 7, "renewsAt": "2025-09-21T14:36:14.288Z"}}),
            ))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v2/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"results": [{"url": "https://a.b", "title": "A", "text": "t", "published": null}]}),
            ))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/openai/v1/embeddings"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"data": [{"index": 1, "embedding": [2.0]}, {"index": 0, "embedding": [1.0]}]}),
            ))
            .mount(&server)
            .await;
        let p = provider(&server);
        assert!(describe_quota(&p.quotas().await.unwrap()).unwrap().starts_with("7 of 135"));
        assert_eq!(p.search("x").await.unwrap()[0].title, "A");
        assert_eq!(p.embed(&["a".into(), "b".into()]).await.unwrap(), vec![vec![1.0], vec![2.0]]);
    }

    #[test]
    fn only_a_new_kind_is_not_enough() {
        let mut cfg = KartaConfig::default();
        let key = || SecretString::from("k".to_string());
        assert!(Backend::from_config(&cfg, key()).is_ok());
        cfg.provider.kind = "openai".into();
        assert!(Backend::from_config(&cfg, key()).is_err());
        cfg.provider.base_url = choice("openai").unwrap().base_url.into();
        assert!(Backend::from_config(&cfg, key()).is_ok());
    }
}
