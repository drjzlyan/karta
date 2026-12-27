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
    /// Models that were asked.
    asked: Vec<String>,
}
type Shared = Arc<Mutex<Plan>>;

async fn chat(State(p): State<Shared>, Json(req): Json<Value>) -> Response {
    let model = req["model"].as_str().unwrap().to_string();
    let mut p = p.lock().unwrap();
    p.asked.push(model.clone());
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

#[tokio::test]
async fn another_model_helps_out_and_the_owner_knows() {
    let plan = Shared::default();
    let app = Router::new()
        .route("/v1/chat/completions", post(chat))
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
         [models]\nmain = \"m\"\nsmall = \"s\"\nbackground = \"infinite:small:vision\"\nembedding = \"none\"\n",
        ws.display()
    );
    std::fs::write(dir.path().join("home/config.toml"), config).unwrap();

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

    // It works again, and then not: that is news.
    plan.lock().unwrap().has_infinite = true;
    let (note, asked) = night().await;
    assert_eq!((note.as_str(), asked.as_slice()), ("", &["infinite:small:vision".to_string()][..]));
    let (doctor, _) = karta(&["doctor"], "").await;
    assert!(!doctor.contains("infinite:small:vision"), "{doctor}");
    plan.lock().unwrap().has_infinite = false;
    assert!(night().await.0.contains("`syn:small:vision`"));
}
