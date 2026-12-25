//! Drives a real headless Chrome against a local page. Skipped when Chrome
//! isn't installed.

use std::sync::Arc;

use async_trait::async_trait;
use karta_browser::{Browsers, register};
use karta_core::guard::{Action, Decision, Guard};
use karta_core::llm::{ChatRequest, ChatResponse, Message, Provider, Usage};
use karta_core::secret::{SecretMeta, SecretStore};
use karta_core::{Risk, ToolCtx, ToolRegistry};
use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

const HTML: &str = r#"<!doctype html><title>Shop</title><h1>Welcome</h1>
<form onsubmit="event.preventDefault(); out.textContent = 'hello ' + n.value + ' ' + p.value.length">
<input id=n placeholder="Name"><input id=p type=password placeholder="Password"><button>Search</button></form>
<select id=s aria-label="Color" onchange="out.textContent = 'color ' + this.value"><option>red<option>blue</select>
<button onclick="out.textContent = confirm('Really?') ? 'gone' : 'kept'">Delete everything</button>
<input aria-label="Quick" onkeydown="if (event.key === 'Enter') out.textContent = confirm('Again?') ? 'accepted' : 'refused'">
<p id=out>nothing yet</p><div style="height:3000px"></div><a href="/two" target=_blank>Second page</a>"#;

async fn serve() -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut c, _)) = l.accept().await {
            tokio::spawn(async move {
                let mut b = [0; 4096];
                let n = c.read(&mut b).await.unwrap_or(0);
                let body = if b[..n].starts_with(b"GET /two") { "<title>Two</title>page two" } else { HTML };
                let r = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = c.write_all(r.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}/")
}

struct Vault;
#[async_trait]
impl SecretStore for Vault {
    async fn resolve(&self, _: &str, scope: &str) -> anyhow::Result<SecretString> {
        anyhow::ensure!(scope == "browser");
        Ok(SecretString::from("hunter22".to_string()))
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
struct Asked(Mutex<Vec<String>>);
#[async_trait]
impl Guard for Asked {
    async fn check(&self, a: &Action) -> Decision {
        if a.risk == Risk::High {
            self.0.lock().await.push(a.summary.clone());
        }
        Decision::Allow
    }
}

struct Eyes;
#[async_trait]
impl Provider for Eyes {
    fn name(&self) -> &str {
        "eyes"
    }
    async fn chat(&self, r: ChatRequest) -> anyhow::Result<ChatResponse> {
        assert!(r.messages[1].images[0].starts_with("data:image/png;base64,"));
        Ok(ChatResponse { message: Message::assistant("a shop"), usage: Usage::default() })
    }
}

fn ref_of(snapshot: &str, label: &str) -> u64 {
    let line = snapshot
        .lines()
        .find(|l| l.starts_with('[') && l.contains('"') && l.contains(label))
        .unwrap_or_else(|| panic!("no {label} in {snapshot}"));
    line[1..line.find(']').unwrap()].parse().unwrap()
}

#[tokio::test]
async fn fills_forms_and_asks_before_risky_clicks() {
    if karta_tools::find_browser().is_none() {
        assert!(std::env::var_os("KARTA_REQUIRE_BROWSER").is_none(), "a browser must be installed here");
        eprintln!("skipped: no Chrome");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let asked = Arc::new(Asked::default());
    let ctx = ToolCtx {
        agent: "a".into(),
        workspace: dir.path().into(),
        guard: asked.clone(),
        secrets: Arc::new(Vault),
        notifier: Arc::new(karta_core::notify::StderrNotifier),
        origin: None,
        notes: Default::default(),
    };
    let b = Browsers::new(dir.path().join("profiles"));
    let mut reg = ToolRegistry::new();
    let vision = karta_tools::web::Vision { provider: Arc::new(Eyes), model: "v".into() };
    register(&mut reg, b.clone(), Arc::new(vision));
    let call = async |tool: &str, args: Value| reg.get(tool).unwrap().call(&ctx, args).await;

    assert!(call("browser_snapshot", json!({})).await.is_err());
    let s = call("browser_open", json!({"url": serve().await})).await.unwrap();
    assert!(s.starts_with("http://") && s.contains("Welcome"), "{s}");
    #[cfg(target_os = "linux")]
    sandboxed_commands_cannot_control_the_browser(dir.path()).await;

    call("browser_act", json!({"action": "type", "ref": ref_of(&s, "Name"), "text": "Kim"})).await.unwrap();
    assert!(asked.0.lock().await.is_empty());
    let args =
        json!({"action": "type", "ref": ref_of(&s, "Password"), "text": "secret://shop", "enter": true});
    let s = call("browser_act", args).await.unwrap();
    assert!(s.contains("hello Kim 8") && !s.contains("hunter22"), "{s}");
    assert!(asked.0.lock().await[0].contains("type secret://shop"));

    let args = json!({"action": "select", "ref": ref_of(&s, "Color"), "text": "blue"});
    let s = call("browser_act", args).await.unwrap();
    assert!(s.contains("color blue"), "{s}");

    // "Delete" asks; the page's own confirm() is answered Cancel unless accepted.
    let s = call("browser_act", json!({"action": "click", "ref": ref_of(&s, "Delete")})).await.unwrap();
    assert!(s.contains("kept") && s.contains("Really?"), "{s}");
    let args = json!({"action": "click", "ref": ref_of(&s, "Delete"), "accept_dialog": true});
    let s = call("browser_act", args).await.unwrap();
    assert!(s.contains("gone"), "{s}");
    assert_eq!(asked.0.lock().await.len(), 3);
    // That approval is used up: the next dialog gets "Cancel" again.
    let args = json!({"action": "type", "ref": ref_of(&s, "Quick"), "text": "x", "enter": true});
    let s = call("browser_act", args).await.unwrap();
    assert!(s.contains("refused"), "{s}");

    let args = json!({"question": "what is it?", "save_as": "s/p.png"});
    let out = call("browser_screenshot", args).await.unwrap();
    assert!(out.contains("a shop") && dir.path().join("s/p.png").is_file());

    // Links that open a new tab stay in this one.
    let args = json!({"action": "click", "ref": ref_of(&s, "Second page")});
    let s = call("browser_act", args).await.unwrap();
    assert!(s.contains("page two"), "{s}");
    b.reap(std::time::Duration::ZERO).await;
    assert!(call("browser_snapshot", json!({})).await.is_err(), "closed when idle");
}

/// Sandboxed commands share localhost with Chrome. Whoever reaches its
/// debugging interface can use the logged-in browser and read local files.
#[cfg(target_os = "linux")]
async fn sandboxed_commands_cannot_control_the_browser(dir: &std::path::Path) {
    let ws = dir.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let sb = karta_tools::detect_sandbox(dir, &[]);
    let script = r#"
for hex in $(awk '$4 == "0A" {split($2, a, ":"); print a[2]}' /proc/net/tcp /proc/net/tcp6 | sort -u); do
  port=$((0x$hex)); echo "checked $port"
  for path in json/version json/list devtools/browser; do curl -s -m 2 "http://127.0.0.1:$port/$path"; done
done"#;
    let env = Default::default();
    let cwd = ws.canonicalize().unwrap();
    let limit = std::time::Duration::from_secs(40);
    let out = karta_tools::sandbox::run(sb.as_ref(), script, &ws, &cwd, &env, limit).await.unwrap();
    let out = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.contains("checked"), "found no ports at all: {out}");
    assert!(!out.contains("webSocketDebuggerUrl"), "Chrome can be controlled from the sandbox:\n{out}");
}
