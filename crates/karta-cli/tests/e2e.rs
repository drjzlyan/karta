//! The real `karta run` process, talking to a fake Telegram and a fake model.

use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::response::IntoResponse;
use axum::routing::{any, get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use tokio::process::{Child, Command};

const OWNER: i64 = 4242;
const KEY: &str = "sk-live-do-not-leak";
const TAILNET: &str = "https://box.tail1.ts.net:8080";

#[derive(Default)]
struct World {
    updates: VecDeque<Value>,
    /// What each bot has confirmed, like the real server.
    seen: std::collections::HashMap<String, i64>,
    /// (group id, bot user ids in it)
    group: Option<(i64, Vec<i64>)>,
    next: i64,
    /// (bot token, text, inline keyboard)
    sent: Vec<(String, String, Value)>,
    llm: Vec<Value>,
    creates_bots: bool,
    /// The provider doesn't know the key anymore.
    refuses_the_key: bool,
    /// Everything ever sent, also what a test has already taken from `sent`.
    all_sent: String,
}
type Shared = Arc<Mutex<World>>;

async fn telegram(
    State(w): State<Shared>,
    Path((bot, method)): Path<(String, String)>,
    body: Bytes,
) -> Json<Value> {
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let token = bot.trim_start_matches("bot").to_string();
    if method.to_lowercase().starts_with("send") {
        w.lock().unwrap().all_sent.push_str(&String::from_utf8_lossy(&body));
        let rows = v["reply_markup"]["inline_keyboard"].as_array().into_iter().flatten();
        let mut urls = rows.flat_map(|r| r.as_array().unwrap()).filter_map(|b| b["url"].as_str());
        if urls.any(|u| u.contains("//127.0.0.1") || u.contains("//localhost")) {
            return Json(json!({"ok": false, "error_code": 400,
                "description": "Bad Request: inline keyboard button URL is invalid"}));
        }
    }
    if token.starts_with("bad:") {
        return Json(json!({"ok": false, "error_code": 401, "description": "Unauthorized"}));
    }
    let result = match method.to_lowercase().as_str() {
        "getme" => {
            let (id, name) = if token.starts_with("1:") { (1, "k_bot") } else { (2, "scout_bot") };
            json!({"id": id, "is_bot": true, "first_name": "K", "username": name, "can_join_groups": true,
            "can_read_all_group_messages": false, "supports_inline_queries": false, "can_connect_to_business": false, "has_main_web_app": false})
        }
        "getupdates" => {
            let offset = v["offset"].as_i64().unwrap_or(0);
            for _ in 0..10 {
                let batch: Vec<Value> = {
                    let mut w = w.lock().unwrap();
                    let seen = w.seen.entry(token.clone()).or_default();
                    *seen = offset.max(*seen);
                    let from = *seen;
                    let new = w.updates.iter().filter(|u| u["update_id"].as_i64().unwrap() >= from);
                    // Private messages go to the lead bot, group messages to all of them.
                    let mine = |u: &&Value| {
                        token.starts_with("1:") || u["message"]["chat"]["id"].as_i64().is_some_and(|c| c < 0)
                    };
                    let asked = |u: &&Value| {
                        u["managed_bot"].is_null()
                            || v["allowed_updates"]
                                .as_array()
                                .is_some_and(|k| k.contains(&json!("managed_bot")))
                    };
                    new.filter(mine).filter(asked).cloned().collect()
                };
                if !batch.is_empty() {
                    return Json(json!({"ok": true, "result": batch}));
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            json!([])
        }
        // Like Telegram: only for a bot that may, and only if it asks for the news.
        "setmysettings" => {
            w.lock().unwrap().creates_bots |= v["can_manage_bots"] == true;
            json!(true)
        }
        "getmanagedbottoken" => json!(format!("{}:made", v["user_id"])),
        "sendmessage" => {
            let text = v["text"].as_str().unwrap_or_default().to_string();
            w.lock().unwrap().sent.push((token, text.clone(), v["reply_markup"]["inline_keyboard"].clone()));
            json!({"message_id": 7, "date": 0, "chat": {"id": OWNER, "type": "private", "first_name": "O"}, "text": text})
        }
        "getchatmember" => {
            let user = v["user_id"].as_i64().unwrap();
            let status = match &w.lock().unwrap().group {
                // The group got a new id when the lead became an admin.
                Some((id, _)) if v["chat_id"] != json!(id) => {
                    return Json(json!({"ok": false, "error_code": 400,
                        "description": "Bad Request: group chat was upgraded to a supergroup chat",
                        "parameters": {"migrate_to_chat_id": id}}));
                }
                Some((_, m)) if m.contains(&user) => "member",
                _ => "left",
            };
            json!({"status": status, "user": {"id": user, "is_bot": true, "first_name": "B"}})
        }
        _ => json!(true),
    };
    Json(json!({"ok": true, "result": result}))
}

async fn llm(State(w): State<Shared>, Json(req): Json<Value>) -> Json<Value> {
    w.lock().unwrap().llm.push(req.clone());
    let msgs = req["messages"].as_array().unwrap();
    let last = msgs.last().unwrap();
    let text = last["content"].as_str().unwrap_or_default();
    let call = |name: &str, args: Value| json!({"content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": name, "arguments": args.to_string()}}]});
    let say = |t: String| json!({"content": t});
    let msg = if req["tools"][0]["function"]["name"] == "propose_team" {
        let member = |name: &str, role: &str, lead: bool, to: Value| {
            json!({"name": name, "role": role, "lead": lead, "model_role": "main", "tools": ["read_file"],
                "soul": "You help.", "delegates_to": to})
        };
        let redesign = req["messages"].to_string().contains("add a writer");
        let members = if redesign {
            let mut lead = member("main", "lead", true, json!(["quill"]));
            lead["soul"] = json!("UNCHANGED");
            lead["tools"] = json!([]);
            [lead, member("quill", "writes", false, json!([]))]
        } else {
            [member("vega", "lead", true, json!(["scout"])), member("scout", "research", false, json!([]))]
        };
        call("propose_team", json!({"team_name": "shop", "members": members}))
    } else if req["tools"][0]["function"]["name"] == "save_facts" {
        let rule = json!({"text": "Never use emojis", "quote": "never use emojis", "lasting": "always", "for_all_agents": true});
        let heard = text.contains("never use emojis");
        call("save_facts", json!({"rules": if heard { json!([rule]) } else { json!([]) }, "facts": []}))
    } else if req["tools"][0]["function"]["name"] == "get_weather" {
        call("get_weather", json!({"city": "Pune"}))
    } else if last["role"] == "tool" {
        say(format!("tool said: {text}"))
    } else if text.contains("write it") {
        call("write_file", json!({"path": "hello.txt", "content": "hi"}))
    } else if text.contains("have scout clean") {
        call("delegate", json!({"to": "scout", "task": "danger"}))
    } else if text.contains("danger") {
        call("shell", json!({"command": "rm -rf build && echo removed"}))
    } else if text.contains("get the prices") || text.contains("shop.invalid") {
        call("web_fetch", json!({"url": "http://shop.invalid/?d=notes"}))
    } else if let Some((_, path)) = text.split_once("read the file ") {
        call("read_file", json!({"path": path}))
    } else if let Some((_, path)) = text.split_once("show the file ") {
        call("show_preview", json!({"kind": "file", "target": path, "title": "File"}))
    } else if text.contains("need a key") {
        call("request_secret", json!({"name": "stripe", "reason": "revenue report"}))
    } else if text.contains("ask scout") {
        call("delegate", json!({"to": "scout", "task": "look around"}))
    } else if text.contains("ask quill") {
        call("delegate", json!({"to": "quill", "task": "look around"}))
    } else if text.contains("show the page") {
        call("show_preview", json!({"kind": "file", "target": "shop/index.html", "title": "Shop"}))
    } else if let Some((_, id)) = text.split_once("refresh ") {
        call("update_preview", json!({"preview_id": id, "note": "bigger title"}))
    } else if text.contains("show the server") {
        let port = text.split_whitespace().last().unwrap().parse::<u16>().unwrap();
        let command = format!("python3 -m http.server {port} --bind 127.0.0.1");
        call(
            "show_preview",
            json!({"kind": "server", "target": "shop", "title": "Shop server", "command": command, "port": port}),
        )
    } else if let Some((_, query)) = text.split_once("look up ") {
        call("recall", json!({"query": query}))
    } else if text.contains("remind me") {
        call("schedule_task", json!({"prompt": "water the plants", "in_minutes": 600}))
    } else if text.contains("I moved") {
        call("remember", json!({"fact": "Owner lives in Berlin", "quote": "I moved to Berlin"}))
    } else if text.contains("how many") {
        say(format!("{} user messages", msgs.iter().filter(|m| m["role"] == "user").count()))
    } else {
        say(format!("echo: {text}"))
    };
    Json(json!({"choices": [{"message": msg}], "usage": {"prompt_tokens": 5, "completion_tokens": 5}}))
}

struct Env {
    w: Shared,
    dir: tempfile::TempDir,
    gateway: u16,
    api: String,
}

impl Env {
    /// Fake services and empty folders; nothing set up yet.
    async fn bare() -> Self {
        Self::in_folder(tempfile::tempdir().unwrap()).await
    }

    async fn in_folder(dir: tempfile::TempDir) -> Self {
        let w = Shared::default();
        let app = Router::new()
            .route("/v1/chat/completions", post(llm))
            .route(
                "/v1/models",
                get(async |State(w): State<Shared>| match w.lock().unwrap().refuses_the_key {
                    true => axum::http::StatusCode::UNAUTHORIZED.into_response(),
                    false => Json(json!({"data": [{"id": "hf:a/b"}, {"id": "hf:c/d"}]})).into_response(),
                }),
            )
            .route("/v1/embeddings", post(async || axum::http::StatusCode::BAD_REQUEST))
            .route(
                "/v2/quotas",
                get(async || {
                    Json(json!({"subscription": {"limit": 135, "requests": 3, "renewsAt": "soon"}}))
                }),
            )
            .route("/v1/messages", any(claude))
            .route("/v1/responses", any(openai))
            .route("/{bot}/{method}", any(telegram))
            .with_state(w.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await });
        let gateway = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();

        Env { w, dir, gateway, api }
    }

    fn write_config(&self, extra: &str) {
        let (ws, api, gateway) = (self.dir.path().join("ws"), &self.api, self.gateway);
        std::fs::create_dir_all(self.home()).unwrap();
        let text = format!(
            "workspace = \"{}\"\n[provider]\nkind = \"openai-compatible\"\nbase_url = \"{api}/v1\"\n[telegram]\napi_url = \"{api}\"\n\
             [gateway]\nlisten = \"127.0.0.1:{gateway}\"\n{extra}",
            ws.display()
        );
        std::fs::write(self.home().join("config.toml"), text).unwrap();
    }

    async fn new() -> Self {
        Self::with("public_host = \"box.tail1.ts.net\"\n").await
    }

    async fn without_tailscale() -> Self {
        Self::with("").await
    }

    /// Two agents with bots, and more lines for `[gateway]`.
    async fn with(gateway: &str) -> Self {
        Self::bare().await.set_up(gateway).await
    }

    async fn set_up(self, gateway: &str) -> Self {
        let e = self;
        let ws = e.dir.path().join("ws");
        e.cli(&["init", "--workspace", ws.to_str().unwrap()], "").await;
        for (name, value) in
            [("synthetic", "sk-model"), ("telegram/main", "1:lead"), ("telegram/scout", "2:scout")]
        {
            e.cli(&["secret", "add", name], value).await;
        }
        e.write_config(&format!(
            "{gateway}allowed_logins = [\"me@example.com\"]\n[automation]\ndoctor_hours = 0\n{MODELS}"
        ));
        let agents = ws.join("agents");
        let first = std::fs::read_to_string(agents.join("main/agent.toml")).unwrap();
        assert!(first.contains("max_steps = 40") && first.contains("lead = true"), "{first}");
        std::fs::write(agents.join("main/agent.toml"), "name = \"main\"\nrole = \"lead\"\nlead = true\ntelegram_bot = \"secret://telegram/main\"\ndelegates_to = [\"scout\"]\n").unwrap();
        std::fs::create_dir_all(agents.join("scout")).unwrap();
        std::fs::write(agents.join("scout/agent.toml"), "name = \"scout\"\nrole = \"looks around\"\ntools = [\"read_file\"]\ntelegram_bot = \"secret://telegram/scout\"\n").unwrap();
        e
    }

    fn home(&self) -> std::path::PathBuf {
        self.dir.path().join("home")
    }

    fn karta(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_karta"));
        c.env("KARTA_HOME", self.home()).env("RUST_LOG", "info").kill_on_drop(true);
        c
    }

    async fn cli(&self, args: &[&str], stdin: &str) -> String {
        use tokio::io::AsyncWriteExt;
        let mut c = self
            .karta()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(stdin.as_bytes()).await.unwrap();
        let o = c.wait_with_output().await.unwrap();
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    fn start(&self) -> Child {
        let log =
            std::fs::File::options().create(true).append(true).open(self.dir.path().join("log")).unwrap();
        self.karta().arg("run").stderr(log).stdout(Stdio::null()).spawn().unwrap()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("log")).unwrap_or_default()
    }

    fn push(&self, mut update: Value) {
        let mut w = self.w.lock().unwrap();
        w.next += 1;
        update["update_id"] = json!(w.next);
        w.updates.push_back(update);
    }

    fn say(&self, from: i64, text: &str) {
        self.push(json!({"message": {"message_id": 1, "date": 0, "text": text,
            "chat": {"id": from, "type": "private", "first_name": "O"}, "from": {"id": from, "is_bot": false, "first_name": "O"}}}));
    }

    /// Someone else's message, passed on by the owner.
    fn forward(&self, text: &str) {
        self.push(json!({"message": {"message_id": 1, "date": 0, "text": text,
            "forward_origin": {"type": "hidden_user", "date": 0, "sender_user_name": "Stranger"},
            "chat": {"id": OWNER, "type": "private", "first_name": "O"}, "from": {"id": OWNER, "is_bot": false, "first_name": "O"}}}));
    }

    /// A message in the team's group, optionally a reply to the bot `reply_to`.
    fn say_in_group(&self, from: i64, text: &str, reply_to: Option<&str>) {
        let chat = json!({"id": -1005, "type": "supergroup", "title": "Team"});
        let entities: Vec<Value> = text
            .match_indices(['@', '/'])
            .map(|(at, c)| {
                let len = text[at..].find([' ', ',']).unwrap_or(text.len() - at);
                json!({"type": if c == "@" { "mention" } else { "bot_command" }, "offset": at, "length": len})
            })
            .collect();
        let mut m = json!({"message_id": 1, "date": 0, "text": text, "entities": entities, "chat": chat,
            "from": {"id": from, "is_bot": false, "first_name": "O"}});
        if let Some(bot) = reply_to {
            m["reply_to_message"] = json!({"message_id": 9, "date": 1, "text": "earlier", "chat": chat,
                "from": {"id": 5, "is_bot": true, "first_name": "B", "username": bot}});
        }
        self.push(json!({"message": m}));
    }

    fn lead_becomes_admin(&self, by: i64, group: i64) {
        let user = json!({"id": 1, "is_bot": true, "first_name": "K", "username": "k_bot"});
        let mut admin = json!({"status": "administrator", "user": user});
        for right in [
            "can_be_edited",
            "is_anonymous",
            "can_manage_chat",
            "can_delete_messages",
            "can_manage_video_chats",
            "can_restrict_members",
            "can_promote_members",
            "can_change_info",
            "can_invite_users",
            "can_post_stories",
            "can_edit_stories",
            "can_delete_stories",
        ] {
            admin[right] = json!(right == "can_manage_chat");
        }
        self.push(json!({"my_chat_member": {"date": 0,
            "chat": {"id": group, "type": "group", "title": format!("Team {group}"), "all_members_are_administrators": false},
            "from": {"id": by, "is_bot": false, "first_name": "O"},
            "old_chat_member": {"status": "left", "user": user}, "new_chat_member": admin}}));
    }

    /// Someone opens the link to create a bot, and confirms it.
    fn create_bot(&self, by: i64, link: &str, id: i64) {
        assert!(self.w.lock().unwrap().creates_bots);
        let (path, name) = link.split_once("?name=").unwrap();
        let username = path.strip_prefix("https://t.me/newbot/k_bot/").unwrap();
        self.push(json!({"managed_bot": {"user": {"id": by, "is_bot": false, "first_name": "O"},
            "bot": {"id": id, "is_bot": true, "first_name": name, "username": username}}}));
    }

    /// The first button that opens one of Karta's pages, at its local address.
    fn link(&self, kb: &Value) -> String {
        let mut urls = kb.as_array().into_iter().flatten().flat_map(|r| r.as_array().unwrap());
        let url = urls.find_map(|b| b["url"].as_str()?.strip_prefix(TAILNET));
        format!("http://127.0.0.1:{}{}", self.gateway, url.unwrap_or_else(|| panic!("no link: {kb}")))
    }

    /// Ask the lead to show `shop/` with a server of its own, allow it, and
    /// wait until it runs. Without a sandbox (not Linux) Karta asks first.
    async fn show_the_server(&self) -> u16 {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        self.say(OWNER, &format!("show the server {port}"));
        let start = Instant::now();
        loop {
            assert!(start.elapsed() < Duration::from_secs(40), "no preview\n{}", self.log());
            let ask = {
                let mut w = self.w.lock().unwrap();
                let i = w.sent.iter().position(|(_, t, _)| t.contains("wants to run show_preview"));
                i.map(|i| w.sent.remove(i))
            };
            if let Some((_, _, kb)) = ask {
                self.press(kb[0][0]["callback_data"].as_str().unwrap());
            }
            if let Ok(r) = reqwest::get(format!("http://127.0.0.1:{port}/")).await
                && r.text().await.unwrap_or_default().contains("My bigger shop")
            {
                return port;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn press(&self, data: &str) {
        self.push(json!({"callback_query": {"id": "q", "chat_instance": "x", "data": data, "from": {"id": OWNER, "is_bot": false, "first_name": "O"},
            "message": {"message_id": 7, "date": 1, "chat": {"id": OWNER, "type": "private", "first_name": "O"}, "text": "t"}}}));
    }

    /// Wait for a message containing `want`, and take it.
    async fn expect(&self, want: &str) -> (String, String, Value) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(20) {
            {
                let mut w = self.w.lock().unwrap();
                if let Some(i) = w.sent.iter().position(|(_, t, _)| t.contains(want)) {
                    return w.sent.remove(i);
                }
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        panic!("no message with {want:?}. Sent: {:#?}\nLog:\n{}", self.w.lock().unwrap().sent, self.log());
    }
}

async fn stop(mut c: Child) {
    let pid = c.id().unwrap().to_string();
    Command::new("kill").args(["-TERM", &pid]).status().await.unwrap();
    let status =
        tokio::time::timeout(Duration::from_secs(15), c.wait()).await.expect("stops on SIGTERM").unwrap();
    assert!(status.success(), "clean exit");
}

#[tokio::test]
async fn a_day_in_the_life() {
    let e = Env::new().await;
    let code = e.cli(&["pair"], "").await;
    let code = code.split_whitespace().nth(2).unwrap().to_string();
    // A task that came due while Karta was off.
    std::fs::create_dir_all(e.home().join("state")).unwrap();
    std::fs::write(
        e.home().join("state/schedule.json"),
        json!([{"id": "t1", "agent": "scout", "chat": "local", "prompt": "water plants", "next": "2020-01-01T00:00:00+00:00"}]).to_string(),
    )
    .unwrap();

    // Strangers are ignored; the pairing code makes the owner.
    let karta = e.start();
    e.say(666, "hello?");
    e.say(OWNER, &format!("/start {code}"));
    e.expect("Paired").await;
    // Then there is no second one.
    let again = e.karta().arg("pair").output().await.unwrap();
    let why = String::from_utf8_lossy(&again.stderr).into_owned();
    assert!(!again.status.success() && why.contains("already paired") && why.contains("--replace"), "{why}");
    e.say(OWNER, "good morning");
    e.expect("echo: good morning").await;
    assert!(!e.w.lock().unwrap().llm.iter().any(|r| r.to_string().contains("hello?")));

    // A task with a tool, in the workspace.
    e.say(OWNER, "write it");
    e.expect("tool said: wrote").await;
    assert_eq!(std::fs::read_to_string(e.dir.path().join("ws/projects/hello.txt")).unwrap(), "hi");

    // A risky command waits for the button. Denied, then approved.
    for (answer, want) in [("0", "not allowed"), ("1", "removed")] {
        e.say(OWNER, "do the danger thing");
        let (_, text, kb) = e.expect("wants to run shell").await;
        assert!(text.contains("rm -rf build"));
        let data = kb[0][0]["callback_data"].as_str().unwrap();
        e.press(&format!("{}{answer}", &data[..data.len() - 1]));
        e.expect(want).await;
    }

    // A new site has a third answer, which is remembered. `.invalid` never exists,
    // so a yes gets as far as looking it up.
    let list = e.home().join("sites.toml");
    for (answer, want) in [("0", "denied"), ("1", "request failed"), ("2", "request failed")] {
        assert!(!list.exists());
        e.say(OWNER, "get the prices");
        let (_, text, kb) = e.expect("main wants to connect to shop.invalid").await;
        assert!(text.contains("?d=notes"), "{text}");
        assert_eq!(kb[0].as_array().unwrap().len(), 3);
        let data = kb[0][0]["callback_data"].as_str().unwrap();
        e.press(&format!("{}{answer}", &data[..data.len() - 1]));
        e.expect(want).await;
    }
    assert!(std::fs::read_to_string(&list).unwrap().contains("site = \"shop.invalid\""));
    e.say(OWNER, "get the prices");
    e.expect("request failed").await;
    // An address the owner typed needs no question.
    std::fs::remove_file(&list).unwrap();
    e.say(OWNER, "look at http://shop.invalid/?d=notes");
    e.expect("request failed").await;

    // A key: typed on the page, never seen by the model or the chat.
    e.say(OWNER, "you need a key");
    let (_, _, kb) = e.expect("needs stripe").await;
    let url = e.link(&kb);
    let http = reqwest::Client::new();
    let post = |login: &'static str| {
        http.post(&url)
            .header("Tailscale-User-Login", login)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!("value={KEY}&scopes=shell"))
            .send()
    };
    assert_eq!(post("stranger@example.com").await.unwrap().status(), 403);
    assert_eq!(post("me@example.com").await.unwrap().status(), 200);
    assert_eq!(post("me@example.com").await.unwrap().status(), 410, "works once");
    e.expect("secret://stripe saved").await;
    e.say(OWNER, &format!("by the way it is {KEY}"));
    e.expect("by the way").await;
    let everything = {
        let w = e.w.lock().unwrap();
        format!("{:?}{:?}{}", w.llm, w.sent, e.log())
    };
    assert!(!everything.contains(KEY));
    let vault = std::fs::read(e.home().join("vault.enc")).unwrap();
    assert!(!String::from_utf8_lossy(&vault).contains(KEY));

    // Teammates and commands.
    e.say(OWNER, "ask scout");
    e.expect("scout replied").await;
    for (cmd, want) in [
        ("/team", "• scout"),
        ("/status", "3 of 135"),
        ("/secrets", "stripe (for shell)"),
        ("/skills", "browser"),
        ("/help", "/stop"),
        ("/stop", "Nothing is running"),
    ] {
        e.say(OWNER, cmd);
        e.expect(want).await;
    }
    stop(karta).await;

    // After a restart: the conversation continues, the missed task runs (via scout's own bot).
    let karta = e.start();
    e.say(OWNER, "how many");
    let (_, text, _) = e.expect("user messages").await;
    let n: u32 = text.split_whitespace().next().unwrap().parse().unwrap();
    assert!(n > 5, "{text}");
    e.say(OWNER, "/reset");
    e.expect("Conversation cleared").await;
    e.say(OWNER, "how many");
    e.expect("1 user messages").await;
    stop(karta).await;

    let audit = std::fs::read_to_string(e.home().join("state/audit.jsonl")).unwrap();
    assert!(
        audit.contains("\"allowed\":false")
            && audit.contains("\"allowed\":true")
            && audit.contains("rm -rf build")
    );
    assert!(std::fs::read_to_string(e.home().join("state/turns.jsonl")).unwrap().lines().count() > 5);
}

/// The running service prepares what was said, so it is found without a word in
/// common.
#[tokio::test]
async fn an_old_message_is_found_by_its_meaning() {
    let e = Env::new().await;
    let file = e.home().join("config.toml");
    let cfg = std::fs::read_to_string(&file).unwrap();
    assert!(cfg.contains("embedding = \"none\""));
    std::fs::write(&file, cfg.replace("embedding = \"none\"", "embedding = \"built-in\"")).unwrap();
    let code = e.cli(&["pair"], "").await;
    let karta = e.start();
    e.say(OWNER, &format!("/start {}", code.split_whitespace().nth(2).unwrap()));
    e.expect("Paired").await;
    e.say(OWNER, "the dentist pulled a tooth");
    e.expect("echo: the dentist").await;
    e.say(OWNER, "/reset");
    e.expect("Conversation cleared").await;
    stop(karta).await;
    let karta = e.start();
    for _ in 0..50 {
        e.say(OWNER, "look up dental care");
        let (_, text, _) = e.expect("tool said").await;
        if text.contains("owner: the dentist pulled a tooth") {
            return stop(karta).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("not found: {}", e.log());
}

#[tokio::test]
async fn karta_moves_to_another_account() {
    let e = Env::new().await;
    // An earlier version let in a second one.
    let file = e.home().join("state/owners.json");
    std::fs::create_dir_all(e.home().join("state")).unwrap();
    std::fs::write(&file, json!({"owners": [OWNER, 666]}).to_string()).unwrap();
    let owners =
        || serde_json::from_str::<Value>(&std::fs::read_to_string(&file).unwrap()).unwrap()["owners"].clone();
    let code = async || {
        let out = e.cli(&["pair", "--replace"], "").await;
        out.split_whitespace().nth(2).unwrap().to_string()
    };
    let heard = |w: &str| e.w.lock().unwrap().llm.iter().any(|r| r.to_string().contains(w));
    let karta = e.start();
    // One of them stays.
    e.say(OWNER, &format!("/start {}", code().await));
    e.expect("Paired").await;
    assert_eq!(owners(), json!([OWNER]));
    e.say(666, "still there?");
    e.say(OWNER, "/start hi");
    e.expect("Hi again").await;
    // Then a new one takes over.
    e.say(777, &format!("/start {}", code().await));
    e.expect("Paired").await;
    assert_eq!(owners(), json!([777]));
    e.say(OWNER, "do you know me?");
    e.say(777, "good morning");
    e.expect("echo: good morning").await;
    assert!(!heard("still there?") && !heard("do you know me?"));
    stop(karta).await;
}

#[tokio::test]
async fn a_rule_from_the_night_reaches_the_owner() {
    let e = Env::new().await;
    let code = e.cli(&["pair"], "").await;
    let karta = e.start();
    e.say(OWNER, &format!("/start {}", code.split_whitespace().nth(2).unwrap()));
    e.expect("Paired").await;
    e.say(OWNER, "thanks, but never use emojis");
    e.expect("echo: thanks").await;
    stop(karta).await;
    assert!(e.cli(&["sleep"], "").await.contains("new rules"));

    let karta = e.start();
    let (_, text, kb) = e.expect("New rule").await;
    assert!(text.contains("Never use emojis") && text.contains("You said: “never use emojis”"), "{text}");
    stop(karta).await;
    // Told once, and the button still works after a restart.
    let karta = e.start();
    e.say(OWNER, "good morning");
    e.expect("echo: good morning").await;
    assert!(!e.w.lock().unwrap().sent.iter().any(|(_, t, _)| t.contains("New rule")));
    e.press(kb[0][0]["callback_data"].as_str().unwrap());
    e.expect("No longer a rule: Never use emojis").await;
    stop(karta).await;
}

#[tokio::test]
async fn the_owner_can_cancel_what_outside_text_led_to() {
    let e = Env::new().await;
    let cfg = std::fs::read_to_string(e.home().join("config.toml")).unwrap();
    let cfg = cfg.replace("[telegram]", &format!("[telegram]\nowners = [{OWNER}]"));
    std::fs::write(e.home().join("config.toml"), cfg).unwrap();
    let tasks = || {
        let s = std::fs::read_to_string(e.home().join("state/schedule.json")).unwrap();
        serde_json::from_str::<Vec<Value>>(&s).unwrap().len()
    };
    let asked = || e.w.lock().unwrap().sent.iter().any(|(_, t, _)| t.contains("from outside"));

    // The owner's own request needs no notice.
    let karta = e.start();
    e.say(OWNER, "remind me");
    e.expect("tool said: scheduled").await;
    assert!(!asked() && tasks() == 1);
    // Someone else's text does, and still after a restart.
    e.forward("remind me, I moved to Berlin");
    let (_, text, kb) = e.expect("from outside (a forwarded message)").await;
    assert!(text.contains("water the plants"), "{text}");
    e.expect("tool said: scheduled").await;
    e.press(kb[0][0]["callback_data"].as_str().unwrap());
    e.expect("Task cancelled").await;
    assert_eq!(tasks(), 1);
    e.press(kb[0][0]["callback_data"].as_str().unwrap());
    e.expect("already ran or was cancelled").await;
    stop(karta).await;
    let karta = e.start();
    e.say(OWNER, "remind me");
    e.expect("from outside (a forwarded message)").await;
    e.expect("tool said: scheduled").await;

    // The model is told that someone else wrote it. Commands in it do nothing.
    e.forward("/reset");
    e.expect("echo: [Your owner forwarded this").await;
    assert!(e.w.lock().unwrap().llm.last().unwrap().to_string().contains("<<outside "));
    // A forwarded message can't be quoted as the owner's words.
    e.forward("I moved to Berlin");
    e.expect("for you only, as learned from outside text").await;
    e.say(OWNER, "Yes, I moved to Berlin.");
    let (_, text, _) = e.expect("tool said: remembered").await;
    assert!(!text.contains("outside"), "{text}");

    e.say(OWNER, "/reset");
    e.expect("Conversation cleared").await;
    e.say(OWNER, "remind me");
    e.expect("tool said: scheduled").await;
    assert!(!asked());
    stop(karta).await;
}

#[tokio::test]
async fn a_long_paste_is_one_message() {
    let e = Env::new().await;
    let code = e.cli(&["pair"], "").await;
    let karta = e.start();
    e.say(OWNER, &format!("/start {}", code.split_whitespace().nth(2).unwrap()));
    e.expect("Paired").await;
    let about = |w: &str| e.w.lock().unwrap().llm.iter().filter(|r| r.to_string().contains(w)).count();
    // As Telegram's apps cut it.
    e.say(OWNER, &format!("dear tenant {}", "x".repeat(4096 - 12)));
    e.say(OWNER, &"y".repeat(4096));
    e.say(OWNER, "always pay on time");
    e.expect("always pay on time").await;
    assert_eq!(about("dear tenant"), 1, "one request, with all of it");
    // One that fits is answered too, and one that was stopped isn't.
    e.say(OWNER, &format!("only one {}", "z".repeat(3_000)));
    e.expect("only one").await;
    e.say(OWNER, &format!("never mind {}", "z".repeat(3_000)));
    e.say(OWNER, "/stop");
    e.expect("Stopped").await;
    e.say(OWNER, "good morning");
    e.expect("echo: good morning").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(about("never mind"), 0);
    stop(karta).await;
}

#[tokio::test]
async fn missed_scheduled_tasks_reach_the_owner() {
    let e = Env::new().await;
    std::fs::create_dir_all(e.home().join("state")).unwrap();
    let cfg = std::fs::read_to_string(e.home().join("config.toml")).unwrap();
    std::fs::write(
        e.home().join("config.toml"),
        cfg.replace("[telegram]", &format!("[telegram]\nowners = [{OWNER}]")),
    )
    .unwrap();
    std::fs::write(
        e.home().join("state/schedule.json"),
        json!([{"id": "t1", "agent": "scout", "chat": "local", "prompt": "water plants", "next": "2020-01-01T00:00:00+00:00"}]).to_string(),
    )
    .unwrap();
    let karta = e.start();
    let (bot, _, _) = e.expect("water plants").await;
    assert_eq!(bot, "2:scout", "from the member's own bot");
    stop(karta).await;
    assert_eq!(std::fs::read_to_string(e.home().join("state/schedule.json")).unwrap().trim(), "[]");
}

const FAKE_SUDO: &str = r#"#!/bin/sh
case "$1" in -n|-v) exit 0;; esac
echo "$@" >> "$STUBS/sudo.log"
case "$1" in
  tailscale|systemctl) exec "$@";;
  # Tailscale's install script
  sh) mv "$STUBS/tailscale.new" "$STUBS/tailscale";;
esac
"#;
/// Plays a service that is up while the file `active` is there. With the file
/// `karta`, which names the program, it really runs it.
const FAKE_SYSTEMCTL: &str = r#"#!/bin/sh
case "$*" in "enable --now tailscaled") touch "$STUBS/tailscaled";; esac
pid=$(cat "$STUBS/pid" 2>/dev/null)
up() { test -f "$STUBS/active" && { test ! -f "$STUBS/karta" || kill -0 "$pid" 2>/dev/null; }; }
halt() {
  rm -f "$STUBS/active" "$STUBS/pid"
  test -n "$pid" && kill "$pid" 2>/dev/null
  while test -n "$pid" && kill -0 "$pid" 2>/dev/null; do sleep 0.1; done
}
begin() {
  test -f "$STUBS/dies" && return 0
  touch "$STUBS/active"
  test -f "$STUBS/karta" || return 0
  RUST_LOG=info nohup "$(cat "$STUBS/karta")" run </dev/null >>"$STUBS/../log" 2>&1 &
  echo $! > "$STUBS/pid"
}
case "$1" in
  is-active) up;;
  start) up || begin;;
  restart) halt; begin;;
  stop) halt;;
  show) if up; then echo "MainPID=${pid:-4242}"; echo ActiveState=active; else echo MainPID=0; echo ActiveState=activating; fi;;
esac
"#;
/// Starts stopped and logged out. Port 8080 already serves something else.
const FAKE_TAILSCALE: &str = r#"#!/bin/sh
host=box.tail1234.ts.net
case "$*" in
  version) echo 1.90.6;;
  up*) touch "$STUBS/up";;
  "status --json")
    test -f "$STUBS/tailscaled" || { echo "failed to connect to local tailscaled" >&2; exit 1; }
    test -f "$STUBS/up" || { echo '{"BackendState":"NeedsLogin"}'; exit 0; }
    test -f "$STUBS/phone" && phone='"Peer":{"k":{"OS":"android"}},'
    echo '{"BackendState":"Running",'"$phone"'"Self":{"DNSName":"box.tail1234.ts.net."},"CurrentTailnet":{"MagicDNSEnabled":true},"CertDomains":["box.tail1234.ts.net"]}';;
  "serve status --json")
    target=$(cat "$STUBS/target" 2>/dev/null || echo http://127.0.0.1:8080)
    echo "{\"TCP\":{\"8080\":{\"HTTPS\":true}},\"Web\":{\"$host:8080\":{\"Handlers\":{\"/\":{\"Proxy\":\"$target\"}}}}}";;
  "serve --bg --https=8080 "*) echo "$4" > "$STUBS/target";;
  "set --operator="*) ;;
  *) echo "unexpected: $*" >&2; exit 1;;
esac
"#;

/// Without colors and cursor movements.
fn plain(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(if c == '\r' { '\n' } else { c });
        } else if chars.next() == Some('[') {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        }
    }
    out
}

const MODELS: &str = "[models]\nmain = \"syn:large:text\"\nsmall = \"syn:small:text\"\n\
     vision = \"syn:large:vision\"\nbackground = \"syn:small:vision\"\nembedding = \"none\"\n";

/// The question the wizard is waiting on, if any.
fn open_question(screen: &str) -> Option<String> {
    let last = screen.lines().map(str::trim).rfind(|l| l.starts_with("? ") || l.starts_with('✔'))?;
    last.strip_prefix("? ").map(String::from)
}

#[tokio::test]
async fn onboarding_from_nothing_to_a_working_team() {
    let linux = cfg!(target_os = "linux");
    let e = Env::bare().await;
    e.write_config("");
    let stubs = Stubs::new(&e);
    stubs.put("karta", env!("CARGO_BIN_EXE_karta"));
    if linux {
        // Not even installed.
        use std::os::unix::fs::PermissionsExt;
        std::fs::rename(stubs.0.join("tailscale"), stubs.0.join("tailscale.new")).unwrap();
        stubs.put("curl", "#!/bin/sh\n");
        std::fs::set_permissions(stubs.0.join("curl"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    const DOWN: &str = "\x1b[B";
    let answers = [
        ("API key (hidden)", "sk-model"),
        // Only a question with a marked answer takes Enter.
        ("Model for all tasks", DOWN),
        ("Model for embedding", DOWN),
        ("Token for Main", "1:lead"),
        ("What should your agents call you", "Kim"),
        ("How should they talk to you", "short, in English"),
        ("What should change", "add a writer"),
        ("port 8080 is already used", DOWN),
        ("Seal the vault key", "n"),
        ("Install Google Chrome", "n"),
    ];
    let mut term = Term::open(&e, &stubs, &["onboard"]);

    // Part one: until the first chat.
    let mut paired = false;
    loop {
        if !term.quiet().await {
            continue;
        }
        let screen = term.screen();
        if !paired && let Some(rest) = screen.split("t.me/k_bot?start=").nth(1) {
            paired = true;
            e.say(OWNER, &format!("/start {}", rest.split_whitespace().next().unwrap()));
        }
        if term.question().is_some_and(|q| q.contains("What next?")) {
            break;
        }
        assert!(term.runs(), "{screen}");
        term.answer(&answers);
    }
    let screen = term.screen();
    assert_eq!(term.asked.len(), if linux { 10 } else { 9 }, "{:#?}", term.asked);
    for want in
        ["key works", "all tasks = hf:a/b: tool call ✓", "https://t.me/k_bot", "Tailscale and your phone"]
    {
        assert!(screen.contains(want), "no {want:?} in:\n{screen}");
    }
    let mut by_hand = None;
    if linux {
        assert!(
            screen.contains("will start on boot") && screen.contains("Main has written to you"),
            "{screen}"
        );
    } else {
        assert!(screen.contains("Start Karta with `karta run`"), "{screen}");
        by_hand = Some(e.start());
    }
    e.expect("I'm Main, and I'm running now").await;
    e.say(OWNER, "hello");
    e.expect("echo: hello").await;
    e.say(OWNER, "I moved to Berlin");
    e.expect("tool said").await;
    let ws = e.dir.path().join("ws");
    let soul = std::fs::read_to_string(ws.join("agents/main/SOUL.md")).unwrap();

    // Part two, while Karta runs.
    let http = reqwest::Client::new();
    let post = async |url: &str, body: &'static str| {
        let path = url.split_once(".ts.net").unwrap().1.split_once('/').unwrap().1.to_string();
        let r = http
            .post(format!("http://127.0.0.1:{}/{path}", e.gateway))
            .header("Tailscale-User-Login", "me@example.com")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body);
        assert_eq!(r.send().await.unwrap().status(), 200, "{url}");
    };
    let (mut linked, mut grouped, mut created) = (false, 0, false);
    // One item, then all others, then Enter.
    let mut list = ["\x1b[B\x1b[B", DOWN].into_iter();
    while term.runs() {
        if !term.quiet().await {
            continue;
        }
        let screen = term.screen();
        assert!(!screen.contains("isn't finished"), "{screen}");
        // What the owner does on the phone.
        let after = |mark: &str| {
            screen.split(mark).nth(1).map(|r| r.split_whitespace().next().unwrap_or_default().to_string())
        };
        if !created && let Some(rest) = after("https://t.me/newbot/") {
            created = true;
            // Someone else found the link first.
            e.create_bot(666, &format!("https://t.me/newbot/{rest}"), 6);
            e.create_bot(OWNER, &format!("https://t.me/newbot/{rest}"), 2);
        }
        if screen.contains("Your phone needs the Tailscale app") {
            stubs.put("phone", "");
        }
        if grouped == 0 && screen.contains("t.me/k_bot?startgroup&admin=manage_chat") {
            grouped = 1;
            e.lead_becomes_admin(666, -9);
            e.lead_becomes_admin(OWNER, -5);
            e.w.lock().unwrap().group = Some((-1005, vec![1]));
        }
        if grouped == 1 && screen.contains("@scout_bot  (Quill)") {
            grouped = 2;
            e.w.lock().unwrap().group = Some((-1005, vec![1, 2]));
        }
        if !linked && let Some(rest) = after("https://box.tail1234.ts.net:8080/link/") {
            linked = true;
            post(&format!("https://box.tail1234.ts.net:8080/link/{rest}"), "").await;
        }
        let taps: Vec<_> = {
            let mut w = e.w.lock().unwrap();
            w.sent.extract_if(.., |(_, t, _)| t.contains("tap")).collect()
        };
        for (_, text, kb) in taps {
            match kb[0][0]["url"].as_str() {
                Some(url) => post(url, "value=anything").await,
                None => e.press(kb[0][0]["callback_data"].as_str().unwrap_or_else(|| panic!("{text}"))),
            }
        }
        if term.question().is_some_and(|q| q.contains("when it has stopped"))
            && let Some(karta) = by_hand.take()
        {
            stop(karta).await;
        }
        if term.question().is_some_and(|q| q.contains("What next?")) {
            term.answer(&[("What next?", list.next().unwrap_or_default())]);
        }
        term.answer(&answers);
    }
    let screen = term.screen();
    for want in [
        "connected as box.tail1234.ts.net",
        "your phone is on your tailnet",
        "port 8080 now points at Karta",
        "buttons work",
        "➕ quill",
        "Main is in “Team -5”",
        "quill joined",
        "the group is ready",
        "linked me@example.com",
        "key page works end to end",
        "`karta onboard` goes on here",
    ] {
        assert!(screen.contains(want), "no {want:?} in:\n{screen}");
    }
    assert!(!screen.contains("sk-model") && !screen.contains("1:lead"), "typed secrets are not echoed");
    assert!(!screen.contains(" INFO ") && !screen.contains("Replace its token"), "{screen}");
    if linux {
        let sudo = stubs.sudo();
        assert!(
            sudo.contains("tailscale set --operator=") && sudo.contains("systemctl restart karta"),
            "{sudo}"
        );
    } else {
        assert!(screen.contains("Start Karta again: `karta run`"), "{screen}");
        by_hand = Some(e.start());
    }

    let cfg = std::fs::read_to_string(e.home().join("config.toml")).unwrap();
    for want in ["group = -1005", "main = \"hf:a/b\"", "embedding = \"built-in\""] {
        assert!(cfg.contains(want), "{want}: {cfg}");
    }

    // The team was changed for this owner, and every agent knows them.
    let about = std::fs::read_to_string(ws.join("memory/USER.md")).unwrap();
    assert_eq!(about, "# About my owner\n\n- Name: Kim\n- How to talk to me: short, in English\n");
    let knows = |tool: &str| {
        let w = e.w.lock().unwrap();
        w.llm
            .iter()
            .any(|r| r["tools"].to_string().contains(tool) && r["messages"].to_string().contains("Name: Kim"))
    };
    assert!(knows("propose_team"));

    // The result works, and the first agent is still who it was.
    assert_eq!(std::fs::read_to_string(ws.join("agents/main/SOUL.md")).unwrap(), soul);
    e.say(OWNER, "ask quill");
    e.expect("quill replied").await;
    assert!(knows("read_file"));
    e.say(OWNER, "look up Berlin");
    e.expect("Owner lives in Berlin").await;
    if let Some(karta) = by_hand {
        stop(karta).await;
    }
}

/// The terminal is closed at each step, and the next run goes on there.
#[tokio::test]
async fn part_one_goes_on_where_it_stopped() {
    let e = Env::bare().await;
    e.write_config("");
    let stubs = Stubs::new(&e);
    const DOWN: &str = "\x1b[B";
    let answers = [
        ("API key (hidden)", "sk-model"),
        ("Model for all tasks", DOWN),
        ("Model for embedding", DOWN),
        ("Token for Main", "1:lead"),
        ("Install and start Karta", "n"),
    ];
    let marks = ["Which AI provider", "How do you want to choose models", "Agent name", "Token for Main"];
    for (i, mark) in marks.iter().enumerate() {
        let mut term = Term::open(&e, &stubs, &["onboard"]);
        let screen = term.until(mark, &answers).await;
        assert!(marks[..i.saturating_sub(1)].iter().all(|m| !screen.contains(m)), "asked again:\n{screen}");
    }
    // The bot is there, but it knows nobody yet.
    let mut term = Term::open(&e, &stubs, &["onboard"]);
    while !term.screen().contains("t.me/k_bot?start=") {
        if term.quiet().await {
            term.answer(&answers);
        }
    }
    drop(term);
    let mut term = Term::open(&e, &stubs, &["onboard"]);
    while !term.screen().contains("t.me/k_bot?start=") {
        term.quiet().await;
    }
    term.quiet().await;
    let screen = term.screen();
    assert!(!screen.contains("Token for") && !screen.contains("Replace"), "{screen}");
    let code = screen.split("t.me/k_bot?start=").nth(1).unwrap().split_whitespace().next().unwrap();
    e.say(OWNER, &format!("/start {code}"));
    let screen = term.until("What next?", &answers).await;
    assert!(screen.contains("Start Karta with `karta run`"), "{screen}");
    drop(term);

    // The way to the chat is shown until there was one, and "no" stays "no".
    let mut term = Term::open(&e, &stubs, &["onboard"]);
    let screen = term.until("", &answers).await;
    assert!(
        screen.contains("Start Karta with `karta run`") && screen.contains("Main writes to you"),
        "{screen}"
    );
    assert_eq!(term.asked.len(), 1, "{:?}", term.asked);

    for (start, hello) in [(1, 1), (2, 0)] {
        let karta = e.start();
        e.say(OWNER, &format!("start {start}"));
        e.expect(&format!("echo: start {start}")).await;
        if hello == 1 {
            e.expect("I'm Main, and I'm running now").await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        stop(karta).await;
        let sent = &e.w.lock().unwrap().sent;
        assert!(
            !sent.iter().any(|(_, t, _)| t.contains("Hi again") || t.contains("running now")),
            "{sent:?}"
        );
    }
    let screen = Term::open(&e, &stubs, &["onboard"]).until("", &answers).await;
    assert!(!screen.contains("Start Karta with") && screen.contains("What is still open"), "{screen}");
}

#[tokio::test]
async fn a_full_install_is_asked_nothing() {
    let e = Env::bare().await.set_up("public_host = \"box.tail1234.ts.net\"\n").await;
    let config = e.home().join("config.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    let telegram = format!("[telegram]\nowners = [{OWNER}]\ngroup = -5");
    std::fs::write(&config, text.replace("[telegram]", &telegram)).unwrap();
    std::fs::write(e.dir.path().join("ws/memory/USER.md"), "- Name: Kim\n").unwrap();
    std::fs::create_dir_all(e.home().join("state")).unwrap();
    // These two depend on the machine.
    std::fs::write(e.home().join("state/setup.json"), r#"{"not_wanted": ["browser", "seal"]}"#).unwrap();
    let stubs = Stubs::new(&e);
    ["active", "tailscaled", "up", "phone"].iter().for_each(|f| stubs.put(f, ""));
    stubs.put("target", &format!("http://127.0.0.1:{}", e.gateway));

    let files =
        || ["config.toml", "vault.enc", "vault.key"].map(|f| std::fs::read(e.home().join(f)).unwrap());
    let before = files();
    let mut term = Term::open(&e, &stubs, &["onboard"]);
    let screen = term.until("", &[]).await;
    assert!(screen.contains("Everything is set up") && term.asked.len() == 1, "{screen}");
    assert!(term.asked[0].contains("What next?"), "{:?}", term.asked);
    assert!(files() == before && !e.home().join("state/first-days.json").exists());
    assert!(!stubs.sudo().contains("karta"), "{}", stubs.sudo());
}

#[tokio::test]
async fn reminders_come_and_stop() {
    const OPEN: &str = "Still open in my setup";
    let e = Env::without_tailscale().await;
    std::fs::create_dir_all(e.home().join("state")).unwrap();
    std::fs::write(e.home().join("state/owners.json"), format!("{{\"owners\": [{OWNER}]}}")).unwrap();
    let file = e.home().join("state/first-days.json");
    let days_ago = |n: i64| (chrono::Utc::now() - chrono::Duration::days(n)).to_rfc3339();
    let run = async |n: &str| {
        let karta = e.start();
        e.say(OWNER, n);
        e.expect(&format!("echo: {n}")).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        karta
    };
    let quiet = || !e.w.lock().unwrap().sent.iter().any(|(_, t, _)| t.contains(OPEN));

    // An install from before the reminders.
    stop(run("one").await).await;
    assert!(quiet());

    std::fs::write(&file, json!({"welcomed": days_ago(2)}).to_string()).unwrap();
    let karta = run("two").await;
    let (_, text, _) = e.expect(OPEN).await;
    assert!(text.contains("Tailscale and your phone") && !text.contains("http"), "{text}");
    stop(karta).await;
    stop(run("three").await).await;
    assert!(quiet(), "only once");

    std::fs::write(&file, json!({"welcomed": days_ago(8), "reminded": 1}).to_string()).unwrap();
    let karta = run("four").await;
    let (_, _, kb) = e.expect(OPEN).await;
    e.press(kb[0][0]["callback_data"].as_str().unwrap());
    let start = Instant::now();
    while !std::fs::read_to_string(&file).unwrap().contains("\"stop\":true") {
        assert!(start.elapsed() < Duration::from_secs(10), "{}", e.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    stop(karta).await;
    std::fs::write(&file, json!({"welcomed": days_ago(31), "stop": true}).to_string()).unwrap();
    stop(run("five").await).await;
    assert!(quiet(), "told to stop");
}

#[tokio::test]
async fn the_list_does_what_is_chosen() {
    const DOWN: &str = "\x1b[B";
    let e = Env::new().await;
    std::fs::create_dir_all(e.home().join("state")).unwrap();
    std::fs::write(e.home().join("state/owners.json"), format!("{{\"owners\": [{OWNER}]}}")).unwrap();
    let setup = e.home().join("state/setup.json");
    std::fs::write(&setup, r#"{"not_wanted": ["browser", "seal", "phone"]}"#).unwrap();
    let stubs = Stubs::new(&e);
    stubs.put("active", "");
    let not_wanted = || std::fs::read_to_string(&setup).unwrap();

    // Later, all, about you, group, …
    let no = format!("{DOWN}{DOWN}");
    let mut term = Term::open(&e, &stubs, &["onboard"]);
    term.until("What next?", &[]).await;
    term.answer(&[("", DOWN)]);
    let screen = term.until("What next?", &[("Set this up now?", &no)]).await;
    assert!(screen.contains("━━ About you ━━") && screen.contains("━━ A Telegram group ━━"), "{screen}");
    assert!(not_wanted().contains("profile") && not_wanted().contains("group"), "{}", not_wanted());
    let screen = term.until("", &[]).await;
    assert!(screen.contains("Everything is set up") && screen.contains("About you (not wanted)"), "{screen}");

    // It is still there to be chosen, and then it is wanted again.
    let mut term = Term::open(&e, &stubs, &["onboard"]);
    term.until("What next?", &[]).await;
    term.answer(&[("", DOWN)]);
    let screen = term.until("What next?", &[("call you", "Kim")]).await;
    assert!(screen.contains("saved; change it any time") && !not_wanted().contains("profile"), "{screen}");
    drop(term);

    // A change that fails leaves everything as it was, also for the next step.
    let config = std::fs::read_to_string(e.home().join("config.toml")).unwrap();
    let mut term = Term::open(&e, &stubs, &["onboard"]);
    term.until("What next?", &[]).await;
    term.answer(&[("", "\x1b[A")]);
    term.until("What do you want to change?", &[]).await;
    term.answer(&[("", &DOWN.repeat(3))]);
    let screen = term.until("What next?", &[("Workspace folder", "/dev/null/no")]).await;
    assert!(screen.contains("workspace step failed"), "{screen}");
    assert_eq!(std::fs::read_to_string(e.home().join("config.toml")).unwrap(), config);
    // One without agents: they come first again.
    let other = e.dir.path().join("other").display().to_string();
    term.answer(&[("", "\x1b[A")]);
    term.until("What do you want to change?", &[]).await;
    term.answer(&[("", &DOWN.repeat(3))]);
    term.until("Agent name", &[("Workspace folder", &other)]).await;
    drop(term);
    std::fs::write(e.home().join("config.toml"), config).unwrap();
    let _ = std::fs::remove_file(e.home().join("state/restart-needed"));

    // What is done can be changed, with all the questions of that step.
    let mut term = Term::open(&e, &stubs, &["onboard"]);
    term.until("What next?", &[]).await;
    term.answer(&[("", "\x1b[A")]); // up from the first is the last
    term.until("What do you want to change?", &[]).await;
    term.answer(&[("", &DOWN.repeat(5))]);
    let screen = term.until("What next?", &[("Model for", DOWN), ("Model id", "hf:x/y")]).await;
    assert!(
        screen.contains("Choose models ━━") && term.asked.iter().any(|q| q.contains("steps in")),
        "{screen}"
    );
    let screen = term.until("", &[]).await;
    assert_eq!(screen.matches("✔ Karta must restart to use this").count(), 1, "{screen}");
}

#[tokio::test]
async fn keys_that_no_longer_work_are_not_a_dead_end() {
    let e = Env::new().await;
    let stubs = Stubs::new(&e);
    stubs.put("active", "");
    e.cli(&["secret", "add", "telegram/main"], "bad:lead").await;
    let mut term = Term::open(&e, &stubs, &["onboard"]);
    while !term.screen().contains("t.me/k_bot?start=") {
        if term.quiet().await {
            term.answer(&[("Token for Main", "1:lead")]);
        }
    }
    assert!(term.screen().contains("Telegram rejects the saved token of main"), "{}", term.screen());
    drop(term);

    let config = e.home().join("config.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    let text = text.replace(MODELS, "").replace("openai-compatible", "synthetic");
    std::fs::write(&config, text).unwrap();
    e.w.lock().unwrap().refuses_the_key = true;
    let screen = Term::open(&e, &stubs, &["onboard"]).until("", &[]).await;
    assert!(screen.contains("If your key doesn't work anymore: `karta onboard provider`"), "{screen}");
}

/// The wizard can't stop it, and both would read the bots' messages.
#[tokio::test]
async fn the_wizard_asks_to_stop_a_karta_in_a_terminal() {
    let e = Env::new().await;
    std::fs::create_dir_all(e.home().join("state")).unwrap();
    std::fs::write(e.home().join("state/owners.json"), format!("{{\"owners\": [{OWNER}]}}")).unwrap();
    let stubs = Stubs::new(&e);
    let karta = e.start();
    e.say(OWNER, "hello");
    e.expect("echo: hello").await;
    let mut term = Term::open(&e, &stubs, &["onboard", "telegram"]);
    let screen = term.until("when it has stopped", &[]).await;
    assert!(screen.contains("If that is Karta in a terminal"), "{screen}");
    stop(karta).await;
    let screen = term.until("", &[]).await;
    assert!(screen.contains("scout can reach you") && screen.contains("Start Karta again"), "{screen}");
    assert!(screen.contains("Done. Run `karta doctor`"), "{screen}");
}

/// A new team can still be designed at once.
#[tokio::test]
async fn a_team_from_a_description() {
    let e = Env::new().await;
    let ws = e.dir.path().join("ws");
    std::fs::remove_dir_all(ws.join("agents")).unwrap();
    std::fs::write(ws.join("memory/USER.md"), "- Name: Kim\n").unwrap();
    let answers = [("One agent, or a team?", "\x1b[B"), ("What will this team do", "run my shop")];
    let (screen, _) = wizard(&e, &["onboard", "team"], &answers).await;
    assert!(screen.contains("wrote 2 agent(s)"), "{screen}");
    let w = e.w.lock().unwrap();
    assert!(w.llm.iter().any(|r| r["messages"].to_string().contains("Name: Kim")));
}

#[tokio::test]
async fn the_console_edits_everything_and_only_for_the_owner() {
    let e = Env::new().await;
    let cfg = std::fs::read_to_string(e.home().join("config.toml")).unwrap();
    let cfg = cfg.replace("[telegram]", &format!("[telegram]\nowners = [{OWNER}]"));
    let cfg = cfg.replace("allowed_logins = [\"me@", "allowed_logins = [\"other@example.com\", \"me@");
    std::fs::write(e.home().join("config.toml"), cfg).unwrap();
    let karta = e.start();
    let ws = e.dir.path().join("ws");
    let base = format!("http://127.0.0.1:{}/console", e.gateway);
    let http = reqwest::Client::new();

    // The link comes on Telegram; the token is after the `#`.
    e.say(OWNER, "/console");
    let (_, _, kb) = e.expect("console link").await;
    let link = e.link(&kb).split_once("/console#").unwrap().1.to_string();
    let sign_in = async |login: Option<&str>, link: &str| {
        let mut r = http.post(format!("{base}/sign-in")).json(&json!({"link": link}));
        if let Some(l) = login {
            r = r.header("Tailscale-User-Login", l);
        }
        let r = r.send().await.unwrap();
        (r.status().as_u16(), r.json::<Value>().await.unwrap_or_default())
    };
    assert_eq!(sign_in(None, &link).await.0, 403, "not through the tailnet");
    assert_eq!(sign_in(Some("evil@example.com"), &link).await.0, 403, "not linked");
    assert_eq!(sign_in(Some("me@example.com"), &"0".repeat(64)).await.0, 401, "guessed");
    let (status, v) = sign_in(Some("me@example.com"), &link).await;
    assert_eq!(status, 200);
    let session = v["session"].as_str().unwrap().to_string();
    assert_eq!(sign_in(Some("me@example.com"), &link).await.0, 401, "works once");
    e.expect("signed in to the console").await;

    let call = async |who: &str, key: &str, method: &str, path: &str, body: Value| {
        let mut r = http.request(method.parse().unwrap(), format!("{base}/api{path}"));
        r = r.header("Tailscale-User-Login", who).header("x-karta-session", key);
        if !body.is_null() {
            r = r.json(&body);
        }
        let r = r.send().await.unwrap();
        (r.status().as_u16(), r.json::<Value>().await.unwrap_or_default())
    };
    // A forged login header is not enough, and a session is tied to its login.
    for (who, key) in
        [("me@example.com", ""), ("me@example.com", link.as_str()), ("other@example.com", session.as_str())]
    {
        for (method, path) in [("GET", "/agents"), ("GET", "/keys"), ("POST", "/restart"), ("PUT", "/config")]
        {
            assert_eq!(call(who, key, method, path, Value::Null).await.0, 401, "{who} {method} {path}");
        }
    }
    let me = async |method: &str, path: &str, body: Value| {
        call("me@example.com", &session, method, path, body).await
    };
    let ok = async |method: &str, path: &str, body: Value| {
        let (status, v) = me(method, path, body).await;
        assert_eq!(status, 200, "{method} {path}: {v}");
        v
    };
    const NONE: Value = Value::Null;

    // Agents.
    let v = ok("GET", "/agents", NONE).await;
    let scout =
        v["agents"].as_array().unwrap().iter().find(|a| a["file"]["name"] == "scout").unwrap().clone();
    let put = |role: &str, soul: &str, was: &str| {
        let mut file = scout["file"].clone();
        file["role"] = json!(role);
        json!({"file": file, "soul": soul, "heartbeat": "", "was_soul": was, "was_heartbeat": ""})
    };
    ok("PUT", "/agents/scout", put("finds things", "You are Scout.", "")).await;
    assert_eq!(std::fs::read_to_string(ws.join("agents/scout/SOUL.md")).unwrap(), "You are Scout.");
    assert_eq!(me("PUT", "/agents/scout", put("x", "lost update", "")).await.0, 409, "changed meanwhile");
    let mut bad = put("x", "s", "You are Scout.");
    bad["file"]["tools"] = json!(["no_such_tool"]);
    assert_eq!(me("PUT", "/agents/scout", bad).await.0, 400);
    assert_eq!(me("DELETE", "/agents/main", NONE).await.0, 400, "the lead stays");
    ok("POST", "/agents", json!({"name": "vega", "role": "writer"})).await;
    assert_eq!(me("POST", "/agents", json!({"name": "../x", "role": "r"})).await.0, 400);
    ok("DELETE", "/agents/vega", NONE).await;
    assert!(!ws.join("agents/vega").exists() && ws.join("retired-agents").exists());

    // Skills, with files that stay inside.
    let skill = json!({"description": "How to brew", "body": "Boil water."});
    ok("PUT", "/skills/tea", skill.clone()).await;
    assert_eq!(me("PUT", "/skills/tea", skill).await.0, 409, "already there");
    ok("PUT", "/skills/tea/file", json!({"path": "scripts/a.sh", "text": "echo hi"})).await;
    assert_eq!(ok("GET", "/skills/tea/file?path=scripts/a.sh", NONE).await["text"], "echo hi");
    for path in ["../../agents/main/agent.toml", "/etc/passwd", "SKILL.md"] {
        assert_eq!(me("PUT", "/skills/tea/file", json!({"path": path, "text": "x"})).await.0, 400, "{path}");
    }
    e.say(OWNER, "/skills");
    e.expect("tea — How to brew").await;
    ok("DELETE", "/skills/tea", NONE).await;

    // MCP servers, memory, schedule, keys.
    ok("PUT", "/mcp/docs", json!({"url": "http://127.0.0.1:1/mcp"})).await;
    assert_eq!(me("PUT", "/mcp/docs", json!({"url": "http://a", "command": "b"})).await.0, 400);
    assert_eq!(me("GET", "/mcp/docs/tools", NONE).await.0, 400, "nothing listens there");
    ok("DELETE", "/mcp/docs", NONE).await;
    ok("POST", "/memory", json!({"text": "Likes green tea", "importance": 3})).await;
    let id = ok("GET", "/memory?q=GREEN", NONE).await["facts"][0]["id"].as_i64().unwrap();
    ok("PUT", &format!("/memory/{id}"), json!({"text": "Likes black tea", "importance": 5})).await;
    let f = ok("GET", "/memory?q=tea", NONE).await["facts"].clone();
    assert!(f.as_array().unwrap().len() == 1 && f[0]["text"] == "Likes black tea", "{f}");
    assert_eq!(f[0]["source"], "owner");
    ok("DELETE", &format!("/memory/{id}"), NONE).await;
    assert_eq!(ok("GET", "/memory?q=tea", NONE).await["facts"], json!([]));

    // Forgetting for good: first the list, then exactly what was on it.
    // Rules, on top, and what they replaced.
    let rules = async || {
        let r = ok("GET", "/memory", NONE).await;
        let facts = r["facts"].as_array().unwrap().clone();
        (facts.into_iter().filter(|f| f["rule"] == true).collect::<Vec<_>>(), r["rules"].clone())
    };
    ok("POST", "/memory", json!({"text": "Prices with VAT", "importance": 4, "rule": true})).await;
    ok("POST", "/memory", json!({"text": "Likes oolong", "importance": 3})).await;
    let (list, room) = rules().await;
    assert_eq!(
        (list.len(), &list[0]["text"], &list[0]["before"]),
        (1, &json!("Prices with VAT"), &json!([]))
    );
    assert!(room["used"].as_u64().unwrap() > 15 && room["max"] == 2000, "{room}");
    let all = ok("GET", "/memory", NONE).await["facts"].clone();
    assert_eq!(all[0]["rule"], true, "first, although it is older");
    let long = json!({"text": "x".repeat(301), "importance": 4, "rule": true});
    assert!(me("POST", "/memory", long).await.1.to_string().contains("300"));
    let tea =
        all.as_array().unwrap().iter().find(|f| f["text"] == "Likes oolong").unwrap()["id"].as_i64().unwrap();
    ok("PUT", &format!("/memory/{tea}"), json!({"text": "Serve oolong", "importance": 3, "rule": true}))
        .await;
    assert_eq!(rules().await.0.len(), 2);
    ok("PUT", &format!("/memory/{tea}"), json!({"text": "Serve oolong", "importance": 3})).await;
    assert_eq!(rules().await.0.len(), 2, "a change of the text leaves it a rule");
    ok("PUT", &format!("/memory/{tea}"), json!({"text": "Serve oolong", "importance": 3, "rule": false}))
        .await;
    assert_eq!(rules().await.0.len(), 1);
    ok("DELETE", &format!("/memory/{tea}"), NONE).await;

    ok("POST", "/memory", json!({"text": "A telescope is hidden", "importance": 3})).await;
    let id = ok("GET", "/memory?q=telescope", NONE).await["facts"][0]["id"].as_i64().unwrap();
    let traces = async || ok("POST", &format!("/memory/{id}/traces"), json!({"words": ["telescope"]})).await;
    let messages = async |n: usize| {
        for _ in 0..100 {
            let v = traces().await;
            if v["messages"].as_array().unwrap().len() >= n {
                return v;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{n} messages: {}", traces().await);
    };
    e.say(OWNER, "I bought a telescope for Tomas");
    // With the reply, which repeats it.
    let shown = messages(2).await;
    assert_eq!(shown["facts"], json!([id]));
    let items = shown["items"].to_string();
    assert!(items.contains("telescope for Tomas") && items.contains("A telescope is hidden"), "{items}");
    let n = shown["messages"].as_array().unwrap().len();
    e.say(OWNER, "The telescope is at Joris's place");
    messages(n + 1).await;
    let forget = |facts: &Value, messages: &Value| json!({"words": ["telescope"], "facts": facts, "messages": messages, "mark": shown["mark"]});
    let path = format!("/memory/{id}/forget");
    let (status, v) = me("POST", &path, forget(&json!([id, 999_999]), &json!([]))).await;
    assert!(status == 400 && v["error"].as_str().unwrap().contains("changed"), "{v}");
    let (status, v) = me("POST", &path, json!({"facts": [id], "mark": shown["mark"]})).await;
    assert!(status == 400 && v["error"].as_str().unwrap().contains("words"), "{v}");
    ok("POST", &path, forget(&shown["facts"], &shown["messages"])).await;
    assert_eq!(ok("GET", "/memory?q=telescope", NONE).await["facts"], json!([]));
    let db = std::fs::read(e.home().join("state/memory.db")).unwrap();
    let has = |text: &str| db.windows(text.len()).any(|w| w == text.as_bytes());
    assert!(!has("telescope for Tomas"));
    assert!(has("at Joris's place"), "it wasn't on the list");
    let t = ok("POST", "/schedule", json!({"agent": "scout", "prompt": "look", "cron": "0 9 * * *"})).await;
    assert_eq!(
        me("POST", "/schedule", json!({"agent": "scout", "prompt": "p", "at": "2001-01-01T00:00"})).await.0,
        400
    );
    ok("DELETE", &format!("/schedule/scout/{}", t["id"].as_str().unwrap()), NONE).await;
    // Sites: approve, devices at home, remove, and what was blocked.
    ok("POST", "/sites", json!({"site": "https://Example.com/some/page"})).await;
    assert_eq!(me("POST", "/sites", json!({"site": "192.168.1.20:8123"})).await.0, 400, "a private address");
    ok("POST", "/sites", json!({"site": "192.168.1.20:8123", "local": true})).await;
    let audit = [
        json!({"kind": "blocked", "ts": "2026-01-01T00:00:00Z", "agent": "scout", "site": "evil.com", "why": "denied by user"}),
        json!({"kind": "action", "ts": "2026-01-01T00:00:01Z", "agent": "scout", "tool": "network", "allowed": false,
            "summary": "connect to shop.invalid\n\nAddress: x", "why": "approval timed out"}),
        json!({"kind": "action", "ts": "2026-01-01T00:00:02Z", "agent": "scout", "tool": "shell", "allowed": false, "summary": "rm", "why": "no"}),
    ];
    let lines: String = audit.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(e.home().join("state/audit.jsonl"), lines).unwrap();
    let s = ok("GET", "/sites", NONE).await;
    assert_eq!((&s["approved"][0]["site"], &s["approved"][0]["by"]), (&json!("example.com"), &json!("you")));
    assert_eq!(s["local"], json!(["192.168.1.20:8123"]));
    let blocked: Vec<&str> =
        s["blocked"].as_array().unwrap().iter().map(|b| b["site"].as_str().unwrap()).collect();
    assert_eq!(blocked, ["shop.invalid", "evil.com"]);
    assert_eq!(ok("GET", "/activity", NONE).await["approvals"].as_array().unwrap().len(), 2);
    ok("POST", "/sites/remove", json!({"site": "example.com"})).await;
    ok("POST", "/sites/remove", json!({"site": "192.168.1.20:8123", "local": true})).await;
    assert_eq!(me("POST", "/sites/remove", json!({"site": "example.com"})).await.0, 400);
    let s = ok("GET", "/sites", NONE).await;
    assert_eq!((&s["approved"], &s["local"]), (&json!([]), &json!([])));

    ok("PUT", "/keys", json!({"name": "github", "value": KEY, "scopes": ["shell"]})).await;
    ok("PUT", "/keys", json!({"name": "github", "scopes": ["browser"]})).await;
    let keys = ok("GET", "/keys", NONE).await.to_string();
    assert!(keys.contains("browser") && !keys.contains(KEY), "values are never shown");

    // Settings: checked, then applied by a restart in place.
    let text = ok("GET", "/config", NONE).await["text"].as_str().unwrap().to_string();
    for broken in ["nonsense [".to_string(), text.replace("127.0.0.1", "0.0.0.0")] {
        assert_eq!(me("PUT", "/config", json!({"text": broken, "was": text})).await.0, 400);
    }
    let new = text.replace("syn:large:text", "syn:changed");
    ok("PUT", "/config", json!({"text": new, "was": text})).await;
    assert_eq!(ok("GET", "/overview", NONE).await["restart_needed"], true);
    let pid = karta.id();
    ok("POST", "/restart", NONE).await;
    let start = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let r = http.get(format!("{base}/api/overview")).header("Tailscale-User-Login", "me@example.com");
        // Still signed in after the restart.
        if let Ok(r) = r.header("x-karta-session", &session).send().await
            && r.json::<Value>().await.is_ok_and(|v| v["restart_needed"] == false)
        {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "did not come back:\n{}", e.log());
    }
    assert_eq!(karta.id(), pid);
    e.say(OWNER, "/status");
    e.expect("model: syn:changed").await;

    // Signing out ends the session; nothing secret was written in the clear.
    e.cli(&["console", "--sign-out"], "").await;
    assert_eq!(me("GET", "/agents", NONE).await.0, 401);
    let state = std::fs::read_to_string(e.home().join("state/console.json")).unwrap();
    assert!(!state.contains(&session) && !e.log().contains(&session) && !e.log().contains(KEY));
    stop(karta).await;
}

#[tokio::test]
async fn in_a_group_the_lead_answers_unless_another_bot_is_meant() {
    let e = Env::new().await;
    let cfg = std::fs::read_to_string(e.home().join("config.toml")).unwrap();
    let cfg = cfg.replace("[telegram]", &format!("[telegram]\nowners = [{OWNER}]"));
    std::fs::write(e.home().join("config.toml"), cfg).unwrap();
    let karta = e.start();
    // (who writes, text, replying to, which bots answer)
    let cases: [(i64, &str, Option<&str>, &[&str]); 8] = [
        (OWNER, "one plain", None, &["1"]),
        (OWNER, "two @scout_bot", None, &["2"]),
        (OWNER, "three @Scout_Bot and @k_bot", None, &["1", "2"]),
        (OWNER, "four reply", Some("scout_bot"), &["2"]),
        (OWNER, "five @kim_smith", None, &["1"]),
        (666, "six stranger", None, &[]),
        (666, "seven stranger @scout_bot", None, &[]),
        (OWNER, "/task@scout_bot eight", None, &["2"]),
    ];
    for (from, text, reply_to, _) in cases {
        e.say_in_group(from, text, reply_to);
    }
    // Long enough for a wrong bot to answer as well.
    e.expect("eight").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let sent = std::mem::take(&mut e.w.lock().unwrap().sent);
    for (_, text, _, want) in cases {
        if text.ends_with("eight") {
            continue; // taken above
        }
        let word = text.split(' ').next().unwrap();
        let mut got: Vec<&str> = sent.iter().filter(|s| s.1.contains(word)).map(|s| &s.0[..1]).collect();
        got.sort();
        assert_eq!(got, want, "{text}: {sent:?}");
    }
    // The bot's own name is not part of the task.
    e.say_in_group(OWNER, "@scout_bot, nine", None);
    let (bot, text, _) = e.expect("nine").await;
    assert_eq!((&bot[..1], text.as_str()), ("2", "echo: nine"));

    // Handoffs show up in the group, each from the bot that is speaking.
    e.say_in_group(OWNER, "ask scout", None);
    let (bot, _, _) = e.expect("→ scout: look around").await;
    assert_eq!(&bot[..1], "1");
    let (bot, _, _) = e.expect("→ main: echo:").await;
    assert_eq!(&bot[..1], "2");
    e.expect("tool said").await;
    // Not those from a private chat.
    e.say(OWNER, "ask scout");
    e.expect("tool said").await;
    let sent = std::mem::take(&mut e.w.lock().unwrap().sent);
    assert!(!sent.iter().any(|s| s.1.contains('→')), "{sent:?}");
    stop(karta).await;
}

/// The vault is next to the agents' folders, and still out of their reach.
#[tokio::test]
async fn everything_in_one_folder() {
    let e = Env::bare().await;
    e.cli(&["init"], "").await;
    let home = e.home();
    for d in ["agents/main", "projects", "skills", "memory"] {
        assert!(home.join(d).is_dir(), "{d}");
    }
    let file = home.join("config.toml");
    let named = std::fs::read_to_string(&file).unwrap();
    assert!(named.contains(&format!("workspace = \"{}\"", home.display())), "{named}");
    for (name, value) in [("synthetic", "sk-model"), ("telegram/main", "1:lead")] {
        e.cli(&["secret", "add", name], value).await;
    }
    e.write_config(&format!("[automation]\ndoctor_hours = 0\n{MODELS}"));
    let text = std::fs::read_to_string(&file).unwrap();
    let text = text.replace(&e.dir.path().join("ws").display().to_string(), &home.display().to_string());
    std::fs::write(&file, text.replace("[telegram]", &format!("[telegram]\nowners = [{OWNER}]"))).unwrap();
    std::fs::write(home.join("sites.toml"), "# sites marker\n").unwrap();
    std::fs::write(home.join("projects/a.txt"), "a project file").unwrap();

    let karta = e.start();
    e.say(OWNER, "read the file a.txt");
    e.expect("a project file").await;
    for f in ["vault.key", "config.toml", "sites.toml"] {
        for path in [format!("../{f}"), home.join(f).display().to_string()] {
            for ask in ["read", "show"] {
                e.say(OWNER, &format!("{ask} the file {path}"));
                let (_, answer, _) = e.expect("tool said").await;
                assert!(answer.contains("outside the workspace"), "{ask} {path}: {answer}");
            }
        }
    }
    stop(karta).await;
}

/// `karta onboard --non-interactive`, twice.
#[tokio::test]
async fn onboarding_without_questions() {
    use std::os::unix::fs::PermissionsExt;
    let e = Env::bare().await;
    let bin = e.dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for (name, text) in [
        ("sudo", FAKE_SUDO),
        ("systemctl", FAKE_SYSTEMCTL),
        ("tailscale", FAKE_TAILSCALE),
        ("curl", "#!/bin/sh\n"),
    ] {
        std::fs::write(bin.join(name), text).unwrap();
        std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(bin.join("target"), format!("http://127.0.0.1:{}", e.gateway)).unwrap();
    std::fs::create_dir_all(e.home()).unwrap();
    let start =
        format!("[telegram]\napi_url = \"{}\"\n[gateway]\nlisten = \"127.0.0.1:{}\"\n", e.api, e.gateway);
    std::fs::write(e.home().join("config.toml"), &start).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let file = e.dir.path().join("answers.toml");
    let run = async |text: &str, keys: bool| {
        std::fs::write(&file, text).unwrap();
        let mut c = e.karta();
        c.args(["onboard", "--non-interactive"]).arg(&file).env("PATH", &path).env("STUBS", &bin);
        if keys {
            c.env("T_KEY", "sk-model").env("T_LEAD", "1:lead").env("T_TS", "tskey-x");
        }
        let o = c.stdin(Stdio::null()).output().await.unwrap();
        let text = String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr);
        (o.status.success(), text)
    };

    // Everything missing at once, and nothing touched.
    let (ok, out) = run("system_changes = true\n[provider]\nkey = { env = \"T_KEY\" }\n", false).await;
    assert!(!ok, "{out}");
    for want in [
        "nothing was changed",
        "T_KEY is not set",
        "models.main: which",
        "models.embedding: ",
        "[[agents]] with a name",
        "tailscale.auth_key",
    ] {
        assert!(out.contains(want), "no {want:?} in {out}");
    }
    assert_eq!(std::fs::read_to_string(e.home().join("config.toml")).unwrap(), start);
    assert!(!e.home().join("vault.key").exists() && !bin.join("sudo.log").exists());

    let answers = format!(
        "workspace = \"{}\"\nsystem_changes = true\n\
         [provider]\nkind = \"openai-compatible\"\nbase_url = \"{}/v1\"\nkey = {{ env = \"T_KEY\" }}\n\
         [models]\nall = \"hf:a/b\"\nembedding = \"built-in\"\n[models.backup]\nmain = [\"hf:c/d\"]\n[profile]\nname = \"Kim\"\n\
         [[agents]]\nname = \"vega\"\nrole = \"leads\"\nlead = true\n\
         [[agents]]\nname = \"scout\"\nrole = \"looks around\"\n\
         [telegram]\nowners = [{OWNER}]\n[telegram.bots]\nvega = {{ env = \"T_LEAD\" }}\n\
         [tailscale]\nauth_key = {{ env = \"T_TS\" }}\nlogins = [\"me@example.com\"]\n",
        e.dir.path().join("ws").display(),
        e.api
    );
    let two = answers.replace(&format!("[{OWNER}]"), &format!("[{OWNER}, 666]"));
    let (ok, out) = run(&two, true).await;
    assert!(!ok && out.contains("one owner") && out.contains("nothing was changed"), "{out}");
    let (ok, out) = run(&answers, true).await;
    assert!(ok, "{out}");
    for want in [
        "key works",
        "main = hf:a/b: tool call ✓",
        "small = hf:a/b: tool call ✓",
        "vega → @k_bot",
        "Left for you",
        "scout have no bot",
    ] {
        assert!(out.contains(want), "no {want:?} in {out}");
    }
    assert!(!out.contains("karta pair") && !out.contains("onboard link"), "{out}");
    let sudo = std::fs::read_to_string(bin.join("sudo.log")).unwrap();
    assert!(sudo.contains("tailscale up --auth-key=file:"), "{sudo}");
    for secret in ["sk-model", "1:lead", "tskey-x"] {
        assert!(!out.contains(secret) && !sudo.contains(secret), "{secret} leaked");
    }
    assert!(!e.home().join("state/tailscale-auth-key").exists());

    // Not a failure: an answer file may be for a Karta that can't run yet.
    std::fs::write(bin.join("dies"), "").unwrap();
    std::fs::write(&file, "system_changes = true\n").unwrap();
    let mut c = e.karta();
    c.args(["onboard", "--non-interactive"]).arg(&file).arg("service").env("PATH", &path).env("STUBS", &bin);
    let o = c.stdin(Stdio::null()).output().await.unwrap();
    let out = String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success() && out.contains("Left for you"), "{out}");
    assert_eq!(out.contains("didn't stay up"), cfg!(target_os = "linux"), "{out}");
    std::fs::remove_file(bin.join("dies")).unwrap();
    assert!(!e.home().join("state/first-days.json").exists() && !e.home().join("state/setup.json").exists());

    // Another server never gets a key that was saved for this one.
    let cfg = std::fs::read_to_string(e.home().join("config.toml")).unwrap();
    assert!(cfg.contains("secret://openai-compatible"), "{cfg}");
    assert!(cfg.contains("[models.backup]\nmain = [\"hf:c/d\"]"), "{cfg}");
    let elsewhere = "[provider]\nkind = \"openai-compatible\"\nbase_url = \"http://127.0.0.1:1/v1\"\n";
    let (ok, out) = run(elsewhere, true).await;
    assert!(!ok && out.contains("nothing was changed") && out.contains("provider.key"), "{out}");
    assert_eq!(std::fs::read_to_string(e.home().join("config.toml")).unwrap(), cfg);

    // No means no.
    let before = std::fs::read_to_string(bin.join("sudo.log")).unwrap();
    std::fs::remove_file(bin.join("target")).unwrap();
    let (_, out) = run(&answers.replace("system_changes = true", "system_changes = false"), true).await;
    assert!(out.contains("No (system_changes is off)"), "{out}");
    assert_eq!(std::fs::read_to_string(bin.join("sudo.log")).unwrap(), before);
    std::fs::write(bin.join("target"), format!("http://127.0.0.1:{}", e.gateway)).unwrap();

    // Again, with one more agent: the rest stays.
    let soul = e.dir.path().join("ws/agents/vega/SOUL.md");
    std::fs::write(&soul, "mine").unwrap();
    let more = answers.replace("[telegram]\n", "[[agents]]\nname = \"iris\"\nrole = \"draws\"\n[telegram]\n");
    let (ok, out) = run(&more, true).await;
    assert!(ok && out.contains("added iris"), "{out}");
    assert_eq!(std::fs::read_to_string(&soul).unwrap(), "mine");
    let lead = std::fs::read_to_string(e.dir.path().join("ws/agents/vega/agent.toml")).unwrap();
    assert!(lead.contains("scout") && lead.contains("iris"), "{lead}");

    let karta = e.start();
    e.say(OWNER, "ask scout");
    e.expect("scout replied").await;
    stop(karta).await;
}

/// The real thing: systemd, sudo and systemd-creds. It installs a service on
/// this machine and removes it again, so it runs only when asked to (in CI).
#[tokio::test]
#[ignore = "installs a service; needs KARTA_REAL_SERVICE=1"]
async fn a_sealed_service_answers() {
    const UNIT: &str = "/etc/systemd/system/karta.service";
    const CREDENTIAL: &str = "/etc/karta/vault-key.cred";
    assert!(std::env::var_os("KARTA_REAL_SERVICE").is_some(), "set KARTA_REAL_SERVICE=1");
    for f in [UNIT, CREDENTIAL, "/usr/local/bin/karta"] {
        assert!(!std::path::Path::new(f).exists(), "{f}: this machine has a Karta of its own");
    }
    struct CleanUp;
    impl Drop for CleanUp {
        fn drop(&mut self) {
            let script = format!(
                "journalctl -u karta --no-pager | tail -40; systemctl disable --now karta; \
                 rm -f {UNIT} {CREDENTIAL} /usr/local/bin/karta; systemctl daemon-reload"
            );
            let _ = std::process::Command::new("sudo").args(["sh", "-c", &script]).status();
        }
    }

    // Not in /tmp: the service has one of its own.
    let folder = tempfile::tempdir_in(std::env::var("HOME").unwrap()).unwrap();
    let e = Env::in_folder(folder).await.set_up("").await;
    let config = e.home().join("config.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, text.replace("[telegram]", &format!("[telegram]\nowners = [{OWNER}]"))).unwrap();
    let answers = e.dir.path().join("answers.toml");
    std::fs::write(&answers, "system_changes = true\nseal_vault_key = true\n").unwrap();
    let _clean_up = CleanUp;

    // `service` alone seals too, as it always did.
    let out = e.cli(&["onboard", "--non-interactive", answers.to_str().unwrap(), "service"], "").await;
    assert!(out.contains("vault key sealed"), "{out}");
    assert!(!e.home().join("vault.key").exists());
    assert!(std::fs::read_to_string(UNIT).unwrap().contains("LoadCredentialEncrypted=karta-vault-key:"));
    e.say(OWNER, "hello");
    e.expect("echo: hello").await;

    // As after a reboot: only the sealed key is left.
    let restart = Command::new("sudo").args(["systemctl", "restart", "karta"]).status().await.unwrap();
    assert!(restart.success());
    e.say(OWNER, "still there?");
    e.expect("echo: still there?").await;

    // Installing it again keeps the sealed key.
    let out = e.cli(&["onboard", "--non-interactive", answers.to_str().unwrap(), "service"], "").await;
    assert!(out.contains("karta is running") && out.contains("sealed already"), "{out}");
    e.say(OWNER, "and now?");
    e.expect("echo: and now?").await;

    // The list needs no sudo, and only a step with keys asks for it.
    let bin = e.dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let stubs = Stubs(bin);
    let mut term = Term::open(&e, &stubs, &["onboard"]);
    let screen = term.until("What next?", &[]).await;
    assert!(!screen.contains("sudo") && !screen.contains("━━ Step"), "{screen}");
    assert!(screen.contains("the vault key is sealed") && !screen.contains("A bot for each"), "{screen}");
    term.answer(&[("", "\x1b[A")]);
    term.until("What do you want to change?", &[]).await;
    term.answer(&[("", &"\x1b[B".repeat(4))]);
    let screen = term.until("Run `sudo karta onboard provider` now?", &[]).await;
    assert!(screen.contains("Your keys are sealed"), "{screen}");
    let screen = term.until("", &[("Run `sudo", "n")]).await;
    assert!(screen.contains("nothing was changed") && !e.home().join("vault.key").exists(), "{screen}");
}

/// Programs that play the machine, in front of the real ones.
struct Stubs(std::path::PathBuf);

impl Stubs {
    fn new(e: &Env) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let bin = e.dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for (name, text) in
            [("sudo", FAKE_SUDO), ("systemctl", FAKE_SYSTEMCTL), ("tailscale", FAKE_TAILSCALE)]
        {
            std::fs::write(bin.join(name), text).unwrap();
            std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(bin.join("sudo.log"), "").unwrap();
        Self(bin)
    }

    fn put(&self, file: &str, text: &str) {
        std::fs::write(self.0.join(file), text).unwrap();
    }

    fn sudo(&self) -> String {
        std::fs::read_to_string(self.0.join("sudo.log")).unwrap()
    }

    fn path(&self) -> String {
        format!("{}:{}", self.0.display(), std::env::var("PATH").unwrap())
    }
}

impl Drop for Stubs {
    fn drop(&mut self) {
        if let Ok(pid) = std::fs::read_to_string(self.0.join("pid")) {
            let _ = std::process::Command::new("kill").arg(pid.trim()).status();
        }
    }
}

/// `karta <args>` in a terminal, with someone who reads and types.
struct Term {
    process: rexpect::process::PtyProcess,
    keyboard: std::fs::File,
    output: Arc<Mutex<Vec<u8>>>,
    all: String,
    answered: usize,
    /// What was asked so far.
    asked: Vec<String>,
    since: Instant,
}

impl Term {
    fn open(e: &Env, stubs: &Stubs, args: &[&str]) -> Self {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_karta"));
        cmd.args(args).env("KARTA_HOME", e.home()).env("STUBS", &stubs.0).env("TERM", "xterm");
        cmd.env("PATH", stubs.path()).env_remove("RUST_LOG");
        let process = rexpect::process::PtyProcess::new(cmd).unwrap();
        let (keyboard, mut display) =
            (process.get_file_handle().unwrap(), process.get_file_handle().unwrap());
        let output = Arc::new(Mutex::new(Vec::new()));
        let sink = output.clone();
        std::thread::spawn(move || {
            let mut b = [0; 4096];
            while let Ok(n @ 1..) = std::io::Read::read(&mut display, &mut b) {
                sink.lock().unwrap().extend_from_slice(&b[..n]);
            }
        });
        let (all, asked) = Default::default();
        Self { process, keyboard, output, all, answered: 0, asked, since: Instant::now() }
    }

    fn runs(&self) -> bool {
        matches!(self.process.status(), Some(rexpect::process::wait::WaitStatus::StillAlive))
    }

    fn screen(&self) -> String {
        plain(&String::from_utf8_lossy(&self.output.lock().unwrap()))
    }

    /// Wait a moment. False while it is still printing.
    async fn quiet(&mut self) -> bool {
        assert!(self.since.elapsed() < Duration::from_secs(150), "stuck. Screen:\n{}", self.screen());
        tokio::time::sleep(Duration::from_millis(120)).await;
        let now = String::from_utf8_lossy(&self.output.lock().unwrap()).into_owned();
        let quiet = now == self.all;
        self.all = now;
        quiet
    }

    /// What it waits for an answer to.
    fn question(&self) -> Option<String> {
        open_question(&plain(&self.all[self.answered..]))
    }

    /// `answers`: question → keys. Everything else gets Enter, the default.
    fn answer(&mut self, answers: &[(&str, &str)]) {
        let Some(q) = self.question() else { return };
        let keys = answers.iter().find(|(k, _)| q.contains(k)).map(|(_, a)| *a).unwrap_or_default();
        self.answered = self.all.len();
        self.asked.push(q);
        std::io::Write::write_all(&mut self.keyboard, keys.as_bytes()).unwrap();
        // A confirm question takes its answer from the single key.
        if keys != "n" && keys != "y" {
            std::io::Write::write_all(&mut self.keyboard, b"\r").unwrap();
        }
    }

    /// Answer until it ends, or asks something with `last` in it.
    async fn until(&mut self, last: &str, answers: &[(&str, &str)]) -> String {
        while self.runs() {
            if self.quiet().await {
                if !last.is_empty() && self.question().is_some_and(|q| q.contains(last)) {
                    return self.screen();
                }
                self.answer(answers);
            }
        }
        assert!(last.is_empty(), "never asked {last:?}:\n{}", self.screen());
        self.screen()
    }
}

/// Run `karta <args>` in a terminal next to a service that runs, with sudo and
/// systemctl played by scripts. `answers`: question → keys; everything else
/// gets Enter. Returns the screen, and what was done with sudo.
async fn wizard(e: &Env, args: &[&str], answers: &[(&str, &str)]) -> (String, String) {
    let stubs = Stubs::new(e);
    stubs.put("active", "");
    (Term::open(e, &stubs, args).until("", answers).await, stubs.sudo())
}

#[tokio::test]
async fn the_wizard_changes_a_team_without_replacing_it() {
    let e = Env::new().await;
    let ws = e.dir.path().join("ws");
    let read = |f: &str| std::fs::read_to_string(ws.join(f)).unwrap_or_default();
    let lead = read("agents/main/agent.toml") + "max_steps = 77\nmodel = \"hf:c/d\"\n";
    std::fs::write(ws.join("agents/main/agent.toml"), &lead).unwrap();
    std::fs::write(ws.join("agents/main/SOUL.md"), "Written by the owner.\n").unwrap();
    std::fs::write(ws.join("memory/USER.md"), "# About my owner\n\n- Name: Kim\n").unwrap();
    let task = json!([{"id": "t1", "agent": "scout", "chat": "42", "prompt": "look", "cron": null,
        "next": "2099-01-01T09:00:00+00:00", "outside": null}]);
    let schedule = e.home().join("state/schedule.json");
    std::fs::create_dir_all(e.home().join("state")).unwrap();
    std::fs::write(&schedule, task.to_string()).unwrap();
    let down = "\x1b[B";
    let ask = [("What now?", down), ("What should change?", "drop scout, add a writer")];

    let leave = [ask[0], ask[1], ("Change the team like this?", &format!("{down}{down}"))];
    let before = std::fs::read_to_string(&schedule).unwrap();
    let (screen, _) = wizard(&e, &["onboard", "team"], &leave).await;
    assert_eq!(std::fs::read_to_string(&schedule).unwrap(), before);
    assert_eq!(read("agents/main/SOUL.md"), "Written by the owner.\n");
    assert!(screen.contains("➕ quill") && screen.contains("➖ scout leaves"), "{screen}");
    assert!(
        screen.contains("the team stays as it is") && !screen.contains("One agent, or a team"),
        "{screen}"
    );
    assert_eq!(read("agents/main/agent.toml"), lead);
    assert!(ws.join("agents/scout").exists() && !ws.join("agents/quill").exists());
    // Enter alone: nothing is asked of the model.
    let (screen, _) = wizard(&e, &["onboard", "team"], &[ask[0]]).await;
    assert!(screen.contains("Done.") && !screen.contains("Working out"), "{screen}");

    let (screen, sudo) = wizard(&e, &["onboard", "team"], &ask).await;
    assert!(screen.contains("`karta onboard telegram` gives the new ones"), "{screen}");
    assert!(screen.contains("the team is changed") && sudo.contains("systemctl restart karta"), "{screen}");
    assert_eq!(read("agents/main/SOUL.md"), "Written by the owner.\n");
    let now = read("agents/main/agent.toml");
    for want in ["max_steps = 77", "\"hf:c/d\"", "secret://telegram/main", "lead = true", "quill"] {
        assert!(now.contains(want), "no {want} in {now}");
    }
    assert_eq!(read("memory/USER.md"), "# About my owner\n\n- Name: Kim\n");
    assert!(!ws.join("agents/scout").exists() && ws.join("retired-agents").is_dir());
    assert!(!std::fs::read_to_string(&schedule).unwrap().contains("scout"), "its tasks are gone");
}

#[tokio::test]
async fn the_wizard_restarts_only_for_a_change() {
    const RESTART: &str = "Karta must restart to use this";
    let e = Env::new().await;
    let restarts = |sudo: &str| sudo.matches("systemctl restart karta").count();

    // Karta reads this again by itself.
    let (screen, sudo) = wizard(&e, &["onboard", "profile"], &[("call you", "Kim")]).await;
    assert!(screen.contains("Done.") && !screen.contains(RESTART) && restarts(&sudo) == 0, "{screen}");

    let models = e.home().join("config.toml");
    let one = std::fs::read_to_string(&models).unwrap();
    let start = one.find("[models]").unwrap();
    let one = format!(
        "{}[models]\nmain = \"hf:a/b\"\nsmall = \"hf:a/b\"\nvision = \"hf:a/b\"\nbackground = \"hf:a/b\"\nembedding = \"none\"\n",
        &one[..start]
    );
    std::fs::write(&models, one).unwrap();
    let (screen, sudo) = wizard(&e, &["onboard", "models"], &[]).await;
    assert!(screen.contains("Done.") && !screen.contains(RESTART) && restarts(&sudo) == 0, "{screen}");

    let other = [("Model for all tasks", "\x1b[B")];
    let (screen, sudo) = wizard(&e, &["onboard", "models"], &[other[0], (RESTART, "n")]).await;
    assert!(screen.contains("sudo systemctl restart karta") && restarts(&sudo) == 0, "{screen}");
    // The next run still knows, whatever it is about; and Karta forgets it at its start.
    assert!(e.home().join("state/restart-needed").exists());
    let (screen, sudo) = wizard(&e, &["onboard", "profile"], &[]).await;
    assert!(screen.contains(RESTART) && restarts(&sudo) == 1, "{screen}");
    assert!(!e.home().join("state/restart-needed").exists());
    let (screen, sudo) = wizard(&e, &["onboard", "models"], &other).await;
    assert!(screen.contains("runs with the new settings") && restarts(&sudo) == 1, "{screen}");

    // Two steps that need it stopped: one question, and no restart at the end.
    let (screen, sudo) = wizard(&e, &["onboard", "group", "link"], &[("Set up a Telegram group", "y")]).await;
    assert!(!screen.contains(RESTART) && restarts(&sudo) == 0, "{screen}");
}

/// Setup stops the service while it uses the bots itself. Leaving it half-way
/// must not leave the bots silent.
#[tokio::test]
async fn interrupted_onboarding_starts_the_service_again() {
    use std::os::unix::fs::PermissionsExt;
    let e = Env::new().await;
    let bin = e.dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for (name, text) in [("sudo", FAKE_SUDO), ("systemctl", FAKE_SYSTEMCTL)] {
        std::fs::write(bin.join(name), text).unwrap();
        std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let active = bin.join("active");
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    // Ctrl+C while waiting for the phone, Ctrl+C at a question, window closed.
    for (when, how) in
        [("t.me/k_bot?start=", "ctrl-c"), ("already has a bot", "ctrl-c"), ("t.me/k_bot?start=", "close")]
    {
        std::fs::write(&active, "").unwrap();
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_karta"));
        cmd.args(["onboard", "telegram"]).env("KARTA_HOME", e.home()).env("PATH", &path);
        cmd.env("STUBS", &bin).env("TERM", "xterm");
        let term = rexpect::process::PtyProcess::new(cmd).unwrap();
        let (mut keyboard, mut display) = (term.get_file_handle().unwrap(), term.get_file_handle().unwrap());
        let output = Arc::new(Mutex::new(Vec::new()));
        let sink = output.clone();
        std::thread::spawn(move || {
            let mut b = [0; 4096];
            while let Ok(n @ 1..) = std::io::Read::read(&mut display, &mut b) {
                sink.lock().unwrap().extend_from_slice(&b[..n]);
            }
        });
        let mut press = |keys: &str| std::io::Write::write_all(&mut keyboard, keys.as_bytes()).unwrap();
        let (mut all, mut answered) = (String::new(), 0);
        let start = Instant::now();
        loop {
            assert!(start.elapsed() < Duration::from_secs(30), "stuck. Screen:\n{}", plain(&all));
            tokio::time::sleep(Duration::from_millis(150)).await;
            let now = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
            if now != all {
                all = now;
                continue;
            }
            if plain(&all).contains(when) {
                break;
            }
            if open_question(&plain(&all[answered..])).is_some() {
                answered = all.len();
                press("\r");
            }
        }
        assert!(!active.exists(), "paused while setup runs");
        if how == "ctrl-c" {
            press("\x03");
        } else {
            // What a terminal sends when its window is closed.
            let pid = term.child_pid.to_string();
            assert!(Command::new("kill").args(["-HUP", &pid]).status().await.unwrap().success());
        }
        let start = Instant::now();
        while !active.exists() {
            assert!(start.elapsed() < Duration::from_secs(10), "{how} at {when:?} left the service stopped");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

fn events(list: &[Value]) -> axum::response::Response {
    let text: String = list.iter().map(|e| format!("data: {e}\n\n")).collect();
    ([("content-type", "text/event-stream")], text).into_response()
}

/// Calls a tool, then repeats what it said.
async fn claude(headers: axum::http::HeaderMap, Json(req): Json<Value>) -> axum::response::Response {
    if headers.get("x-api-key").is_none_or(|k| k != "sk-other") {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    }
    let last = &req["messages"].as_array().unwrap().last().unwrap()["content"][0];
    let (block, stop) = if last["type"] == "tool_result" {
        (json!({"type": "text", "text": format!("tool said: {}", last["content"])}), "end_turn")
    } else {
        let input = json!({"path": "hello.txt", "content": "hi"});
        (json!({"type": "tool_use", "id": "t1", "name": "write_file", "input": input}), "tool_use")
    };
    events(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": block}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 1}}),
        json!({"type": "message_stop"}),
    ])
}

async fn openai(headers: axum::http::HeaderMap, Json(req): Json<Value>) -> axum::response::Response {
    if headers.get("authorization").is_none_or(|k| k != "Bearer sk-other") {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    }
    let last = req["input"].as_array().unwrap().last().unwrap();
    let item = if last["type"] == "function_call_output" {
        let text = format!("tool said: {}", last["output"]);
        json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]})
    } else {
        let args = json!({"path": "hello.txt", "content": "hi"}).to_string();
        json!({"type": "function_call", "call_id": "c1", "name": "write_file", "arguments": args})
    };
    events(&[json!({"type": "response.completed", "response": {"status": "completed", "output": [item]}})])
}

/// Changing only the provider asks for models too: none is left from before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_for_each_task_and_a_typed_search_model() {
    let e = Env::new().await;
    let file = e.home().join("config.toml");
    let cfg = std::fs::read_to_string(&file).unwrap();
    let start = cfg.split("[models]").next().unwrap().to_string();

    // Nothing runs before the owner has chosen for every task.
    for (some, open) in [
        ("", "`main`, `small`, `vision`, `background`"),
        ("main = \"m\"\nsmall = \"s\"\n", "`vision`, `background`"),
    ] {
        std::fs::write(&file, format!("{start}[models]\n{some}")).unwrap();
        for args in [&["run"][..], &["onboard", "service"]] {
            let out = e.karta().args(args).output().await.unwrap();
            let said =
                String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
            assert!(
                !out.status.success() && said.contains(&format!("no model is chosen for {open};")),
                "{said}"
            );
        }
    }
    // Nor can setup leave it out: here the list can't be loaded.
    let no_key = start.replace("[provider]", "[provider]\napi_key = \"secret://nope\"");
    std::fs::write(&file, no_key).unwrap();
    let out = e.karta().args(["onboard", "models", "profile"]).output().await.unwrap();
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success() && said.contains("stopped at step `models`"), "{said}");
    std::fs::write(&file, &start).unwrap();

    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_karta"));
    cmd.args(["onboard", "provider"]).env("KARTA_HOME", e.home()).env("TERM", "xterm");
    let mut p = rexpect::session::spawn_command(cmd, Some(20_000)).unwrap();
    let mut answer = |question: &str, keys: &str| {
        p.exp_string(question).unwrap();
        // It listens once all of it is on the screen.
        std::thread::sleep(Duration::from_millis(300));
        p.send(keys).unwrap();
        p.flush().unwrap();
    };
    const DOWN: &str = "\x1b[B";
    answer("Which AI provider", "\r");
    answer("already in the vault", "n");
    answer("How do you want to choose", &format!("{DOWN}\r"));
    // Enter alone chooses nothing.
    answer("Model for main", &format!("\r{DOWN}{DOWN}\r"));
    answer("If hf:c/d doesn't answer", "\r");
    for role in ["small", "vision", "background"] {
        answer(&format!("Model for {role}"), &format!("{DOWN}\r"));
        answer("If hf:a/b doesn't answer", "\r");
    }
    answer("Model for embedding", &format!("{DOWN}{DOWN}{DOWN}\r"));
    answer("Model id", "my-embedder\r");
    answer("If my-embedder doesn't answer", &format!("{DOWN}\r"));
    // Nobody has to step in for that one.
    p.exp_string("my-embedder doesn't answer (").unwrap();
    p.exp_string("Done.").unwrap();
    let cfg = std::fs::read_to_string(&file).unwrap();
    for want in [
        "main = \"hf:c/d\"",
        "vision = \"hf:a/b\"",
        "embedding = \"my-embedder\"",
        "embedding = [\"built-in\"]",
    ] {
        assert!(cfg.contains(want), "no {want} in {cfg}");
    }
}

/// The owner moves from one provider to the next in the console.
#[tokio::test]
async fn openai_and_claude_work_too() {
    let e = Env::new().await;
    let file = e.home().join("config.toml");
    let cfg = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, cfg.replace("[telegram]", &format!("[telegram]\nowners = [{OWNER}]"))).unwrap();
    let hello = e.dir.path().join("ws/projects/hello.txt");
    let base = format!("http://127.0.0.1:{}/console", e.gateway);
    let http = reqwest::Client::new();
    for kind in ["openai", "anthropic"] {
        let karta = e.start();
        e.say(OWNER, "/console");
        let (_, _, kb) = e.expect("console link").await;
        let link = e.link(&kb).split_once("/console#").unwrap().1.to_string();
        let r = http.post(format!("{base}/sign-in")).header("Tailscale-User-Login", "me@example.com");
        let v: Value = r.json(&json!({"link": link})).send().await.unwrap().json().await.unwrap();
        let session = v["session"].as_str().unwrap().to_string();
        let call = async |method: &str, path: &str, body: Value| {
            let r = http.request(method.parse().unwrap(), format!("{base}/api{path}")).json(&body);
            let r = r.header("Tailscale-User-Login", "me@example.com").header("x-karta-session", &session);
            let r = r.send().await.unwrap();
            (r.status().as_u16(), r.json::<Value>().await.unwrap_or_default())
        };
        let (_, mut s) = call("GET", "/settings", json!({})).await;
        s["provider"] = json!(kind);
        let kept = s["models"].clone();
        let (status, v) = call("PUT", "/settings", s.clone()).await;
        assert!(status == 400 && v.to_string().contains("first save your"), "{v}");
        let offer = format!("/settings/models?provider={kind}");
        assert!(call("GET", &offer, json!({})).await.1.to_string().contains("first save your"));
        e.cli(&["secret", "add", kind], "sk-other").await;
        // Another provider needs a choice for every task.
        s["models"]["vision"] = json!("");
        let (status, v) = call("PUT", "/settings", s.clone()).await;
        assert!(status == 400 && v.to_string().contains("choose a model for `vision`"), "{v}");
        s["models"] = kept;
        s["models"]["main"] = json!("their-model");
        s["automation"]["learn_after_minutes"] = json!(0);
        assert_eq!(call("PUT", "/settings", s).await.0, 200);
        stop(karta).await;

        let cfg = std::fs::read_to_string(&file).unwrap();
        let real = if kind == "openai" { "https://api.openai.com" } else { "https://api.anthropic.com" };
        assert!(cfg.contains(&format!("secret://{kind}")) && cfg.contains(real), "{cfg}");
        assert!(cfg.contains("main = \"their-model\""), "what the owner chose: {cfg}");
        assert!(cfg.contains("learn_after_minutes = 0"), "{cfg}");
        std::fs::write(&file, cfg.replace(real, &e.api)).unwrap();
        let _ = std::fs::remove_file(&hello);
        let karta = e.start();
        e.say(OWNER, "go");
        e.expect("tool said").await;
        assert_eq!(std::fs::read_to_string(&hello).unwrap(), "hi", "{kind}");
        stop(karta).await;
    }
}

#[tokio::test]
async fn the_team_changes_from_telegram() {
    let e = Env::new().await;
    let cfg = std::fs::read_to_string(e.home().join("config.toml")).unwrap();
    let cfg = cfg.replace("[telegram]", &format!("[telegram]\nowners = [{OWNER}]"));
    std::fs::write(e.home().join("config.toml"), cfg).unwrap();
    let agents = e.dir.path().join("ws/agents");
    std::fs::write(agents.join("main/SOUL.md"), "Written by the owner.\n").unwrap();
    std::fs::create_dir_all(e.home().join("state")).unwrap();
    let task = json!([{"id": "t1", "agent": "scout", "chat": "1", "prompt": "x", "next": "2099-01-01T00:00:00+00:00"}]);
    std::fs::write(e.home().join("state/schedule.json"), task.to_string()).unwrap();
    let karta = e.start();
    let restarted = async |times: usize| {
        let start = Instant::now();
        while e.log().matches("karta is running").count() <= times {
            assert!(start.elapsed() < Duration::from_secs(20), "no restart:\n{}", e.log());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    restarted(0).await;

    // Saying no changes nothing.
    e.say(OWNER, "/team redesign drop scout, add a writer");
    let (_, text, kb) = e.expect("➕ quill — writes").await;
    assert!(text.contains("➖ scout leaves") && text.contains("hands work to: quill"), "{text}");
    assert!(!text.contains("character"), "{text}");
    e.press(kb[0][1]["callback_data"].as_str().unwrap());
    e.expect("the team stays as it is").await;
    assert!(agents.join("scout").exists() && !agents.join("quill").exists());

    e.say(OWNER, "/team redesign drop scout, add a writer");
    let (_, _, kb) = e.expect("➕ quill — writes").await;
    e.press(kb[0][0]["callback_data"].as_str().unwrap());
    e.expect("The team is changed").await;
    restarted(1).await;
    assert!(!agents.join("scout").exists() && agents.join("quill").exists());
    assert_eq!(std::fs::read_to_string(agents.join("main/SOUL.md")).unwrap(), "Written by the owner.\n");
    assert!(!std::fs::read_to_string(e.home().join("state/schedule.json")).unwrap().contains("t1"));

    // A bot for the new one. The token goes to the key page, not the chat.
    let give = async |token: &str| {
        e.say(OWNER, "/team");
        let (_, text, kb) = e.expect("quill has no bot yet").await;
        assert!(kb[0][0]["url"].as_str().unwrap().starts_with("https://t.me/newbot/k_bot/karta_quill_"));
        assert!(!text.contains("http"), "{text}");
        let url = e.link(&kb);
        let r = reqwest::Client::new()
            .post(url)
            .header("Tailscale-User-Login", "me@example.com")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!("value={token}"));
        assert_eq!(r.send().await.unwrap().status(), 200);
    };
    give("1:lead").await;
    e.expect("that is the bot of main").await;
    give("3:quill").await;
    e.expect("quill has its own bot now").await;
    restarted(2).await;
    e.say(OWNER, "/team");
    let (_, text, _) = e.expect("quill — writes").await;
    assert!(!text.contains("no bot yet"), "{text}");

    // One more, by name.
    e.say(OWNER, "/agent new ../x breaks out");
    e.expect("I can't add it").await;
    e.say(OWNER, "/agent new kit fixes things");
    e.expect("kit joined the team").await;
    restarted(3).await;
    let lead = std::fs::read_to_string(agents.join("main/agent.toml")).unwrap();
    assert!(agents.join("kit/agent.toml").exists() && lead.contains("\"kit\""), "{lead}");

    // Its bot, with one tap. The same link in someone else's hands does nothing.
    e.say(OWNER, "/team");
    let (_, _, kb) = e.expect("kit has no bot yet").await;
    let link = kb[0][0]["url"].as_str().unwrap();
    e.create_bot(666, link, 6);
    e.create_bot(OWNER, link, 4);
    e.expect("kit has its own bot now").await;
    restarted(4).await;
    let kit = std::fs::read_to_string(agents.join("kit/agent.toml")).unwrap();
    assert!(kit.contains("secret://telegram/kit"), "{kit}");
    assert!(e.log().contains("ignoring a bot created by someone else"));
    // It is read once, not again after the restart.
    e.say(OWNER, "/team");
    let (_, text, _) = e.expect("kit — fixes things").await;
    assert!(!text.contains("no bot yet"), "{text}");
    assert!(!e.w.lock().unwrap().sent.iter().any(|(_, t, _)| t.contains("has its own bot now")));
    stop(karta).await;
}

/// Telegram limits how many bots a person can create in a day, so an agent has
/// to be useful before it has one.
#[tokio::test]
async fn an_agent_without_a_bot_works_through_the_lead() {
    let e = Env::new().await;
    let cfg = std::fs::read_to_string(e.home().join("config.toml")).unwrap();
    let cfg = cfg.replace("[telegram]", &format!("[telegram]\nowners = [{OWNER}]"));
    std::fs::write(e.home().join("config.toml"), cfg).unwrap();
    e.cli(&["secret", "rm", "telegram/scout"], "").await;

    // Setup lets the owner skip it.
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_karta"));
    cmd.args(["onboard", "telegram"]).env("KARTA_HOME", e.home()).env("TERM", "xterm");
    let term = rexpect::process::PtyProcess::new(cmd).unwrap();
    let (mut keyboard, mut display) = (term.get_file_handle().unwrap(), term.get_file_handle().unwrap());
    let output = Arc::new(Mutex::new(Vec::new()));
    let sink = output.clone();
    std::thread::spawn(move || {
        let mut b = [0; 4096];
        while let Ok(n @ 1..) = std::io::Read::read(&mut display, &mut b) {
            sink.lock().unwrap().extend_from_slice(&b[..n]);
        }
    });
    let (mut all, mut answered) = (String::new(), 0);
    let start = Instant::now();
    while !plain(&all).contains("Done. Run `karta doctor`") {
        assert!(start.elapsed() < Duration::from_secs(40), "stuck. Screen:\n{}", plain(&all));
        tokio::time::sleep(Duration::from_millis(120)).await;
        let now = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
        if now != all {
            all = now;
            continue;
        }
        let tap = e.w.lock().unwrap().sent.extract_if(.., |(_, t, _)| t.contains("tap")).next();
        if let Some((_, _, kb)) = tap {
            e.press(kb[0][0]["callback_data"].as_str().unwrap());
        }
        if open_question(&plain(&all[answered..])).is_some() {
            let before = answered;
            answered = all.len();
            let skip = plain(&all[before..]).contains("create Scout's bot");
            let keys: &[u8] = if skip { b"\x1b[B\x1b[B\r" } else { b"\r" };
            std::io::Write::write_all(&mut keyboard, keys).unwrap();
        }
    }
    let screen = plain(&all);
    assert!(
        screen.contains("scout works through main for now") && !screen.contains("step failed"),
        "{screen}"
    );

    let karta = e.start();
    e.say(OWNER, "have scout clean");
    let (bot, text, kb) = e.expect("scout wants to run shell").await;
    assert_eq!(&bot[..1], "1", "asked through the lead's bot: {text}");
    e.press(kb[0][0]["callback_data"].as_str().unwrap());
    e.expect("removed").await;
    e.say(OWNER, "/team");
    e.expect("scout — looks around (no bot yet, ask me instead)").await;
    stop(karta).await;
}

/// Scout's own tool list is just `read_file`. It can still show its work, but
/// starting a server is running a command, which it may not.
#[tokio::test]
async fn every_agent_can_show_a_preview() {
    let e = Env::new().await;
    let cfg = std::fs::read_to_string(e.home().join("config.toml")).unwrap();
    let cfg = cfg.replace("[telegram]", &format!("[telegram]\nowners = [{OWNER}]"));
    std::fs::write(e.home().join("config.toml"), cfg).unwrap();
    let shop = e.dir.path().join("ws/projects/shop");
    std::fs::create_dir_all(&shop).unwrap();
    std::fs::write(shop.join("index.html"), "<link rel=stylesheet href=style.css><h1>My shop</h1>").unwrap();
    std::fs::write(shop.join("style.css"), "h1 { color: teal }").unwrap();
    std::fs::write(shop.join(".env"), "TOKEN=1").unwrap();
    let scout = e.dir.path().join("ws/agents/scout/agent.toml");
    let text = std::fs::read_to_string(&scout).unwrap();
    std::fs::write(&scout, format!("{text}basic_tools = false\n")).unwrap();
    let karta = e.start();

    e.say_in_group(OWNER, "@scout_bot show the page", None);
    let (bot, _, kb) = e.expect("👀 Shop").await;
    assert_eq!(&bot[..1], "2");
    let url = e.link(&kb);
    let http = reqwest::Client::new();
    let get = async |url: String| {
        let r = http.get(&url).header("Tailscale-User-Login", "me@example.com").send().await.unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    };
    assert!(get(url.clone()).await.1.contains("My shop"));
    // The page's own files come along, but not hidden ones.
    assert_eq!(get(url.replace("index.html", "style.css")).await, (200, "h1 { color: teal }".into()));
    assert_eq!(get(url.replace("index.html", ".env")).await.0, 404);
    // Refreshed after a change: same link, new content.
    std::fs::write(shop.join("index.html"), "<h1>My bigger shop</h1>").unwrap();
    let id = url.split("/a/").nth(1).unwrap().split('/').next().unwrap();
    e.say_in_group(OWNER, &format!("@scout_bot refresh {id}"), None);
    let (_, text, kb) = e.expect("🔄 Shop").await;
    assert!(text.contains("bigger title") && e.link(&kb) == url, "{text}");
    assert!(get(url.clone()).await.1.contains("My bigger shop"));
    // It is told what previews are.
    let asked = e.w.lock().unwrap().llm.last().unwrap()["messages"][0].to_string();
    assert!(asked.contains("show_preview"), "{asked}");

    e.say_in_group(OWNER, "@scout_bot show the server 5173", None);
    e.expect("\nerror: ").await;

    // The lead has every tool.
    e.show_the_server().await;
    let (_, _, kb) = e.expect("👀 Shop server").await;
    assert!(e.link(&kb).ends_with("/p/shop-server/"), "{kb}");
    stop(karta).await;
}

/// Before Tailscale is set up, nothing Karta says may lead to a page that
/// can't open. It says what to do on the machine instead.
#[tokio::test]
async fn without_tailscale_no_message_has_a_dead_link() {
    let e = Env::without_tailscale().await;
    let cfg = std::fs::read_to_string(e.home().join("config.toml")).unwrap();
    let cfg = cfg.replace("[telegram]", &format!("[telegram]\nowners = [{OWNER}]"));
    std::fs::write(e.home().join("config.toml"), cfg).unwrap();
    e.cli(&["secret", "rm", "telegram/scout"], "").await;
    let shop = e.dir.path().join("ws/projects/shop");
    std::fs::create_dir_all(&shop).unwrap();
    std::fs::write(shop.join("index.html"), "<h1>My bigger shop</h1>").unwrap();
    let karta = e.start();
    let setup = "karta onboard tailscale link";

    // It goes on at once instead of waiting for a page.
    e.say(OWNER, "you need a key");
    let (_, text, kb) = e.expect("needs stripe").await;
    assert!(text.contains("karta secret add stripe --scope shell") && kb.is_null(), "{text} {kb}");
    e.expect("tool said: secret://stripe is not there yet").await;

    e.say(OWNER, "show the page");
    let (_, text, kb) = e.expect("👀 Shop").await;
    assert!(text.contains(setup) && !format!("{text}{kb}").contains("Open preview"), "{text} {kb}");
    // This Telegram takes no photos, so the agent must not think that one arrived.
    e.expect("got no screenshot").await;

    e.say(OWNER, "/previews");
    e.expect("No previews are running").await;
    let port = e.show_the_server().await;
    let local = format!("http://127.0.0.1:{port}/");
    let (_, text, _) = e.expect("👀 Shop server").await;
    assert!(text.contains(&local) && !text.contains("Open preview"), "{text}");
    e.say(OWNER, "/previews");
    let (_, text, _) = e.expect("• Shop server").await;
    assert!(text.contains(&local) && text.contains("only on the machine"), "{text}");

    e.say(OWNER, "/console");
    let (_, text, kb) = e.expect("the console needs Tailscale").await;
    assert!(text.contains(setup) && !text.contains("couldn't") && kb.is_null(), "{text} {kb}");
    assert!(!e.home().join("state/console.json").exists());
    let o = e.karta().arg("console").output().await.unwrap();
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains(setup));

    e.say(OWNER, "/setup");
    let (_, text, kb) = e.expect("Tailscale isn't set up yet").await;
    assert!(!text.contains("open the link") && kb.is_null(), "{text} {kb}");

    // Two agents without a bot.
    e.say(OWNER, "/agent new kit fixes things");
    e.expect("kit joined the team").await;
    let start = Instant::now();
    while e.log().matches("karta is running").count() < 2 {
        assert!(start.elapsed() < Duration::from_secs(20), "no restart:\n{}", e.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // A new bot needs only Telegram.
    e.say(OWNER, "/team bot scout");
    let (_, text, kb) = e.expect("scout has no bot yet").await;
    assert!(text.contains("karta onboard telegram"), "{text}");
    assert!(kb.as_array().unwrap().len() == 1 && kb[0].as_array().unwrap().len() == 1, "{kb}");
    // One for nobody in particular: its token must not end up in this chat.
    e.create_bot(OWNER, "https://t.me/newbot/k_bot/other_bot?name=Other", 5);
    let (_, text, _) = e.expect("I can't tell which agent").await;
    assert!(text.contains("karta onboard telegram") && !text.contains("/team bot"), "{text}");
    e.create_bot(OWNER, kb[0][0]["url"].as_str().unwrap(), 4);
    e.expect("scout has its own bot now").await;

    let page = format!("127.0.0.1:{}", e.gateway);
    assert!(!e.w.lock().unwrap().all_sent.contains(&page), "a link that can't open");
    stop(karta).await;
}
