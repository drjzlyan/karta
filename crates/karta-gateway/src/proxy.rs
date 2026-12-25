//! Dev-server previews through the gateway's own port.
//!
//! Only one port has to be reachable, so there is no address per preview.
//! Instead, opening `/p/<id>/` makes that preview the one its visitor sees at
//! `/`, and every path that isn't Karta's own goes to it. The app runs at the
//! root, so Vite, Next and absolute links work without rewriting anything.
//!
//! The price is that apps share an origin with the console, whose session key
//! is in the browser's storage. So every answer gets the CSP sandbox, without
//! `allow-same-origin`: the browser then treats the page as a stranger. That
//! also takes away its storage and cookies. `preview.js` stands in for the
//! first, and cookies are kept here, per preview.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use hyper_util::rt::TokioIo;

use crate::Gateway;
use crate::web::{LOGIN_HEADER, err, require_identity, restrict};

/// Pages larger than this are passed on without `preview.js`.
const MAX_PAGE: usize = 16 * 1024 * 1024;

/// The cookies an app has set, by name.
pub type Cookies = Arc<Mutex<BTreeMap<String, String>>>;

/// Runs before the gateway's routes: is this for Karta or for the open preview?
pub async fn choose(State(gw): State<Arc<Gateway>>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let mut parts = path.trim_start_matches('/').splitn(3, '/');
    let (first, second) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let ours = match first {
        "home" | "vault" | "link" | "oxanium.woff2" => true,
        "a" | "d" => gw.artifact(second).await.is_some(),
        "p" => gw.previews.address(second).await.is_some(),
        _ => false,
    };
    if ours {
        return next.run(req).await;
    }
    let who = match require_identity(&gw, req.headers()).await {
        Ok(w) => w,
        Err(r) => return r,
    };
    let open = gw.open_previews.lock().await.get(&who).cloned();
    match open {
        Some(id) => match gw.previews.address(&id).await {
            Some((port, cookies)) => forward(port, cookies, req, &gw).await,
            None => {
                gw.open_previews.lock().await.remove(&who);
                next.run(req).await
            }
        },
        None => next.run(req).await,
    }
}

/// May this request reach the app? Other websites' scripts may not. The app's
/// own pages are sandboxed, so they say `null`.
fn from_elsewhere(h: &HeaderMap) -> bool {
    let Some(origin) = h.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else { return false };
    let host = h.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or_default();
    origin != "null" && origin.split_once("://").map(|(_, o)| o) != Some(host)
}

async fn forward(port: u16, cookies: Cookies, req: Request, gw: &Gateway) -> Response {
    if from_elsewhere(req.headers()) {
        return err(StatusCode::FORBIDDEN, "Another website can't use this preview.");
    }
    let sandboxed = req.headers().get(header::ORIGIN).is_some_and(|o| o == "null");
    // To the browser, the page's own requests go to a stranger, so it asks first.
    if req.method() == Method::OPTIONS && req.headers().contains_key("access-control-request-method") {
        let mut r = StatusCode::NO_CONTENT.into_response();
        for (asked, allowed) in [
            ("access-control-request-method", header::ACCESS_CONTROL_ALLOW_METHODS),
            ("access-control-request-headers", header::ACCESS_CONTROL_ALLOW_HEADERS),
        ] {
            if let Some(v) = req.headers().get(asked) {
                r.headers_mut().insert(allowed, v.clone());
            }
        }
        finish(r.headers_mut(), sandboxed, gw);
        return r;
    }
    // A page the browser shows, not one that a script fetches.
    let shown = req.method() != Method::HEAD
        && req
            .headers()
            .get("sec-fetch-dest")
            .is_none_or(|d| d == "document" || d == "iframe" || d == "frame");
    match send(port, &cookies, req).await {
        Ok(mut r) => {
            clean_answer(r.headers_mut(), port, &cookies);
            finish(r.headers_mut(), sandboxed, gw);
            let html = r
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|t| t.starts_with("text/html"));
            if html && shown && !r.headers().contains_key(header::CONTENT_ENCODING) {
                r = with_script(r).await;
            }
            r
        }
        Err(e) => {
            tracing::warn!(port, "preview did not answer: {e:#}");
            let mut r =
                err(StatusCode::BAD_GATEWAY, "The app isn't answering. Ask your agent to start it again.");
            finish(r.headers_mut(), sandboxed, gw);
            r
        }
    }
}

/// Pass the request to the dev server on this machine.
async fn send(port: u16, cookies: &Cookies, mut req: Request) -> anyhow::Result<Response> {
    let upgrade = req.headers().contains_key(header::UPGRADE);
    let browser = upgrade.then(|| hyper::upgrade::on(&mut req));
    let path = req.uri().path_and_query().map_or("/", |p| p.as_str());
    *req.uri_mut() = path.parse::<Uri>()?;
    *req.version_mut() = axum::http::Version::HTTP_11;

    let h = req.headers_mut();
    drop_hop_by_hop(h, upgrade);
    // Dev servers refuse names they don't know, and compare it with the origin.
    let local = format!("localhost:{port}");
    if h.contains_key(header::ORIGIN) {
        h.insert(header::ORIGIN, HeaderValue::from_str(&format!("http://{local}"))?);
    }
    h.insert(header::HOST, HeaderValue::from_str(&local)?);
    for name in [
        LOGIN_HEADER,
        "tailscale-user-name",
        "tailscale-user-profile-pic",
        "x-forwarded-for",
        "x-forwarded-host",
        "x-forwarded-proto",
        "x-karta-session",
        "referer",
        "cookie",
        // Always a whole, readable answer: pages get a script added.
        "accept-encoding",
        "if-none-match",
        "if-modified-since",
    ] {
        h.remove(name);
    }
    let jar: Vec<String> = cookies.lock().expect("lock").iter().map(|(k, v)| format!("{k}={v}")).collect();
    if !jar.is_empty() {
        h.insert(header::COOKIE, HeaderValue::from_str(&jar.join("; "))?);
    }

    let stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(conn.with_upgrades());
    let mut answer = sender.send_request(req).await?;
    if answer.status() == StatusCode::SWITCHING_PROTOCOLS
        && let Some(browser) = browser
    {
        let app = hyper::upgrade::on(&mut answer);
        tokio::spawn(async move {
            if let (Ok(b), Ok(a)) = tokio::join!(browser, app) {
                let _ = tokio::io::copy_bidirectional(&mut TokioIo::new(b), &mut TokioIo::new(a)).await;
            }
        });
    }
    Ok(answer.map(Body::new))
}

fn drop_hop_by_hop(h: &mut HeaderMap, upgrade: bool) {
    let named: Vec<HeaderName> = h
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|n| n.trim().parse().ok())
        .collect();
    if upgrade {
        return; // "Connection: Upgrade" is the point
    }
    for n in named {
        h.remove(n);
    }
    for n in ["connection", "keep-alive", "proxy-connection", "te", "trailer", "upgrade"] {
        h.remove(n);
    }
}

fn clean_answer(h: &mut HeaderMap, port: u16, cookies: &Cookies) {
    {
        let mut jar = cookies.lock().expect("lock");
        for c in h.get_all(header::SET_COOKIE).iter().filter_map(|v| v.to_str().ok()) {
            keep_cookie(&mut jar, c);
        }
    }
    let upgrade = h.contains_key(header::UPGRADE);
    drop_hop_by_hop(h, upgrade);
    // These would act on the whole address, the console included.
    for n in
        ["set-cookie", "clear-site-data", "strict-transport-security", "service-worker-allowed", "alt-svc"]
    {
        h.remove(n);
    }
    // "http://localhost:5173/x" means nothing on a phone.
    if let Some(to) = h.get(header::LOCATION).and_then(|v| v.to_str().ok()) {
        let local = ["localhost", "127.0.0.1"]
            .iter()
            .find_map(|host| to.strip_prefix(&format!("http://{host}:{port}")))
            .filter(|rest| rest.is_empty() || rest.starts_with('/'))
            .map(|rest| if rest.is_empty() { "/" } else { rest }.to_string());
        if let Some(v) = local.and_then(|l| HeaderValue::from_str(&l).ok()) {
            h.insert(header::LOCATION, v);
        }
    }
}

fn keep_cookie(jar: &mut BTreeMap<String, String>, text: &str) {
    let mut parts = text.split(';');
    let Some((name, value)) = parts.next().and_then(|p| p.split_once('=')) else { return };
    let gone = parts.any(|p| {
        let (k, v) = p.trim().split_once('=').unwrap_or((p.trim(), ""));
        // Expiry dates are only used in practice to delete, with a year long past.
        (k.eq_ignore_ascii_case("max-age") && v.trim().parse::<i64>().is_ok_and(|n| n <= 0))
            || (k.eq_ignore_ascii_case("expires") && v.contains(" 1970 "))
            || (k.eq_ignore_ascii_case("expires") && v.contains("-1970 "))
    });
    if gone {
        jar.remove(name.trim());
    } else {
        jar.insert(name.trim().into(), value.trim().into());
    }
}

/// On everything that goes out, whatever the app says.
fn finish(h: &mut HeaderMap, sandboxed: bool, gw: &Gateway) {
    restrict(h, &gw.base_url(), &gw.policy.sites);
    // Different previews live at the same address.
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.append(header::VARY, HeaderValue::from_static("Origin"));
    h.remove(header::ACCESS_CONTROL_ALLOW_ORIGIN);
    h.remove(header::ACCESS_CONTROL_ALLOW_CREDENTIALS);
    if sandboxed {
        let names: Vec<&str> = h.keys().map(HeaderName::as_str).collect();
        if let Ok(v) = HeaderValue::from_str(&names.join(", ")) {
            h.insert(header::ACCESS_CONTROL_EXPOSE_HEADERS, v);
        }
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("null"));
        h.insert(header::ACCESS_CONTROL_ALLOW_CREDENTIALS, HeaderValue::from_static("true"));
    }
}

/// Put `preview.js` before the page's own scripts.
async fn with_script(r: Response) -> Response {
    let (mut parts, body) = r.into_parts();
    let known =
        parts.headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.parse::<usize>().ok());
    if known.is_some_and(|n| n > MAX_PAGE) {
        return Response::from_parts(parts, body);
    }
    let Ok(page) = axum::body::to_bytes(body, MAX_PAGE).await else {
        return err(
            StatusCode::BAD_GATEWAY,
            "The app stopped in the middle of the page, or it is too large.",
        );
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(insert_script(&page)))
}

fn insert_script(page: &[u8]) -> Bytes {
    // After <head …>, else after the doctype, else first.
    let lower = page[..page.len().min(64 * 1024)].to_ascii_lowercase();
    let find = |what: &[u8]| lower.windows(what.len()).position(|w| w == what);
    let end_of = |at: usize| lower[at..].iter().position(|b| *b == b'>').map(|n| at + n + 1);
    let head = find(b"<head>").or_else(|| find(b"<head "));
    let at = head.and_then(end_of).or_else(|| find(b"<!doctype").and_then(end_of)).unwrap_or(0);
    let script = concat!("<script>", include_str!("preview.js"), "</script>");
    [&page[..at], script.as_bytes(), &page[at..]].concat().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_script_goes_before_the_apps_own() {
        for (page, before) in [
            ("<!doctype html><html><HEAD lang=x><script>1</script>", "<!doctype html><html><HEAD lang=x>"),
            ("<!DOCTYPE html><header>hi</header>", "<!DOCTYPE html>"),
            ("<h1>hi</h1>", ""),
        ] {
            let out = String::from_utf8(insert_script(page.as_bytes()).to_vec()).unwrap();
            assert!(out.starts_with(&format!("{before}<script>")), "{out}");
            assert!(out.ends_with(&page[before.len()..]));
        }
    }

    #[test]
    fn cookies_are_kept_and_deleted() {
        let mut jar = BTreeMap::new();
        keep_cookie(&mut jar, "sid=a=b; Path=/; HttpOnly; Max-Age=60");
        keep_cookie(&mut jar, "theme=dark");
        assert_eq!(jar["sid"], "a=b");
        keep_cookie(&mut jar, "sid=; Max-Age=0");
        keep_cookie(&mut jar, "theme=; Expires=Thu, 01 Jan 1970 00:00:00 GMT");
        assert!(jar.is_empty());
    }

    #[test]
    fn other_websites_are_refused() {
        let from = |origin: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::HOST, HeaderValue::from_static("box.ts.net:8080"));
            if !origin.is_empty() {
                h.insert(header::ORIGIN, HeaderValue::from_str(origin).unwrap());
            }
            from_elsewhere(&h)
        };
        assert!(!from("") && !from("null") && !from("https://box.ts.net:8080"));
        assert!(from("https://evil.example") && from("https://box.ts.net"));
    }

    /// An app that checks who is asking, like real dev servers do.
    async fn app(name: &'static str) -> u16 {
        use axum::routing::{any, get, post};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let page = move |h: HeaderMap| async move {
            assert_eq!(h["host"], format!("localhost:{port}").as_str());
            assert!(!h.contains_key(LOGIN_HEADER) && !h.contains_key("x-forwarded-host"));
            let set = [
                ("content-type", "text/html; charset=utf-8"),
                ("set-cookie", "sid=7; HttpOnly"),
                ("clear-site-data", "\"*\""),
                ("content-security-policy", "img-src *"),
            ];
            (set, format!("<head><title>{name}</title></head>"))
        };
        let echo = |mut req: Request| async move {
            let up = hyper::upgrade::on(&mut req);
            tokio::spawn(async move {
                let (mut r, mut w) = tokio::io::split(TokioIo::new(up.await.unwrap()));
                tokio::io::copy(&mut r, &mut w).await
            });
            (StatusCode::SWITCHING_PROTOCOLS, [("connection", "upgrade"), ("upgrade", "websocket")])
        };
        let router = axum::Router::new()
            .route("/", get(page))
            .route(
                "/old",
                get(move || async move {
                    ([("location", format!("http://localhost:{port}/new?a=1"))], StatusCode::FOUND)
                }),
            )
            .route(
                "/api/me",
                post(|h: HeaderMap, body: String| async move {
                    format!("{} {} {body}", h["cookie"].to_str().unwrap(), h["origin"].to_str().unwrap())
                }),
            )
            .route("/live", any(echo))
            // The same address as one of Karta's own pages.
            .route("/a/team", get(async || "about the team"));
        tokio::spawn(async move { axum::serve(listener, router).await });
        port
    }

    #[tokio::test]
    async fn an_app_runs_behind_the_one_port() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let (gw, _) = crate::web::tests::gateway(dir.path());
        let (shop, blog) = (app("shop").await, app("blog").await);
        gw.previews.adopt("shop", shop).await;
        gw.previews.adopt("blog", blog).await;
        let router = crate::web::router(gw.clone());
        let ask = async |who: &str, method: &str, path: &str, more: &[(&str, &str)], body: &str| {
            let mut r = Request::builder().method(method).uri(path).header("host", "box.ts.net:8080");
            for (k, v) in [(LOGIN_HEADER, who)].iter().chain(more).filter(|(_, v)| !v.is_empty()) {
                r = r.header(*k, *v);
            }
            let r = router.clone().oneshot(r.body(Body::from(body.to_string())).unwrap()).await.unwrap();
            let (parts, body) = r.into_parts();
            let body = axum::body::to_bytes(body, MAX_PAGE).await.unwrap();
            (parts.status.as_u16(), parts.headers, String::from_utf8_lossy(&body).into_owned())
        };
        let me = "me@example.com";
        let null = ("origin", "null");

        // Nothing open yet: Karta's own page, and no app for strangers.
        assert!(ask(me, "GET", "/", &[], "").await.2.contains("Signed in as"));
        assert_eq!(ask("x@example.com", "GET", "/p/shop/", &[], "").await.0, 403);
        assert_eq!(ask("", "GET", "/p/shop/", &[], "").await.0, 403);
        assert_eq!(ask(me, "GET", "/p/shop/", &[], "").await.1["location"], "/");
        assert_eq!(ask("x@example.com", "GET", "/", &[], "").await.0, 403);

        let (status, h, page) = ask(me, "GET", "/", &[], "").await;
        assert!(status == 200 && page.contains("<title>shop</title>"), "{status} {page}");
        assert!(page.starts_with("<head><script>"), "{page}");
        let policies: Vec<_> = h.get_all("content-security-policy").iter().collect();
        assert!(
            policies.iter().any(|p| *p == crate::web::page_policy(&gw.base_url(), &gw.policy.sites).as_str())
                && policies.len() == 2,
            "{policies:?}"
        );
        assert_eq!(
            (&h["referrer-policy"], &h["x-dns-prefetch-control"]),
            (&"no-referrer".parse().unwrap(), &"off".parse().unwrap())
        );
        for gone in ["set-cookie", "clear-site-data"] {
            assert!(!h.contains_key(gone), "{gone}");
        }

        // The app's own calls: allowed first, and with its cookie.
        let wants =
            [null, ("access-control-request-method", "POST"), ("access-control-request-headers", "x-a")];
        let (status, h, _) = ask(me, "OPTIONS", "/api/me", &wants, "").await;
        assert_eq!((status, h["access-control-allow-origin"].to_str().unwrap()), (204, "null"));
        assert_eq!(h["access-control-allow-headers"], "x-a");
        let (_, h, body) = ask(me, "POST", "/api/me", &[null], "hello").await;
        assert_eq!(body, format!("sid=7 http://localhost:{shop} hello"));
        assert_eq!(h["access-control-allow-origin"], "null");
        // Not from another website.
        assert_eq!(ask(me, "POST", "/api/me", &[("origin", "https://evil.example")], "x").await.0, 403);

        assert_eq!(ask(me, "GET", "/old", &[], "").await.1["location"], "/new?a=1");
        assert_eq!(ask(me, "GET", "/a/team", &[], "").await.2, "about the team");
        assert!(ask(me, "GET", "/home", &[], "").await.2.contains("Signed in as"));
        // What a script fetches stays as it is.
        let part = ask(me, "GET", "/", &[null, ("sec-fetch-dest", "empty")], "").await.2;
        assert_eq!(part, "<head><title>shop</title></head>");

        // Live reload.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let live = router.clone();
        tokio::spawn(async move { axum::serve(listener, live).await });
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let hello = format!(
            "GET /live HTTP/1.1\r\nHost: {addr}\r\nOrigin: null\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n{LOGIN_HEADER}: {me}\r\n\r\n"
        );
        s.write_all(hello.as_bytes()).await.unwrap();
        let mut got = String::new();
        let mut buf = [0; 1024];
        while !got.contains("\r\n\r\n") {
            let n = s.read(&mut buf).await.unwrap();
            assert!(n > 0, "{got}");
            got.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        assert!(got.starts_with("HTTP/1.1 101"), "{got}");
        s.write_all(b"ping").await.unwrap();
        s.read_exact(&mut buf[..4]).await.unwrap();
        assert_eq!(&buf[..4], b"ping");

        // Switch, then stop: back to Karta's page.
        ask(me, "GET", "/p/blog/", &[], "").await;
        assert!(ask(me, "GET", "/", &[], "").await.2.contains("<title>blog</title>"));
        gw.previews.stop("blog").await.unwrap();
        assert!(ask(me, "GET", "/", &[], "").await.2.contains("Signed in as"));
        assert_eq!(ask(me, "GET", "/api/me", &[], "").await.0, 404);
    }
}
