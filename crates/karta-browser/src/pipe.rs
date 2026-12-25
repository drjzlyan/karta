//! Starts Chrome so that only this process can control it.
//!
//! Chrome's usual debugging port has no password, and sandboxed commands share
//! localhost with it: anything the model runs could drive the logged-in
//! browser or read local files through it. So Chrome is started with
//! `--remote-debugging-pipe`, which nobody else can reach. The client library
//! only speaks WebSocket, so a small bridge connects the two. It lives behind
//! a random path and accepts exactly one connection.

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use anyhow::Context;
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{self, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures::{SinkExt, StreamExt};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

const FLAGS: &[&str] = &[
    "--remote-debugging-pipe",
    "--headless=new",
    "--window-size=1280,900",
    "--hide-scrollbars",
    "--mute-audio",
    "--no-first-run",
    "--no-default-browser-check",
    "--disable-background-networking",
    "--disable-background-timer-throttling",
    "--disable-backgrounding-occluded-windows",
    "--disable-renderer-backgrounding",
    "--disable-breakpad",
    "--disable-component-extensions-with-background-pages",
    "--disable-default-apps",
    "--disable-dev-shm-usage",
    "--disable-hang-monitor",
    "--disable-popup-blocking",
    "--disable-prompt-on-repost",
    "--disable-sync",
    "--metrics-recording-only",
    "--password-store=basic",
    "--use-mock-keychain",
    "--lang=en_US",
    // Ways around the proxy: WebRTC, looking up a name, and localhost.
    "--webrtc-ip-handling-policy=disable_non_proxied_udp",
    "--force-webrtc-ip-handling-policy=disable_non_proxied_udp", // its name in older versions
    "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1",
    "--proxy-bypass-list=<-loopback>",
];

type Reader = Box<dyn AsyncRead + Send + Unpin>;
type Writer = Box<dyn AsyncWrite + Send + Unpin>;

pub struct Chrome {
    pub child: Child,
    pub url: String,
    bridge: Bridge,
}

impl Chrome {
    pub async fn start(bin: &Path, profile: &Path, proxy: u16) -> anyhow::Result<Self> {
        let log = std::fs::File::create(profile.join("chrome.log"))?;
        // Chrome reads commands on fd 3 and answers on fd 4. The shell moves
        // our pipes there and is then replaced by Chrome.
        let mut child = Command::new("/bin/sh")
            .args(["-c", r#"exec "$0" "$@" 3<&0 4>&1 </dev/null >/dev/null"#])
            .arg(bin)
            .args(FLAGS)
            .arg(format!("--proxy-server=http://127.0.0.1:{proxy}"))
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("about:blank")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .context("starting Chrome")?;
        let to = child.stdin.take().context("no pipe to Chrome")?;
        let from = child.stdout.take().context("no pipe from Chrome")?;
        let (url, bridge) = Bridge::open(Box::new(from), Box::new(to)).await?;
        Ok(Self { child, url, bridge })
    }

    pub fn into_parts(self) -> (Child, Bridge) {
        (self.child, self.bridge)
    }
}

struct Shared {
    token: String,
    pipes: Mutex<Option<(Reader, Writer)>>,
}

/// Stops listening when dropped.
pub struct Bridge(tokio::task::JoinHandle<()>);

impl Drop for Bridge {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Bridge {
    async fn open(from: Reader, to: Writer) -> anyhow::Result<(String, Self)> {
        let token = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
        let shared = Arc::new(Shared { token: token.clone(), pipes: Mutex::new(Some((from, to))) });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("ws://{}/{token}", listener.local_addr()?);
        let app = Router::new().route("/{token}", get(connect)).with_state(shared);
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok((url, Self(task)))
    }
}

async fn connect(
    State(s): State<Arc<Shared>>,
    extract::Path(token): extract::Path<String>,
    ws: WebSocketUpgrade,
) -> Response {
    if token != s.token {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some((from, to)) = s.pipes.lock().await.take() else {
        return StatusCode::GONE.into_response();
    };
    ws.max_message_size(usize::MAX).max_frame_size(usize::MAX).on_upgrade(move |ws| relay(ws, from, to))
}

/// Messages on the pipe are JSON texts that end in a zero byte.
async fn relay(ws: WebSocket, from: Reader, mut to: Writer) {
    let (mut out, mut incoming) = ws.split();
    let answers = async move {
        let mut from = BufReader::new(from);
        let mut buf = Vec::new();
        while from.read_until(0, &mut buf).await.is_ok_and(|n| n > 0) {
            if buf.last() == Some(&0) {
                buf.pop();
            }
            let text = String::from_utf8_lossy(&std::mem::take(&mut buf)).into_owned();
            if out.send(Message::Text(text.into())).await.is_err() {
                return;
            }
        }
    };
    let commands = async move {
        while let Some(Ok(m)) = incoming.next().await {
            let Message::Text(t) = m else { continue };
            if to.write_all(t.as_bytes()).await.is_err() || to.write_all(&[0]).await.is_err() {
                return;
            }
            let _ = to.flush().await;
        }
    };
    // Either side closing ends the session.
    tokio::select! {
        _ = answers => {}
        _ = commands => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn status(url: &str) -> String {
        use tokio::io::AsyncReadExt;
        let (addr, path) = url.strip_prefix("ws://").unwrap().split_once('/').unwrap();
        let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /{path} HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
        );
        c.write_all(req.as_bytes()).await.unwrap();
        let mut b = [0; 12];
        c.read_exact(&mut b).await.unwrap();
        String::from_utf8_lossy(&b[9..]).into_owned()
    }

    #[tokio::test]
    async fn only_the_holder_of_the_token_gets_in_and_only_once() {
        let (url, _bridge) =
            Bridge::open(Box::new(tokio::io::empty()), Box::new(tokio::io::sink())).await.unwrap();
        let base = &url[..url.rfind('/').unwrap()];
        for path in ["json/version", "devtools/browser", "0000"] {
            assert_eq!(status(&format!("{base}/{path}")).await, "404");
        }
        assert_eq!(status(&url).await, "101");
        assert_eq!(status(&url).await, "410");
    }
}
