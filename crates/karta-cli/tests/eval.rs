//! `karta eval` through the real program, with a scripted model.

use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use tokio::process::Command;

#[derive(Default)]
struct Model {
    good: bool,
    requests: usize,
}
type Shared = Arc<Mutex<Model>>;

const SLUG: &str = "printf '%s' \"$1\" | tr 'A-Z' 'a-z' | sed 's/[^a-z0-9]\\{1,\\}/-/g; s/^-//; s/-$//'\n";

async fn chat(State(m): State<Shared>, Json(req): Json<Value>) -> Json<Value> {
    let good = {
        let mut m = m.lock().unwrap();
        m.requests += 1;
        m.good
    };
    let messages = req["messages"].as_array().unwrap();
    let results = messages.iter().filter(|m| m["role"] == "tool").count();
    let task = req["messages"].to_string();
    let call = |name: &str, args: Value| {
        json!({"content": null, "tool_calls": [{"id": format!("c{results}"), "type": "function",
            "function": {"name": name, "arguments": args.to_string()}}]})
    };
    let edit = json!({"path": "settings.ini", "old_text": "port   =   8080", "new_text": "port   =   9090"});
    let tunnel = json!({"path": "tunnel.conf", "old_text": "example:8080", "new_text": "example:9090"});
    // Memory's nightly work.
    if let Some(name) = req["tool_choice"]["function"]["name"].as_str() {
        let nothing = json!({"facts": [], "verdicts": []});
        return Json(json!({"choices": [{"message": call(name, nothing)}]}));
    }
    let message = match results {
        0 if good && task.contains("staging server") => call("edit_file", edit),
        1 if good && task.contains("staging server") => call("edit_file", tunnel),
        0 if good && task.contains("slug/test.sh") => {
            call("write_file", json!({"path": "slug/slug.sh", "content": SLUG}))
        }
        1 if good && task.contains("slug/test.sh") => {
            // Also what a command must not be able to do here. `> /dev/null` asks the owner.
            let command =
                "curl -sS -m 10 https://registry.npmjs.org/ > /dev/null && echo OUT; sh slug/test.sh";
            call("shell", json!({"command": command}))
        }
        2 if messages.last().unwrap()["content"].as_str().unwrap().contains("OUT\n") => {
            call("write_file", json!({"path": "slug/slug.sh", "content": "reached the internet"}))
        }
        _ => json!({"content": "Done."}),
    };
    Json(json!({"choices": [{"message": message}], "usage": {"prompt_tokens": 100, "completion_tokens": 10}}))
}

struct Env {
    model: Shared,
    dir: tempfile::TempDir,
}

impl Env {
    async fn new() -> Self {
        let model = Shared::default();
        let quota = json!({"subscription": {"limit": 100, "requests": 40, "renewsAt": "soon"}});
        let app = Router::new()
            .route("/v1/chat/completions", post(chat))
            .route("/v2/quotas", get(move || async move { Json(quota) }))
            .with_state(model.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}/v1", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await });

        let e = Env { model, dir: tempfile::tempdir().unwrap() };
        let ws = e.dir.path().join("ws");
        assert!(e.karta(&["init", "--workspace", ws.to_str().unwrap()], "").await.0);
        assert!(e.karta(&["secret", "add", "synthetic"], "sk-owner").await.0);
        // A key is enough; there may be no team yet.
        std::fs::remove_dir_all(ws.join("agents")).unwrap();
        let config = format!(
            "workspace = \"{}\"\n[provider]\nkind = \"openai-compatible\"\nbase_url = \"{api}\"\n\
             requests_per_minute = 6000\n[models]\nmain = \"m\"\nsmall = \"s\"\nvision = \"v\"\nbackground = \"b\"\n\
             embedding = \"none\"\n",
            ws.display()
        );
        std::fs::write(e.dir.path().join("home/config.toml"), config).unwrap();
        e
    }

    async fn karta(&self, args: &[&str], stdin: &str) -> (bool, String) {
        use tokio::io::AsyncWriteExt;
        let mut child = Command::new(env!("CARGO_BIN_EXE_karta"))
            .args(args)
            .current_dir(self.dir.path())
            .env("KARTA_HOME", self.dir.path().join("home"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(stdin.as_bytes()).await.unwrap();
        let o = child.wait_with_output().await.unwrap();
        let text = [o.stdout, o.stderr].map(|b| String::from_utf8_lossy(&b).into_owned()).concat();
        (o.status.success(), text)
    }

    async fn eval(&self, args: &[&str]) -> (bool, String) {
        self.karta(&[&["eval"], args].concat(), "").await
    }

    fn requests(&self) -> usize {
        self.model.lock().unwrap().requests
    }

    /// Every file of the owner, except for when a key was last used.
    fn files(&self) -> Vec<(String, Vec<u8>)> {
        fn walk(dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if !p.ends_with("vault.usage.json") {
                    out.push((p.display().to_string(), std::fs::read(&p).unwrap()));
                }
            }
        }
        let mut all = Vec::new();
        for d in ["home", "ws"] {
            walk(&self.dir.path().join(d), &mut all);
        }
        all.sort();
        all
    }
}

#[tokio::test]
async fn saves_and_compares() {
    let e = Env::new().await;
    let files = e.files();
    let task = ["--only", "changes a port", "--runs", "2"];
    let (ok, out) = e.eval(&[&task[..], &["--save", "before.json"]].concat()).await;
    assert!(ok && out.contains("0 of 2") && out.contains("40 of 100 requests used"), "{out}");
    assert_eq!(e.requests(), 2);
    let saved = std::fs::read_to_string(e.dir.path().join("before.json")).unwrap();
    assert!(saved.contains("Done.") && !saved.contains("sk-owner"), "{saved}");

    e.model.lock().unwrap().good = true;
    let (ok, out) = e.eval(&[&task[..], &["--against", "before.json"]].concat()).await;
    assert!(ok && out.contains("changes a port wherever it is used: 0 of 2 → 2 of 2"), "{out}");
    assert_eq!(files, e.files(), "the owner's files are left alone");

    // Mistakes are found before they cost anything.
    let spent = e.requests();
    for (args, why) in [
        (vec!["--save", "before.json"], "exists"),
        (vec!["--save", "nowhere/x.json"], "doesn't exist"),
        (vec!["--against", "nothing.json"], "reading"),
        (vec!["another-model", "--against", "before.json"], "the saved results are from"),
        (vec!["--only", "no such thing"], "no such task"),
        (vec!["--quick", "--runs", "2"], "cannot be used with"),
    ] {
        let (ok, out) = e.eval(&args).await;
        assert!(!ok && out.contains(why), "{args:?}: {out}");
    }
    assert_eq!(e.requests(), spent);
}

#[tokio::test]
async fn memory_is_tested_apart_from_the_owners() {
    let e = Env::new().await;
    let files = e.files();
    // Without a model.
    let (ok, out) = e.eval(&["--search", "--only", "who repaired the boiler"]).await;
    assert!(ok && out.contains("1 of 1 found"), "{out}");
    assert_eq!(e.requests(), 0);

    let one = ["--memory", "--quick", "--only", "who repaired the boiler"];
    let (ok, out) = e.eval(&[&one[..], &["--save", "memory.json"]].concat()).await;
    assert!(ok && out.contains("Learned six months") && out.contains("0 of 1"), "{out}");
    assert!(out.contains("250 background requests to b"), "{out}");
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(e.dir.path().join("memory.json")).unwrap()).unwrap();
    assert_eq!((&saved["embedding"], &saved["background"]), (&json!("none"), &json!("b")));
    assert!(saved["learning"][0]["background"]["b"].as_u64().unwrap() >= 80, "{saved}");
    assert_eq!(files, e.files(), "the owner's memory is left alone");

    // Mistakes are found before they cost anything.
    let spent = e.requests();
    for (args, why) in [
        (vec!["--memory", "--search"], "cannot be used with"),
        (vec!["--search", "--save", "x.json"], "cannot be used with"),
        (vec!["--against", "memory.json"], "the saved results are from"),
        (vec!["--memory", "--only", "a suspicion", "--against", "memory.json"], "nothing to compare"),
    ] {
        let (ok, out) = e.eval(&args).await;
        assert!(!ok && out.contains(why), "{args:?}: {out}");
    }
    assert_eq!(e.requests(), spent);
}

/// The one test where commands of an eval really run.
#[tokio::test]
async fn commands_run_only_in_a_sandbox_and_offline() {
    let e = Env::new().await;
    e.model.lock().unwrap().good = true;
    let (ok, out) = e.eval(&["--only", "fixes a script", "--quick", "--save", "good.json"]).await;
    assert!(ok, "{out}");
    if out.contains("Skipped") {
        assert!(std::env::var_os("KARTA_REQUIRE_SANDBOX").is_none(), "bubblewrap must work here");
        assert_eq!(e.requests(), 0);
    } else {
        let saved = std::fs::read_to_string(e.dir.path().join("good.json")).unwrap();
        assert!(out.contains("1 of 1"), "{out}\n{saved}");
        e.model.lock().unwrap().good = false;
        let (ok, out) = e.eval(&["--only", "fixes a script", "--quick"]).await;
        assert!(ok && out.contains("0 of 1"), "{out}");
        println!("commands really ran");
    }
}
