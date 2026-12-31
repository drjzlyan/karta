//! Browser tools: headless Chrome with one persistent profile per agent.
//!
//! The model sees a page as text plus a numbered list of controls, and acts on
//! those numbers. Clicks that look like they buy, send, publish or delete
//! something need the owner's approval, and so does typing a secret.
//!
//! Chrome runs with its own sandbox, not in bubblewrap (the two don't nest).
//! Only http(s) pages can be opened, so it can't be used to read local files,
//! nothing outside this process can control it (see `pipe.rs`), and everything it
//! loads goes through Karta's proxy (see `limits.rs`).

mod limits;
mod pipe;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use async_trait::async_trait;
use chromiumoxide::cdp::browser_protocol::input::{
    DispatchKeyEventParams, DispatchKeyEventType, InsertTextParams,
};
use chromiumoxide::cdp::browser_protocol::page::CaptureScreenshotFormat;
use chromiumoxide::handler::HandlerConfig;
use chromiumoxide::layout::Point;
use chromiumoxide::page::ScreenshotParams;
use chromiumoxide::{Browser, Page};
use futures::StreamExt;
use karta_core::secret::parse_handle;
use karta_core::{Risk, Tool, ToolCtx, ToolRegistry, ToolSpec};
use karta_net::policy::{Policy, Previews, Site};
use karta_net::proxy;
use karta_tools::web::{Vision, cut, short};
use regex::Regex;
use secrecy::ExposeSecret;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use url::Url;

use limits::{Connections, Kind, Watch};

const PAGE_JS: &str = include_str!("page.js");
const INIT_JS: &str = include_str!("init.js");
const MAX_TEXT: usize = 9_000;
/// Chrome uses a lot of memory; close it when nobody needs it.
const IDLE: Duration = Duration::from_secs(10 * 60);

static RISKY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(buy|pay|purchase|order|checkout|check out|book|donate|bid|transfer|withdraw|delete|remove|erase|destroy|reset|send|post|publish|tweet|reply|comment|share|submit|confirm|subscribe|unsubscribe|cancel|deactivate|sign up|register|create account|authorize|allow|grant|approve|accept|agree|merge|deploy|invite)\b",
    )
    .expect("regex")
});

pub fn looks_risky(label: &str) -> bool {
    RISKY.is_match(label)
}

struct Session {
    browser: Browser,
    child: tokio::process::Child,
    _bridge: pipe::Bridge,
    page: Page,
    used: Instant,
    kind: Kind,
    watch: Arc<Watch>,
    /// The agent neither made up this page's address nor typed into it, so
    /// links here are ones it found.
    found: bool,
    _proxy: Stop,
}

/// Ends a background task when dropped.
struct Stop(tokio::task::JoinHandle<()>);
impl Drop for Stop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

type Slot = Arc<Mutex<Option<Session>>>;

pub struct Browsers {
    profiles: PathBuf,
    sessions: Mutex<HashMap<String, Slot>>,
    policy: Arc<Policy>,
    previews: Previews,
}

impl Browsers {
    pub fn new(profiles: impl Into<PathBuf>, policy: Arc<Policy>, previews: Previews) -> Arc<Self> {
        Arc::new(Self { profiles: profiles.into(), sessions: Mutex::default(), policy, previews })
    }

    async fn slot(&self, agent: &str) -> Slot {
        self.sessions.lock().await.entry(agent.to_string()).or_default().clone()
    }

    async fn launch(&self, agent: &str, kind: Kind) -> anyhow::Result<Session> {
        let bin = karta_tools::find_browser()
            .context("Chrome or Chromium is not installed (`karta onboard browser` can install it)")?;
        // Agent names have no dot, so this can't be another agent's.
        let profile = self.profiles.join(match kind {
            Kind::Web => agent.to_string(),
            Kind::Preview => format!("{agent}.previews"),
        });
        std::fs::create_dir_all(&profile)?;
        // A crash or a power cut leaves this lock behind; this process is the
        // only one that uses the profile.
        let _ = std::fs::remove_file(profile.join("SingletonLock"));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let rule = Connections { kind, policy: self.policy.clone(), previews: self.previews.clone() };
        let proxy = Stop(tokio::spawn(proxy::serve_tcp(listener, Arc::new(rule))));
        let watch = Watch::new(self.policy.clone());
        let chrome = pipe::Chrome::start(&bin, &profile, port).await?;
        let config = HandlerConfig {
            ignore_https_errors: false,
            viewport: None,
            request_timeout: Duration::from_secs(45),
            ..Default::default()
        };
        let connected = async {
            let (browser, mut handler) = Browser::connect_with_config(chrome.url.clone(), config).await?;
            tokio::spawn(async move { while handler.next().await.is_some() {} });
            let page = browser.new_page("about:blank").await?;
            page.evaluate_on_new_document(INIT_JS).await?;
            watch.start(&page).await?;
            anyhow::Ok((browser, page))
        };
        let (browser, page) = connected.await.map_err(|e| {
            let log = std::fs::read_to_string(profile.join("chrome.log")).unwrap_or_default();
            let last: Vec<&str> = log.lines().rev().take(3).collect();
            e.context(format!("Chrome did not start: {}", last.join(" | ")))
        })?;
        let (child, bridge) = chrome.into_parts();
        Ok(Session {
            browser,
            child,
            _bridge: bridge,
            page,
            used: Instant::now(),
            kind,
            watch,
            found: false,
            _proxy: proxy,
        })
    }

    /// Close browsers that have been idle; call this every minute or so.
    pub async fn reap(&self, idle: Duration) {
        let slots: Vec<Slot> = self.sessions.lock().await.values().cloned().collect();
        for slot in slots {
            // Locked = in use right now.
            let Ok(mut s) = slot.try_lock() else { continue };
            if s.as_ref().is_some_and(|s| s.used.elapsed() >= idle) {
                close(s.take()).await;
            }
        }
    }

    pub async fn run_reaper(self: Arc<Self>) {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            self.reap(IDLE).await;
        }
    }

    pub async fn close_all(&self) {
        for (_, slot) in self.sessions.lock().await.drain() {
            close(slot.lock().await.take()).await;
        }
    }
}

async fn close(s: Option<Session>) {
    if let Some(mut s) = s {
        let _ = tokio::time::timeout(Duration::from_secs(5), s.browser.close()).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), s.child.wait()).await;
        let _ = s.child.kill().await;
    }
}

impl Session {
    async fn js(&self, expr: &str) -> anyhow::Result<Value> {
        // Installing the helpers is cheap, and they are gone after navigation.
        let code = format!("{PAGE_JS};{expr}");
        let r = self.page.evaluate_expression(code).await?;
        Ok(r.value().cloned().unwrap_or(Value::Null))
    }

    async fn settle(&self) {
        // Wait until the page stops loading and its text stops changing.
        let probe = "document.readyState + (document.body ? document.body.innerText.length : 0)";
        let start = Instant::now();
        let (mut last, mut same) = (Value::Null, 0);
        while start.elapsed() < Duration::from_secs(8) && same < 2 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let now = match self.page.evaluate_expression(probe).await {
                Ok(v) => v.value().cloned().unwrap_or(Value::Null),
                Err(_) => Value::Null, // navigating
            };
            let done = now.as_str().is_some_and(|s| s.starts_with("complete"));
            same = if done && now == last { same + 1 } else { 0 };
            last = now;
        }
    }

    async fn snapshot(&self, ctx: &ToolCtx) -> anyhow::Result<String> {
        let site = self.site().await;
        self.watch.now_at(site.as_ref());
        if let Some(url) = self.watch.take_stopped() {
            ctx.note(format!(
                "the page tried to go to {url} and was stopped; use browser_open if you need it"
            ));
        }
        if self.found && self.kind == Kind::Web && site.is_some_and(|s| !self.watch.is_local(&s)) {
            let links =
                self.js("JSON.stringify([...document.links].slice(0, 3000).map(a => a.href))").await?;
            let links: Vec<String> = serde_json::from_str(links.as_str().unwrap_or("[]")).unwrap_or_default();
            ctx.saw(links.iter().filter_map(|l| Url::parse(l).ok()));
        }
        let raw = self.js(&format!("__karta.snapshot({MAX_TEXT})")).await?;
        let v: Value = serde_json::from_str(raw.as_str().context("the page did not answer")?)?;
        let url = v["url"].as_str().unwrap_or_default();
        let mut s = format!(
            "{} — {url}\n\n{}",
            v["title"].as_str().unwrap_or_default(),
            v["text"].as_str().unwrap_or_default()
        );
        if v["more"].as_u64().unwrap_or(0) > 0 {
            s.push_str(&format!("\n…[{} more characters on this page]", v["more"]));
        }
        let lines = |k: &str| {
            v[k].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join("\n")
        };
        s.push_str(&format!("\n\nControls (seen {}% of the page):\n{}", v["scroll"], lines("items")));
        let dialogs = lines("dialogs");
        if !dialogs.is_empty() {
            s.push_str(&format!("\n\nThe page showed a dialog:\n{dialogs}"));
            ctx.note("to answer OK to the dialog, repeat the click with accept_dialog=true");
        }
        Ok(format!("{url}\n{s}"))
    }

    async fn key(&self, key: &str) -> anyhow::Result<()> {
        let (code, vk, text) = match key {
            "Enter" => ("Enter", 13, Some("\r")),
            "Tab" => ("Tab", 9, None),
            "Escape" => ("Escape", 27, None),
            "ArrowDown" => ("ArrowDown", 40, None),
            "ArrowUp" => ("ArrowUp", 38, None),
            other => bail!("key `{other}` is not supported (Enter, Tab, Escape, ArrowDown, ArrowUp)"),
        };
        for kind in [DispatchKeyEventType::KeyDown, DispatchKeyEventType::KeyUp] {
            let mut p = DispatchKeyEventParams::builder()
                .r#type(kind.clone())
                .key(key)
                .code(code)
                .windows_virtual_key_code(vk);
            if let (Some(t), DispatchKeyEventType::KeyDown) = (text, kind) {
                p = p.text(t);
            }
            self.page.execute(p.build().map_err(anyhow::Error::msg)?).await?;
        }
        Ok(())
    }

    async fn png(&self) -> anyhow::Result<Vec<u8>> {
        let p = ScreenshotParams::builder().format(CaptureScreenshotFormat::Png).build();
        Ok(self.page.screenshot(p).await?)
    }

    async fn site(&self) -> Option<Site> {
        let url = self.page.url().await.ok().flatten()?;
        Site::of(&Url::parse(&url).ok()?).ok()
    }

    async fn host(&self) -> String {
        let url = self.page.url().await.ok().flatten().unwrap_or_default();
        url.split('/').take(3).collect::<Vec<_>>().join("/")
    }
}

fn check_url(url: &str) -> anyhow::Result<Url> {
    match Url::parse(url) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => Ok(url),
        _ => bail!("only http:// and https:// pages can be opened"),
    }
}

struct Open(Arc<Browsers>);
struct Snapshot(Arc<Browsers>);
struct Act(Arc<Browsers>);
struct Shot(Arc<Browsers>, Arc<Vision>);

pub fn register(reg: &mut ToolRegistry, b: Arc<Browsers>, vision: Arc<Vision>) {
    reg.register(Arc::new(Open(b.clone())));
    reg.register(Arc::new(Snapshot(b.clone())));
    reg.register(Arc::new(Act(b.clone())));
    reg.register(Arc::new(Shot(b, vision)));
}

const NOT_OPEN: &str = "no page is open; use browser_open first";

#[async_trait]
impl Tool for Open {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser_open".into(),
            description: "Open a URL in your browser (keeps you logged in between sessions). Returns the page text and numbered \
                          controls. An address you made up yourself asks your owner first, unless the site is approved. Of this \
                          machine, only running previews can be opened. Open the `browser` skill for tips."
                .into(),
            parameters: json!({"type": "object", "properties": {"url": {"type": "string"}}, "required": ["url"]}),
        }
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let url = args["url"].as_str().context("missing `url`")?;
        let mut url = check_url(url)?;
        let site = Site::of(&url)?;
        let kind = if self.0.previews.has(&site) { Kind::Preview } else { Kind::Web };
        let found = kind == Kind::Web && ctx.has_seen(&url);
        let slot = self.0.slot(&ctx.agent).await;
        let mut slot = slot.lock().await;
        // Chrome may have crashed since the last call.
        let alive = match slot.as_ref() {
            Some(s) => s.kind == kind && s.page.evaluate_expression("1").await.is_ok(),
            None => false,
        };
        // Ask before starting Chrome for nothing.
        let mut allowed = None;
        if found {
            self.0.policy.open_for(ctx, &site)?;
        } else if kind == Kind::Web && !(alive && slot.as_ref().is_some_and(|s| s.watch.may(&site))) {
            self.0.policy.allow(ctx, &site, &format!("Address: {}", short(&url))).await?;
            allowed = Some(site);
        }
        if !alive {
            close(slot.take()).await;
            *slot = Some(self.0.launch(&ctx.agent, kind).await?);
        }
        let s = slot.as_mut().expect("just set");
        s.used = Instant::now();
        // Previews need no watch: their proxy knows only approved sites.
        s.watch.strict.store(!found && kind == Kind::Web, Ordering::SeqCst);
        s.found = found;
        s.watch.take_stopped();
        for _ in 0..10 {
            if let Some(site) = allowed.take() {
                s.watch.allow(site);
            }
            let opened = s.page.goto(url.as_str()).await;
            if opened.is_ok() {
                s.settle().await;
            }
            let Some(next) = s.watch.take_stopped() else {
                opened.with_context(|| format!("opening {url}"))?;
                return s.snapshot(ctx).await;
            };
            // It redirects to a new site, and the agent made up the address.
            let site = Site::of(&next)?;
            self.0
                .policy
                .allow(ctx, &site, &format!("Redirected from {}\nto {}", short(&url), short(&next)))
                .await?;
            (allowed, url) = (Some(site), next);
        }
        bail!("too many redirects")
    }
}

#[async_trait]
impl Tool for Snapshot {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser_snapshot".into(),
            description: "Read the open page again: text and numbered controls.".into(),
            parameters: json!({"type": "object", "properties": {}}),
        }
    }

    async fn call(&self, ctx: &ToolCtx, _args: Value) -> anyhow::Result<String> {
        let slot = self.0.slot(&ctx.agent).await;
        let mut slot = slot.lock().await;
        let s = slot.as_mut().context(NOT_OPEN)?;
        s.used = Instant::now();
        s.snapshot(ctx).await
    }
}

#[async_trait]
impl Tool for Act {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser_act".into(),
            description: "Do one thing on the open page, using a control number from the latest snapshot. Returns the new snapshot. \
                          Buying, sending, publishing, deleting and typing secrets ask the owner first."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["click", "type", "select", "key", "scroll_down", "scroll_up", "back"]},
                    "ref": {"type": "integer", "description": "Control number (click, type, select)"},
                    "text": {"type": "string", "description": "type: replaces the field's text, or secret://name; select: the option; key: Enter, Tab, Escape, ArrowDown, ArrowUp"},
                    "enter": {"type": "boolean", "description": "type: press Enter afterwards"},
                    "accept_dialog": {"type": "boolean", "description": "click: answer OK if the page asks to confirm"}
                },
                "required": ["action"]
            }),
        }
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let action = args["action"].as_str().context("missing `action`")?;
        let text = args["text"].as_str().unwrap_or_default();
        let slot = self.0.slot(&ctx.agent).await;
        let mut slot = slot.lock().await;
        let s = slot.as_mut().context(NOT_OPEN)?;
        s.used = Instant::now();
        let host = s.host().await;

        let target = match action {
            "click" | "type" | "select" => {
                let n = args["ref"].as_u64().context("missing `ref`")?;
                let raw = s.js(&format!("__karta.describe({n})")).await?;
                let v: Value = serde_json::from_str(raw.as_str().unwrap_or("null"))?;
                if v.is_null() {
                    bail!(
                        "control {n} is not on the page any more; use the numbers from a new browser_snapshot"
                    );
                }
                Some((n, v))
            }
            _ => None,
        };
        let field =
            |k: &str| target.as_ref().and_then(|(_, v)| v[k].as_str()).unwrap_or_default().to_string();
        let accept = action == "click" && args["accept_dialog"].as_bool() == Some(true);
        let enter = (action == "type" && args["enter"].as_bool() == Some(true))
            || (action == "key" && text == "Enter");

        let secret = if action == "type" { parse_handle(text) } else { None };
        let mut why = Vec::new();
        if action == "click" && (accept || looks_risky(&field("label"))) {
            let extra = if accept { " and answer OK to its confirmation" } else { "" };
            why.push(format!("click \"{}\"{extra}", field("label")));
        }
        if let Some(name) = secret {
            why.push(format!("type secret://{name} into \"{}\"", field("label")));
        }
        if enter {
            // For a bare Enter, look at the focused field's form.
            let submit = if action == "key" {
                let js = "(() => { const f = document.activeElement && document.activeElement.form; const b = f && [...f.elements].find(b => b.type === 'submit'); return b ? (b.innerText || b.value || 'submit') : '' })()";
                s.js(js).await?.as_str().unwrap_or_default().to_string()
            } else {
                field("submit")
            };
            if looks_risky(&submit) {
                why.push(format!("press Enter, which submits the form (\"{submit}\")"));
            }
        }
        // A page can read what is typed, without anyone pressing Send.
        let site = s.site().await;
        let mut allowed = None;
        if action == "type" {
            let site = site.clone().context("this page has no site, so nothing can be typed into it")?;
            let preview = s.kind == Kind::Preview && self.0.previews.has(&site);
            if !preview && !s.watch.may(&site) {
                // The question about a secret names the site too.
                if secret.is_none() {
                    let what = format!("Typing into a page there: \"{}\"", cut(text, 300));
                    self.0.policy.allow(ctx, &site, &what).await?;
                }
                allowed = Some(site);
            }
            s.found = false;
        }
        if !why.is_empty() {
            ctx.authorize("browser", format!("on {host}: {}", why.join(", then ")), Risk::High).await?;
        }

        // Only now: the owner may have refused to type the secret.
        if let Some(site) = allowed {
            s.watch.allow(site);
        }
        // The page may have moved on while the owner was deciding.
        if s.site().await != site {
            bail!("the page changed to another site meanwhile; look at it again with browser_snapshot");
        }
        if matches!(action, "click" | "select" | "key") || enter {
            // From here the page's own links and buttons decide where it goes.
            s.watch.strict.store(false, Ordering::SeqCst);
        }

        match (action, &target) {
            ("click", Some((n, v))) => {
                s.js(&format!("__karta.accept = {accept}")).await?;
                let done = if v["covered"].as_bool() == Some(true) {
                    s.js(&format!("__karta.click({n})")).await.map(drop)
                } else {
                    let p = Point::new(v["x"].as_f64().unwrap_or(0.0), v["y"].as_f64().unwrap_or(0.0));
                    s.page.click(p).await.map(drop).map_err(Into::into)
                };
                // The approval was for this click only, not for later dialogs.
                s.settle().await;
                s.js("__karta.accept = false").await?;
                done?;
            }
            ("type", Some((n, _))) => {
                let value = match secret {
                    Some(name) => ctx.secrets.resolve(name, "browser").await?.expose_secret().to_string(),
                    None => text.to_string(),
                };
                if s.js(&format!("__karta.focus({n})")).await? != Value::Bool(true) {
                    bail!("control {n} can't be typed into");
                }
                if s.site().await != site {
                    bail!("the page changed to another site; nothing was typed");
                }
                s.page.execute(InsertTextParams::new(value)).await?;
                if enter {
                    s.key("Enter").await?;
                }
            }
            ("select", Some((n, _))) => {
                if s.js(&format!("__karta.choose({n}, {})", json!(text))).await? != Value::Bool(true) {
                    bail!("no option \"{text}\" in control {n}");
                }
            }
            ("key", _) => s.key(text).await?,
            ("scroll_down", _) => drop(s.js("window.scrollBy(0, innerHeight * 0.8)").await?),
            ("scroll_up", _) => drop(s.js("window.scrollBy(0, -innerHeight * 0.8)").await?),
            ("back", _) => drop(s.js("history.back()").await?),
            _ => bail!("unknown action `{action}`"),
        }
        s.settle().await;
        s.snapshot(ctx).await
    }
}

#[async_trait]
impl Tool for Shot {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "browser_screenshot".into(),
            description: "Take a picture of the open page. With `question`, a vision model answers it (layout, images, charts); with \
                          `save_as`, the PNG is saved in the workspace (e.g. to send with send_message)."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {"question": {"type": "string"}, "save_as": {"type": "string", "description": "e.g. shots/home.png"}}
            }),
        }
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let png = {
            let slot = self.0.slot(&ctx.agent).await;
            let mut slot = slot.lock().await;
            let s = slot.as_mut().context(NOT_OPEN)?;
            s.used = Instant::now();
            s.png().await?
        };
        let mut out = Vec::new();
        if let Some(p) = args["save_as"].as_str().filter(|p| !p.is_empty()) {
            let path = karta_tools::fs::confine(&ctx.workspace, p)?;
            if let Some(d) = path.parent() {
                tokio::fs::create_dir_all(d).await?;
            }
            tokio::fs::write(&path, &png).await?;
            out.push(format!("saved {p}"));
        }
        if let Some(q) = args["question"].as_str().filter(|q| !q.is_empty()) {
            out.push(self.1.ask(q, &png).await?);
        }
        if out.is_empty() {
            bail!("give `question`, `save_as` or both");
        }
        Ok(out.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn risky_labels() {
        for l in ["Buy now", "Delete account", "SEND", "Submit order", "Post reply", "Sign up"] {
            assert!(looks_risky(l), "{l}");
        }
        for l in ["Search", "Next", "Log in", "Documentation", "Postgres guide", "Sender settings"] {
            assert!(!looks_risky(l), "{l}");
        }
        assert!(check_url("file:///etc/passwd").is_err() && check_url("https://a.b").is_ok());
    }
}
