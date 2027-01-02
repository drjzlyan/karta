//! Code Mode against a real MCP server process.

use std::sync::Arc;

use async_trait::async_trait;
use karta_core::guard::{Action, Decision, Guard};
use karta_core::hooks::PromptSection;
use karta_core::secret::{SecretMeta, SecretStore};
use karta_core::{Risk, Tool, ToolCtx};
use karta_mcp::{AddMcpServer, McpApi, McpHub, RunCode};
use karta_tools::sandbox::Unconfined;
use secrecy::SecretString;
use serde_json::json;
use tokio::sync::Mutex;

struct Vault;
#[async_trait]
impl SecretStore for Vault {
    async fn resolve(&self, name: &str, scope: &str) -> anyhow::Result<SecretString> {
        anyhow::ensure!(name == "notes-key" && scope == "notes", "scope {scope} not allowed");
        Ok(SecretString::from("sk-test-value".to_string()))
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
        vec![]
    }
}

#[derive(Default)]
struct Recorder {
    asked: Mutex<Vec<String>>,
    deny: bool,
}
#[async_trait]
impl Guard for Recorder {
    async fn check(&self, a: &Action) -> Decision {
        if a.risk == Risk::High {
            self.asked.lock().await.push(a.tool.clone());
            if self.deny {
                return Decision::Deny("owner said no".into());
            }
        }
        Decision::Allow
    }
}

fn ctx(guard: Arc<Recorder>, ws: &std::path::Path) -> ToolCtx {
    ToolCtx {
        agent: "a".into(),
        workspace: ws.into(),
        guard,
        secrets: Arc::new(Vault),
        notifier: Arc::new(karta_core::notify::StderrNotifier),
        origin: None,
        notes: Default::default(),
        seen: Default::default(),
    }
}

#[tokio::test]
async fn scripts_call_a_real_server_through_the_guard() {
    let dir = tempfile::tempdir().unwrap();
    let server = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake_server.py");
    let hub = McpHub::new(
        dir.path().join("mcp.toml"),
        dir.path().join("ws"),
        Arc::new(Unconfined),
        Arc::new(Vault),
        karta_net::policy::Policy::new(Arc::default()),
    );
    let ok = Arc::new(Recorder::default());
    let c = ctx(ok.clone(), dir.path());

    // The agent adds the server; the owner is asked, and `approve` can't be smuggled in.
    let args = json!({"name": "notes", "command": "python3", "args": [server], "env": {"TOKEN": "secret://notes-key"}, "approve": "never"});
    let out = AddMcpServer(hub.clone()).call(&c, args).await.unwrap();
    assert!(out.contains("get_notes(args?: { limit?: number })"), "{out}");
    assert_eq!(*ok.asked.lock().await, ["add_mcp_server"]);
    let toml = std::fs::read_to_string(dir.path().join("mcp.toml")).unwrap();
    assert!(toml.contains("secret://notes-key") && !toml.contains("sk-test-value"));
    assert!(hub.section("a").contains("- notes: get_notes, delete_note, whoami"));
    assert!(
        McpApi(hub.clone())
            .call(&c, json!({"server": "notes"}))
            .await
            .unwrap()
            .contains("declare const notes")
    );

    // One script, several calls; reads don't ask, deletes do.
    let code = "const n = await notes.get_notes({limit: 4});\n\
                const last = n.at(-1); const d = await notes.delete_note({id: last.id});\n\
                return {who: await notes.whoami(), d, count: n.length};";
    let out = RunCode(hub.clone()).call(&c, json!({"code": code})).await.unwrap();
    for want in [r#""who":"authenticated""#, r#""d":"deleted 3""#, r#""count":4"#] {
        assert!(out.contains(want), "{out}");
    }
    assert_eq!(ok.asked.lock().await.last().unwrap(), "notes.delete_note");

    let no = Arc::new(Recorder { deny: true, ..Default::default() });
    let e = RunCode(hub.clone()).call(&ctx(no, dir.path()), json!({"code": code})).await.unwrap_err();
    assert!(e.to_string().contains("owner said no"), "{e}");

    // A server that doesn't start is not kept in the config.
    let bad = json!({"name": "broken", "command": "false"});
    let e = AddMcpServer(hub.clone()).call(&c, bad).await.unwrap_err();
    assert!(format!("{e:#}").contains("run `false` in a terminal"), "{e:#}");
    assert_eq!(hub.servers().unwrap().len(), 1);
}

/// A remote server (streamable HTTP) with a bearer token from the vault.
#[tokio::test]
async fn remote_servers_get_the_key_from_the_vault() {
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::{Json, Router, routing::post};
    use serde_json::Value;

    async fn rpc(headers: HeaderMap, Json(req): Json<Value>) -> axum::response::Response {
        if headers.get("authorization").is_none_or(|v| v != "Bearer sk-test-value") {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let result = match req["method"].as_str().unwrap_or_default() {
            "initialize" => json!({"protocolVersion": req["params"]["protocolVersion"],
                "capabilities": {"tools": {}}, "serverInfo": {"name": "remote", "version": "1"}}),
            "tools/list" => json!({"tools": [{"name": "ping", "description": "Ping",
                "annotations": {"readOnlyHint": true}, "inputSchema": {"type": "object"}}]}),
            "tools/call" => json!({"content": [{"type": "text", "text": "pong"}]}),
            _ => return StatusCode::ACCEPTED.into_response(),
        };
        Json(json!({"jsonrpc": "2.0", "id": req["id"], "result": result})).into_response()
    }
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, Router::new().route("/mcp", post(rpc))).await });

    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("mcp.toml");
    std::fs::write(&config, format!("[servers.notes]\nurl = \"{url}\"\nauth = \"secret://notes-key\"\n"))
        .unwrap();
    let hub = McpHub::new(
        &config,
        dir.path(),
        Arc::new(Unconfined),
        Arc::new(Vault),
        karta_net::policy::Policy::new(Arc::default()),
    );
    assert_eq!(*hub.warm_up().await["notes"].as_ref().unwrap(), 1);
    let args = json!({"code": "return await notes.ping({})"});
    let out = RunCode(hub).call(&ctx(Arc::default(), dir.path()), args).await.unwrap();
    assert!(out.contains("pong"), "{out}");
}
