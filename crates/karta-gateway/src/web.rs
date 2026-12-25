//! HTTP routes.

use std::path::Path as FsPath;
use std::sync::Arc;
use std::time::Instant;

use axum::Router;
use axum::extract::{Form, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use karta_net::policy::Sites;
use secrecy::SecretString;
use serde::Deserialize;

use crate::{Artifact, Gateway};

pub const LOGIN_HEADER: &str = "tailscale-user-login";

pub fn router(gw: Arc<Gateway>) -> Router {
    Router::new()
        .route("/", get(dashboard))
        .route("/home", get(dashboard))
        .route("/oxanium.woff2", get(font))
        .route("/vault/new/{token}", get(secret_form).post(secret_submit))
        .route("/link/{token}", get(link_form).post(link_submit))
        .route("/a/{id}", get(artifact_root))
        .route("/a/{id}/", get(artifact_root))
        .route("/a/{id}/{*rest}", get(artifact_path))
        .route("/d/{id}", get(artifact_root))
        .route("/p/{id}", get(open_preview))
        .route("/p/{id}/", get(open_preview))
        .route("/p/{id}/logs", get(preview_logs))
        .fallback(async || err(StatusCode::NOT_FOUND, "Nothing here. If this was a preview, it has stopped."))
        .layer(axum::middleware::from_fn_with_state(gw.clone(), crate::proxy::choose))
        .with_state(gw)
}

/// Oxanium, under the SIL Open Font License (see oxanium-LICENSE.txt).
async fn font() -> impl IntoResponse {
    let headers = [(header::CONTENT_TYPE, "font/woff2"), (header::CACHE_CONTROL, "public, max-age=604800")];
    (headers, include_bytes!("oxanium.woff2"))
}

pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

pub fn page(title: &str, body: &str) -> Html<String> {
    Html(format!(
        "<!doctype html><html lang=en><head><meta charset=utf-8>\
         <meta name=viewport content='width=device-width,initial-scale=1,viewport-fit=cover'>\
         <meta name=referrer content=no-referrer><title>{t}</title><style>{css}</style></head><body>{body}</body></html>",
        css = include_str!("page.css"),
        t = esc(title)
    ))
}

pub(crate) fn err(status: StatusCode, msg: &str) -> Response {
    (status, page("Karta", &format!("<h2>{}</h2><p>{}</p>", status.as_u16(), esc(msg)))).into_response()
}

/// The visitor's Tailscale login, if the request came through `tailscale serve`.
fn login(headers: &HeaderMap) -> Option<String> {
    headers.get(LOGIN_HEADER).and_then(|v| v.to_str().ok()).map(str::to_string).filter(|s| !s.is_empty())
}

/// Allowlisted visitors only (or anyone in local dev mode).
pub async fn require_identity(gw: &Gateway, headers: &HeaderMap) -> Result<String, Response> {
    if !gw.cfg.require_tailscale_identity {
        return Ok(login(headers).unwrap_or_else(|| "local-dev".into()));
    }
    match login(headers) {
        Some(l) if gw.login_allowed(&l).await => Ok(l),
        Some(l) => Err(err(
            StatusCode::FORBIDDEN,
            &format!("{l} is not allowed. Send /setup to your lead bot to link this login."),
        )),
        None => Err(err(StatusCode::FORBIDDEN, "Open this page through your tailnet URL.")),
    }
}

async fn dashboard(State(gw): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    let who = match require_identity(&gw, &headers).await {
        Ok(w) => w,
        Err(r) => return r,
    };
    let mut body = format!("<h1>Karta</h1><p class=muted>Signed in as {}</p>", esc(&who));
    body.push_str("<h3>Previews</h3><ul>");
    for p in gw.previews.list().await {
        body.push_str(&format!(
            "<li><a href='{u}'>{n}</a><br><code>{c}</code><br><a href='/p/{id}/logs'>Show logs</a></li>",
            u = esc(&p.url),
            n = esc(&p.title),
            c = esc(&p.command),
            id = esc(&p.id)
        ));
    }
    body.push_str("</ul><h3>Files &amp; diffs</h3><ul>");
    for (id, title) in gw.artifacts().await {
        body.push_str(&format!("<li><a href='/a/{id}/'>{}</a></li>", esc(&title)));
    }
    body.push_str("</ul><h3>Keys being requested</h3><ul>");
    for (name, agent) in gw.pending_secret_names().await {
        body.push_str(&format!(
            "<li><code>{}</code> for {} (open the link sent on Telegram)</li>",
            esc(&name),
            esc(&agent)
        ));
    }
    body.push_str("</ul><p class=muted>Approvals happen on Telegram only. <a href='/console'>Open the console</a> to change agents, skills, memory and settings.</p>");
    page("Karta", &body).into_response()
}

// ---- key entry ----------------------------------------------------------

async fn secret_form(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> Response {
    if let Err(r) = require_identity(&gw, &headers).await {
        return r;
    }
    let reqs = gw.secret_requests.lock().await;
    let Some(req) = reqs.get(&token).filter(|r| r.expires > Instant::now()) else {
        return err(StatusCode::GONE, "This link has expired or was already used. Ask the agent again.");
    };
    let body = format!(
        "<h2>Add <code>{name}</code></h2><p><b>{agent}</b> needs this key: {reason}</p>\
         <form method=post autocomplete=off>\
         <label>Value<input type=password name=value required autofocus></label>\
         <label>Allowed for (tools or servers, separated by commas)<input name=scopes value='{scopes}' autocapitalize=none autocorrect=off spellcheck=false></label>\
         <button type=submit>Save to vault</button></form>\
         <p class=muted>It goes straight into the encrypted vault. The agent only ever sees <code>secret://{name}</code>.</p>",
        name = esc(&req.name),
        agent = esc(&req.agent),
        reason = esc(&req.reason),
        scopes = esc(&req.scopes.join(", ")),
    );
    no_store(page("Add key", &body).into_response())
}

#[derive(Deserialize)]
struct SecretForm {
    value: String,
    #[serde(default)]
    scopes: String,
}

async fn secret_submit(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(token): Path<String>,
    Form(form): Form<SecretForm>,
) -> Response {
    if let Err(r) = require_identity(&gw, &headers).await {
        return r;
    }
    let req = {
        let mut reqs = gw.secret_requests.lock().await;
        match reqs.remove(&token) {
            Some(r) if r.expires > Instant::now() => r,
            _ => {
                return err(
                    StatusCode::GONE,
                    "This link has expired or was already used. Ask the agent again.",
                );
            }
        }
    };
    let value = form.value.trim().to_string();
    if value.is_empty() {
        return err(StatusCode::BAD_REQUEST, "Empty value; nothing saved. Ask the agent for a new link.");
    }
    let mut scopes: Vec<String> =
        form.scopes.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    if scopes.is_empty() {
        scopes = req.scopes.clone();
    }
    if let Err(e) = gw.vault.put(&req.name, SecretString::from(value), scopes.clone()).await {
        tracing::error!("saving secret failed: {e}");
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Could not save to the vault.");
    }
    tracing::info!(name = %req.name, agent = %req.agent, "secret saved from tailnet page");
    if let Some(tx) = req.done {
        let _ = tx.send(scopes.clone());
    }
    no_store(page("Saved", &format!("<h2>Saved ✅</h2><p><code>secret://{}</code> is in the vault (allowed for {}). You can close this tab.</p>", esc(&req.name), esc(&scopes.join(", ")))).into_response())
}

fn no_store(mut r: Response) -> Response {
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

// ---- device linking -----------------------------------------------------

async fn link_form(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> Response {
    let Some(who) = login(&headers) else {
        return err(StatusCode::FORBIDDEN, "Open this link on a device connected to your tailnet.");
    };
    if !gw.link_tokens.lock().await.get(&token).is_some_and(|e| *e > Instant::now()) {
        return err(StatusCode::GONE, "This link has expired. Start again with `karta onboard link`.");
    }
    no_store(page("Link device", &format!("<h2>Allow {}?</h2><p>This login will be able to open previews and add keys for Karta.</p><form method=post><button>Allow</button></form>", esc(&who))).into_response())
}

async fn link_submit(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> Response {
    let Some(who) = login(&headers) else {
        return err(StatusCode::FORBIDDEN, "Open this link on a device connected to your tailnet.");
    };
    let valid = gw.link_tokens.lock().await.remove(&token).is_some_and(|e| e > Instant::now());
    if !valid {
        return err(StatusCode::GONE, "This link has expired. Start again with `karta onboard link`.");
    }
    if let Err(e) = gw.add_login(&who).await {
        tracing::error!("saving login failed: {e}");
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Could not save.");
    }
    tracing::info!(login = %who, "tailnet login linked");
    page(
        "Linked",
        &format!("<h2>Linked ✅</h2><p>{} can now use Karta's previews and key page.</p>", esc(&who)),
    )
    .into_response()
}

// ---- artifacts ----------------------------------------------------------

async fn artifact_root(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    serve_artifact(&gw, &headers, &id, "").await
}

async fn artifact_path(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path((id, rest)): Path<(String, String)>,
) -> Response {
    serve_artifact(&gw, &headers, &id, &rest).await
}

/// For everything agents write. Scripts run, but as a stranger to Karta's pages,
/// and they can load from and send to `base`, their own address, and approved
/// sites only: a page could otherwise carry something private elsewhere.
///
/// Browsers have no rule for the rest: a page can still go to another address by
/// itself, have one fetched ahead of time (speculation rules), or use WebRTC.
pub fn page_policy(base: &str, sites: &Sites) -> String {
    // Safari doesn't count a sandboxed page's own address as 'self' when a script fetches.
    let approved: String = sites.sources().iter().map(|s| format!(" {s}")).collect();
    let own = format!("'self' {base} {}{approved}", base.replacen("http", "ws", 1));
    [
        "sandbox allow-scripts allow-forms allow-modals allow-popups allow-popups-to-escape-sandbox allow-downloads",
        &format!("default-src {own} 'unsafe-inline' 'unsafe-eval' data: blob:"),
        // The first doesn't cover these.
        &format!("form-action 'self' {base}{approved}"),
        "base-uri 'self'",
        "object-src 'none'",
    ]
    .join("; ")
}

/// Send [`page_policy`], and stop the browser from telling other sites about the page.
pub(crate) fn restrict(h: &mut HeaderMap, base: &str, sites: &Sites) {
    // Added to the page's own policy, if it has one, which can only make it stricter.
    let policy = HeaderValue::try_from(page_policy(base, sites))
        .unwrap_or(HeaderValue::from_static("sandbox; default-src 'none'"));
    h.append(header::CONTENT_SECURITY_POLICY, policy);
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::X_DNS_PREFETCH_CONTROL, HeaderValue::from_static("off"));
}

/// Agents write these pages. They get an origin of their own (the CSP sandbox),
/// so their scripts can't read the console's session or act as its user.
/// Module scripts and fetches of sibling files then need CORS; the random id in
/// the address is what protects the content.
async fn serve_artifact(gw: &Gateway, headers: &HeaderMap, id: &str, rest: &str) -> Response {
    let mut r = find_artifact(gw, headers, id, rest).await;
    let h = r.headers_mut();
    restrict(h, &gw.base_url(), &gw.policy.sites);
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    r
}

async fn find_artifact(gw: &Gateway, headers: &HeaderMap, id: &str, rest: &str) -> Response {
    if let Err(r) = require_identity(gw, headers).await {
        return r;
    }
    match gw.artifact(id).await {
        None => err(StatusCode::NOT_FOUND, "No such preview."),
        Some(Artifact::Html { html, .. }) => Html(html).into_response(),
        Some(Artifact::Path { path, title }) => {
            if path.is_file() {
                if rest.is_empty() || path.file_name().is_some_and(|n| n == rest) {
                    return file_response(&path).await;
                }
                // The page asks for its own styles, scripts and images. They
                // are next to it; hidden files (.env, .git) are none of those.
                let page = path.extension().is_some_and(|e| e == "html" || e == "htm");
                return match path.parent().filter(|_| page).and_then(|f| karta_tools::fs::visible(f, rest)) {
                    Some(file) => file_response(&file).await,
                    None => err(StatusCode::NOT_FOUND, "Not found."),
                };
            }
            let target = match karta_tools::fs::confine(&path, if rest.is_empty() { "." } else { rest }) {
                Ok(t) => t,
                Err(_) => return err(StatusCode::FORBIDDEN, "Outside the preview."),
            };
            if target.is_file() {
                return file_response(&target).await;
            }
            if target.join("index.html").is_file() {
                return file_response(&target.join("index.html")).await;
            }
            if target.is_dir() {
                return listing(&title, id, rest, &target).await;
            }
            err(StatusCode::NOT_FOUND, "Not found.")
        }
    }
}

async fn file_response(p: &FsPath) -> Response {
    match tokio::fs::read(p).await {
        Ok(bytes) => {
            let mime = mime_guess::from_path(p).first_or_octet_stream();
            ([(header::CONTENT_TYPE, mime.to_string())], bytes).into_response()
        }
        Err(_) => err(StatusCode::NOT_FOUND, "Not found."),
    }
}

async fn listing(title: &str, id: &str, rest: &str, dir: &FsPath) -> Response {
    let mut names = Vec::new();
    if let Ok(mut rd) = tokio::fs::read_dir(dir).await {
        while let Ok(Some(e)) = rd.next_entry().await {
            let mut n = e.file_name().to_string_lossy().to_string();
            if e.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
                n.push('/');
            }
            names.push(n);
        }
    }
    names.sort();
    let base = if rest.is_empty() {
        format!("/a/{id}/")
    } else {
        format!("/a/{id}/{}/", rest.trim_end_matches('/'))
    };
    let items: String =
        names.iter().map(|n| format!("<li><a href='{}{}'>{}</a></li>", esc(&base), esc(n), esc(n))).collect();
    page(title, &format!("<h2>{}</h2><ul>{items}</ul>", esc(title))).into_response()
}

/// Make this preview the one its visitor sees at `/` (see `proxy`).
async fn open_preview(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let who = match require_identity(&gw, &headers).await {
        Ok(w) => w,
        Err(r) => return r,
    };
    if gw.previews.address(&id).await.is_none() {
        return err(StatusCode::NOT_FOUND, "This preview has stopped. Ask your agent to start it again.");
    }
    gw.open_previews.lock().await.insert(who, id);
    no_store(axum::response::Redirect::to("/").into_response())
}

async fn preview_logs(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = require_identity(&gw, &headers).await {
        return r;
    }
    match gw.previews.logs(&id).await {
        Some(lines) => {
            page("Logs", &format!("<h2>Logs: {}</h2><pre>{}</pre>", esc(&id), esc(&lines.join("\n"))))
                .into_response()
        }
        None => err(StatusCode::NOT_FOUND, "No such preview."),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{Gateway, PreviewManager};
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use karta_core::config::GatewayConfig;
    use karta_core::secret::SecretStore;
    use karta_net::policy::Policy;
    use secrecy::ExposeSecret;
    use tower::ServiceExt;

    #[derive(Default)]
    pub(crate) struct MemVault(tokio::sync::Mutex<Vec<(String, String, Vec<String>)>>);

    #[async_trait::async_trait]
    impl SecretStore for MemVault {
        async fn resolve(&self, name: &str, _: &str) -> anyhow::Result<SecretString> {
            self.0
                .lock()
                .await
                .iter()
                .find(|e| e.0 == name)
                .map(|e| SecretString::from(e.1.clone()))
                .ok_or_else(|| anyhow::anyhow!("missing"))
        }
        async fn put(&self, name: &str, v: SecretString, scopes: Vec<String>) -> anyhow::Result<()> {
            self.0.lock().await.push((name.into(), v.expose_secret().into(), scopes));
            Ok(())
        }
        async fn list(&self) -> anyhow::Result<Vec<karta_core::SecretMeta>> {
            Ok(vec![])
        }
        async fn remove(&self, _: &str) -> anyhow::Result<bool> {
            Ok(false)
        }
        async fn values_for_redaction(&self) -> Vec<SecretString> {
            vec![]
        }
    }

    pub(crate) fn gateway(dir: &std::path::Path) -> (Arc<Gateway>, Arc<MemVault>) {
        gw(dir)
    }

    fn gw(dir: &std::path::Path) -> (Arc<Gateway>, Arc<MemVault>) {
        let vault = Arc::new(MemVault::default());
        let cfg = GatewayConfig {
            allowed_logins: vec!["me@example.com".into()],
            public_host: Some("box.tail1.ts.net".into()),
            ..Default::default()
        };
        let previews = PreviewManager::new(cfg.clone(), dir.to_path_buf());
        (Gateway::new(cfg, vault.clone(), previews, dir.join("state"), Policy::new(Arc::default())), vault)
    }

    fn req(method: &str, uri: &str, login: Option<&str>, body: &str) -> Request<Body> {
        let mut b = Request::builder().method(method).uri(uri);
        if let Some(l) = login {
            b = b.header(LOGIN_HEADER, l);
        }
        if method == "POST" {
            b = b.header("content-type", "application/x-www-form-urlencoded");
        }
        b.body(Body::from(body.to_string())).unwrap()
    }

    async fn body(r: Response) -> String {
        String::from_utf8(r.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
    }

    #[tokio::test]
    async fn header_alone_is_not_enough_and_tokens_are_single_use() {
        let dir = tempfile::tempdir().unwrap();
        let (gw, vault) = gw(dir.path());
        let app = router(gw.clone());

        // No identity / wrong identity → 403.
        assert_eq!(
            app.clone().oneshot(req("GET", "/", None, "")).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone().oneshot(req("GET", "/", Some("evil@x.com"), "")).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        // A forged allowlisted header still can't save a key without the token.
        let r = app
            .clone()
            .oneshot(req("POST", "/vault/new/guessed", Some("me@example.com"), "value=pwned"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::GONE);
        assert!(vault.0.lock().await.is_empty());

        // Proper flow.
        let (url, rx) =
            gw.open_secret_request("github", vec!["shell".into()], "push the repo", "forge").await;
        assert!(url.starts_with("https://box.tail1.ts.net:8080/vault/new/"));
        let path = url.trim_start_matches("https://box.tail1.ts.net:8080");
        // GET shows the form, doesn't consume.
        let r = app.clone().oneshot(req("GET", path, Some("me@example.com"), "")).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(body(r).await.contains("github"));
        // Wrong login can't submit.
        assert_eq!(
            app.clone().oneshot(req("POST", path, Some("evil@x.com"), "value=x")).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        // Owner submits.
        let r = app
            .clone()
            .oneshot(req("POST", path, Some("me@example.com"), "value=ghp_123456&scopes=shell%2C+github-mcp"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(rx.await.unwrap(), vec!["shell", "github-mcp"]);
        assert_eq!(vault.0.lock().await[0].1, "ghp_123456");
        // Token is gone.
        assert_eq!(
            app.clone()
                .oneshot(req("POST", path, Some("me@example.com"), "value=again"))
                .await
                .unwrap()
                .status(),
            StatusCode::GONE
        );
    }

    #[tokio::test]
    async fn link_flow_adds_login() {
        let dir = tempfile::tempdir().unwrap();
        let (gw, _) = gw(dir.path());
        let app = router(gw.clone());
        let url = gw.open_link_token().await;
        let path = url.trim_start_matches("https://box.tail1.ts.net:8080");
        assert_eq!(
            app.clone().oneshot(req("POST", path, None, "")).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone().oneshot(req("POST", path, Some("phone@example.com"), "")).await.unwrap().status(),
            StatusCode::OK
        );
        assert!(gw.login_allowed("phone@example.com").await);
        assert_eq!(
            app.clone().oneshot(req("POST", path, Some("other@example.com"), "")).await.unwrap().status(),
            StatusCode::GONE
        );
    }

    #[tokio::test]
    async fn serves_artifacts_inside_root_only() {
        let dir = tempfile::tempdir().unwrap();
        let site = dir.path().join("site");
        std::fs::create_dir_all(&site).unwrap();
        std::fs::write(site.join("index.html"), "<h1>hello</h1>").unwrap();
        std::fs::write(dir.path().join("secret.txt"), "nope").unwrap();
        let (gw, _) = gw(dir.path());
        let id = gw.add_artifact(Artifact::Path { path: site, title: "site".into() }).await;
        let app = router(gw);
        let r =
            app.clone().oneshot(req("GET", &format!("/a/{id}/"), Some("me@example.com"), "")).await.unwrap();
        // Agent-made pages must not share the console's origin.
        let csp = r.headers()[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
        assert!(csp.starts_with("sandbox") && !csp.contains("allow-same-origin"));
        assert_eq!(body(r).await, "<h1>hello</h1>");
        let r = app
            .clone()
            .oneshot(req("GET", &format!("/a/{id}/../secret.txt"), Some("me@example.com"), ""))
            .await
            .unwrap();
        assert_ne!(r.status(), StatusCode::OK);
    }

    #[test]
    fn pages_can_only_talk_to_themselves() {
        let policy = page_policy("https://box.ts.net:8080", &Sites::default());
        let rule = |n: &str| policy.split("; ").find(|d| d.split(' ').next() == Some(n)).unwrap_or_default();
        assert!(!rule("sandbox").contains("allow-same-origin"));
        assert_eq!(
            rule("default-src"),
            "default-src 'self' https://box.ts.net:8080 wss://box.ts.net:8080 'unsafe-inline' 'unsafe-eval' data: blob:"
        );
        assert_eq!(rule("form-action"), "form-action 'self' https://box.ts.net:8080");
        assert_eq!(rule("base-uri"), "base-uri 'self'");
        assert_eq!(rule("object-src"), "object-src 'none'");
        assert!(!policy.contains('*') && !policy.contains("https: "));
    }
}
