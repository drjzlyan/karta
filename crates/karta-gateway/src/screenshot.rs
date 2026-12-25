//! Screenshots of what agents make, with a headless Chrome that reaches only
//! approved sites.
//!
//! Agents write these pages, so a page could carry something private in an
//! image address or a form. Chrome gets a proxy that refuses all others, and
//! may go around it only to the page itself. Files are served from here too:
//! a `file://` page could load anything the service can read.

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::{Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use karta_net::address::Reach;
use karta_net::policy::{Site, Sites};
use karta_net::proxy::{self, Answer, Rule};
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

pub enum Page<'a> {
    /// An HTML or SVG file. It can load what is in its folder, except hidden files.
    File(&'a Path),
    /// An app on this port of 127.0.0.1.
    Port(u16),
}

pub struct Shot {
    /// Missing if Chrome failed or never finished.
    pub png: Option<Vec<u8>>,
    /// Sites the page asked for and didn't get, sorted.
    pub blocked: Vec<String>,
}

/// `None` if no browser is installed or there is nothing to open.
pub async fn take(page: Page<'_>, sites: &Arc<Sites>) -> Option<Shot> {
    take_logged(page, sites).await.map(|(shot, _)| shot)
}

/// [`take`], and what the page asked our server for, like `200 /style.css`.
#[doc(hidden)]
pub async fn take_logged(page: Page<'_>, sites: &Arc<Sites>) -> Option<(Shot, Vec<String>)> {
    let bin = karta_tools::find_browser()?;
    let listener = TcpListener::bind("127.0.0.1:0").await.ok()?;
    let ours = listener.local_addr().ok()?.port();
    let server = Arc::new(Server::for_page(&page, sites));
    let (url, port) = match page {
        Page::Port(port) => (format!("http://127.0.0.1:{port}/"), port),
        Page::File(file) => {
            let name = file.file_name()?.to_str()?;
            let name = utf8_percent_encode(name, NON_ALPHANUMERIC);
            (format!("http://127.0.0.1:{ours}/{}/{name}", server.secret), ours)
        }
    };
    let picture = async {
        // Now and then Chrome quits right away without a picture.
        for _ in 0..2 {
            match chrome(&bin, &url, ours, port).await {
                Some(None) => continue,
                other => return other.flatten(),
            }
        }
        None
    };
    let png = tokio::select! {
        png = picture => png,
        () = server.clone().serve(listener) => return None,
    };
    let blocked = server.blocked.lock().expect("not poisoned").iter().cloned().collect();
    let log = std::mem::take(&mut *server.log.lock().expect("not poisoned"));
    Some((Shot { png, blocked }, log))
}

/// The picture, if Chrome took one. The outer `None`: it never finished.
async fn chrome(bin: &Path, url: &str, proxy: u16, page: u16) -> Option<Option<Vec<u8>>> {
    let dir = std::env::temp_dir().join(format!("karta-shot-{}", crate::short_id()));
    let out = dir.join("shot.png");
    let run = tokio::process::Command::new(bin)
        .args([
            "--headless=new",
            "--disable-gpu",
            "--hide-scrollbars",
            "--no-first-run",
            "--window-size=1280,800",
            "--virtual-time-budget=4000",
            // Chrome's own traffic would look like sites the page asked for:
            // updates, the time, search, sign-in, Safe Browsing.
            "--disable-background-networking",
            "--disable-component-update",
            "--disable-sync",
            "--disable-features=NetworkTimeServiceQuerying,OptimizationHints,PreconnectToSearch,AimEnabled,\
             OmniboxAimServerEligibility,SafeBrowsingHashPrefixRealTimeLookups",
            "--gaia-url=http://127.0.0.1:9",
            // Ways around a proxy: WebRTC, and looking up a name.
            "--webrtc-ip-handling-policy=disable_non_proxied_udp",
            "--force-webrtc-ip-handling-policy=disable_non_proxied_udp", // its name in older versions
            "--host-resolver-rules=MAP localhost 127.0.0.1, MAP * ~NOTFOUND, EXCLUDE 127.0.0.1",
        ])
        .arg(format!("--proxy-server=http://127.0.0.1:{proxy}"))
        // Without `<-loopback>`, all of localhost would go around the proxy.
        .arg(format!("--proxy-bypass-list=<-loopback>;127.0.0.1:{page};localhost:{page}"))
        .arg(format!("--user-data-dir={}", dir.join("profile").display()))
        .arg(format!("--screenshot={}", out.display()))
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status();
    let ended = tokio::time::timeout(Duration::from_secs(30), run).await.is_ok();
    let png = tokio::fs::read(&out).await.ok();
    let _ = tokio::fs::remove_dir_all(&dir).await;
    (ended || png.is_some()).then_some(png)
}

/// Serves the page's folder, and is the proxy that refuses what isn't approved.
#[derive(Default)]
struct Server {
    /// It can load what is next to it.
    page: Option<PathBuf>,
    sites: Arc<Sites>,
    /// First part of every address, so other programs here can't read the folder.
    secret: String,
    blocked: Mutex<BTreeSet<String>>,
    log: Mutex<Vec<String>>,
}

impl Server {
    fn for_page(page: &Page<'_>, sites: &Arc<Sites>) -> Self {
        let page = match page {
            Page::File(file) => Some(file.to_path_buf()),
            Page::Port(_) => None,
        };
        Self { page, sites: sites.clone(), secret: crate::short_id(), ..Default::default() }
    }

    async fn serve(self: Arc<Self>, listener: TcpListener) {
        // Dropped, and so stopped, together with this future.
        let mut connections = JoinSet::new();
        while let Ok((stream, _)) = listener.accept().await {
            let server = self.clone();
            connections.spawn(async move {
                let answer = service_fn(|req| {
                    let server = server.clone();
                    async move { Ok::<_, Infallible>(server.answer(req).await) }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), answer)
                    .with_upgrades()
                    .await;
            });
        }
    }

    async fn answer(self: Arc<Self>, req: Request<Incoming>) -> Answer {
        // Only a proxy is asked for a whole address, or to CONNECT.
        if req.method() == Method::CONNECT || req.uri().authority().is_some() {
            return proxy::handle(req, self).await;
        }
        let path = percent_decode_str(req.uri().path()).decode_utf8_lossy().into_owned();
        let rest =
            path.strip_prefix('/').and_then(|p| p.strip_prefix(&self.secret)).filter(|r| r.starts_with('/'));
        let found = match (&self.page, rest) {
            (Some(page), Some(rest)) => read(page, &rest[1..]).await,
            _ => None,
        };
        let status = if found.is_some() { StatusCode::OK } else { StatusCode::NOT_FOUND };
        self.log.lock().expect("not poisoned").push(format!("{} {}", status.as_str(), rest.unwrap_or(&path)));
        let Some((mime, bytes)) = found else { return proxy::text(status, String::new()) };
        let mut r = Response::new(Full::new(Bytes::from(bytes)).map_err(|e| match e {}).boxed());
        if let Ok(v) = mime.parse() {
            r.headers_mut().insert(header::CONTENT_TYPE, v);
        }
        r
    }
}

#[async_trait]
impl Rule for Server {
    async fn check(&self, site: &Site) -> anyhow::Result<Reach> {
        self.sites.approved(site).ok_or_else(|| {
            self.blocked.lock().expect("not poisoned").insert(site.to_string());
            anyhow::anyhow!("not an approved site")
        })
    }
}

async fn read(page: &Path, name: &str) -> Option<(String, Vec<u8>)> {
    let itself = page.file_name().is_some_and(|n| n == name);
    let file = if itself { page.to_path_buf() } else { karta_tools::fs::visible(page.parent()?, name)? };
    let bytes = tokio::fs::read(&file).await.ok()?;
    Some((mime_guess::from_path(&file).first_or_octet_stream().to_string(), bytes))
}
