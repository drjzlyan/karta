//! A plan without the model for nightly work: another one does it, and the
//! owner hears about it. Through the real program, with a scripted provider.

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use tokio::process::Command;

#[derive(Default)]
struct Plan {
    has_infinite: bool,
    /// These don't answer.
    broken: Vec<&'static str>,
    /// Models that were asked.
    asked: Vec<String>,
}
type Shared = Arc<Mutex<Plan>>;

async fn chat(State(p): State<Shared>, Json(req): Json<Value>) -> Response {
    let model = req["model"].as_str().unwrap().to_string();
    let mut p = p.lock().unwrap();
    p.asked.push(model.clone());
    if p.broken.contains(&model.as_str()) {
        return (StatusCode::PAYMENT_REQUIRED, "not on your plan").into_response();
    }
    if model.starts_with("infinite:") {
        if !p.has_infinite {
            let error = json!({"error": "Infinite models require a plan with Infinite mode."});
            return (StatusCode::PAYMENT_REQUIRED, Json(error)).into_response();
        }
        // These are streamed.
        let call = json!({"index": 0, "id": "c", "type": "function",
            "function": {"name": "save_facts", "arguments": "{\"facts\": []}"}});
        let chunk =
            json!({"choices": [{"index": 0, "delta": {"tool_calls": [call]}, "finish_reason": "stop"}]});
        let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        return ([("content-type", "text/event-stream")], body).into_response();
    }
    let name = req["tools"][0]["function"]["name"].as_str().unwrap_or_default();
    let message = if req["tool_choice"].is_object() {
        json!({"content": null, "tool_calls": [{"id": "c", "type": "function",
            "function": {"name": name, "arguments": "{\"facts\": []}"}}]})
    } else {
        json!({"content": "Hello!"})
    };
    Json(json!({"choices": [{"message": message}]})).into_response()
}

async fn embed(State(p): State<Shared>, Json(req): Json<Value>) -> Response {
    if p.lock().unwrap().broken.contains(&req["model"].as_str().unwrap()) {
        return (StatusCode::PAYMENT_REQUIRED, "no such embeddings").into_response();
    }
    let n = req["input"].as_array().unwrap().len();
    let data: Vec<Value> = (0..n).map(|i| json!({"index": i, "embedding": [1.0, 0.0]})).collect();
    Json(json!({"data": data})).into_response()
}

#[tokio::test]
async fn another_model_helps_out_and_the_owner_knows() {
    let plan = Shared::default();
    let app = Router::new()
        .route("/v1/chat/completions", post(chat))
        .route("/v1/embeddings", post(embed))
        .route("/v1/models", get(async || Json(json!({"data": []}))))
        .route("/v2/quotas", get(async || Json(json!({}))))
        .with_state(plan.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}/v1", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await });

    let dir = tempfile::tempdir().unwrap();
    let karta = async |args: &[&str], stdin: &str| {
        use tokio::io::AsyncWriteExt;
        let mut child = Command::new(env!("CARGO_BIN_EXE_karta"))
            .args(args)
            .env("KARTA_HOME", dir.path().join("home"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(stdin.as_bytes()).await.unwrap();
        let o = child.wait_with_output().await.unwrap();
        // Notes for the owner are on stdout, the log isn't.
        (String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
    };
    let ws = dir.path().join("ws");
    karta(&["init", "--workspace", ws.to_str().unwrap()], "").await;
    karta(&["secret", "add", "synthetic"], "sk-owner").await;
    let config = format!(
        "workspace = \"{}\"\n[provider]\nkind = \"synthetic\"\nbase_url = \"{api}\"\nrequests_per_minute = 6000\n\
         [models]\nmain = \"m\"\nsmall = \"s\"\nvision = \"v\"\nbackground = \"infinite:small:vision\"\nembedding = \"none\"\n",
        ws.display()
    );
    // Karta adds nobody to the owner's list by itself.
    let listed = format!("{config}[models.backup]\nbackground = [\"syn:small:vision\"]\n");
    std::fs::write(dir.path().join("home/config.toml"), &listed).unwrap();

    let night = async || {
        let (out, log) = karta(&["chat"], "I like tea\n").await;
        assert!(out.contains("Hello!"), "{out}{log}");
        plan.lock().unwrap().asked.clear();
        let note = karta(&["sleep"], "").await.0;
        (note, std::mem::take(&mut plan.lock().unwrap().asked))
    };
    let (note, asked) = night().await;
    assert_eq!(asked, ["infinite:small:vision", "syn:small:vision"], "in this order, and not `small`");
    for part in ["`infinite:small:vision`", "`syn:small:vision`", "Infinite mode", "count against your plan"]
    {
        assert!(note.contains(part), "{part}: {note}");
    }
    let (note, asked) = night().await;
    assert_eq!((note.as_str(), asked.len()), ("", 2), "said once");

    let (doctor, _) = karta(&["doctor"], "").await;
    let line =
        doctor.lines().find(|l| l.contains("infinite:small:vision")).unwrap_or_else(|| panic!("{doctor}"));
    assert!(line.contains("`syn:small:vision`") && line.contains("Infinite mode"), "{line}");

    // The owner's own list, in its order.
    let file = dir.path().join("home/config.toml");
    let before = config;
    std::fs::write(&file, format!("{before}[models.backup]\nbackground = [\"infinite:b\", \"c\"]\n"))
        .unwrap();
    let (note, asked) = night().await;
    assert_eq!(asked, ["infinite:small:vision", "infinite:b", "c"]);
    assert!(note.contains("`c`"), "{note}");

    // Nobody steps in: nothing is learned, which the owner must know, too.
    std::fs::write(&file, &before).unwrap();
    let (note, asked) = night().await;
    assert_eq!(asked, ["infinite:small:vision"]);
    assert!(note.contains("couldn't learn") && note.contains("Infinite mode"), "{note}");
    assert_eq!(night().await.0, "", "said once");
    std::fs::write(&file, &listed).unwrap();
    assert!(night().await.0.contains("`syn:small:vision`"), "learned after all");

    // It works again, and then not: that is news.
    plan.lock().unwrap().has_infinite = true;
    let (note, asked) = night().await;
    assert_eq!((note.as_str(), asked.as_slice()), ("", &["infinite:small:vision".to_string()][..]));
    let (doctor, _) = karta(&["doctor"], "").await;
    assert!(!doctor.contains("infinite:small:vision"), "{doctor}");
    plan.lock().unwrap().has_infinite = false;
    assert!(night().await.0.contains("`syn:small:vision`"));

    // The same for the owner's messages and for memory search.
    let lists = before.replace("\"none\"", "\"e\"")
        + "[models.backup]\nmain = [\"m2\"]\nembedding = [\"e2\", \"built-in\"]\n";
    std::fs::write(&file, lists).unwrap();
    let (out, _) = karta(&["chat"], "hello\n").await;
    assert!(!out.contains("didn't answer"), "{out}");
    plan.lock().unwrap().broken = vec!["m", "e"];
    let (out, _) = karta(&["chat"], "hello\n").await;
    for part in [
        "Hello!",
        "`m` (main)",
        "`m2`",
        "`e` (memory search)",
        "`e2`",
        "not on your plan",
        "no such embeddings",
    ] {
        assert!(out.contains(part), "{part}: {out}");
    }
    let (doctor, _) = karta(&["doctor"], "").await;
    assert!(doctor.contains("memory search uses `e2`"), "{doctor}");
    // It is known by now, also after a restart.
    let (out, _) = karta(&["chat"], "hello\n").await;
    assert!(!out.contains("memory search"), "{out}");
    plan.lock().unwrap().broken = vec!["e", "e2"];
    let (out, _) = karta(&["chat"], "hello\n").await;
    assert!(out.contains("`built-in`"), "{out}");
}
