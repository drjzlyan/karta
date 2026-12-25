//! Runs inside a sandbox that has no network of its own.
//!
//! The only way out is a Unix socket Karta mounts into the sandbox. Programs
//! expect a proxy on a TCP port, so this listens on one and passes every
//! connection to that socket. It holds no rules: Karta, on the other end,
//! decides what gets through.
//!
//! For previews it also keeps connections to Karta ready. When someone opens
//! the app, Karta sends a byte on one, and the relay joins it with the app.

use std::ffi::OsString;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream, UnixStream};

/// Where the relay listens inside the sandbox.
pub const PORT: u16 = 61080;

/// The sockets' names in the directory Karta mounts.
pub const OUT: &str = "out.sock";
pub const IN: &str = "in.sock";
/// Karta sends this to use a waiting connection; the relay repeats it if the app answers.
pub(crate) const OPEN: u8 = 1;
/// How many connections wait at a time.
const READY: usize = 8;

/// Lets Karta reach a server the command runs, for previews.
pub struct Inbound {
    pub socket: PathBuf,
    pub port: u16,
}

/// Start `argv`, relay its connections while it runs, and return its exit code.
pub async fn run(out: &Path, inbound: Option<Inbound>, argv: &[OsString]) -> anyhow::Result<i32> {
    run_on(PORT, out, inbound, argv).await
}

async fn run_on(port: u16, out: &Path, inbound: Option<Inbound>, argv: &[OsString]) -> anyhow::Result<i32> {
    let (program, args) = argv.split_first().context("no command to run")?;
    // Listen before the command starts, so its first request can't come too early.
    let l = TcpListener::bind(("127.0.0.1", port)).await.context("listening for the command")?;
    let outbound = forward_tcp_to_unix(l, out.to_path_buf());
    let mut command = tokio::process::Command::new(program);
    command.args(args);
    // The forwarding never ends by itself; it stops when the command does.
    let status = tokio::select! {
        status = command.status() => status.with_context(|| format!("starting {}", program.display()))?,
        () = async { tokio::join!(outbound, async { if let Some(i) = inbound { serve_app(i.socket, i.port).await } }); } => {
            anyhow::bail!("the relay stopped")
        }
    };
    Ok(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
}

async fn forward_tcp_to_unix(l: TcpListener, to: PathBuf) {
    loop {
        match l.accept().await {
            Ok((from, _)) => {
                let to = to.clone();
                tokio::spawn(async move { join(from, UnixStream::connect(to).await).await });
            }
            Err(e) => accept_failed(e).await,
        }
    }
}

/// Keep [`READY`] connections to Karta waiting for visitors.
pub(crate) async fn serve_app(socket: PathBuf, port: u16) {
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(READY));
    loop {
        let slot = slots.clone().acquire_owned().await.expect("never closed");
        let Ok(mut karta) = UnixStream::connect(&socket).await else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        tokio::spawn(async move {
            let mut start = [0];
            let started = karta.read_exact(&mut start).await;
            drop(slot); // in use, or gone: get another one ready
            if started.is_err() {
                return;
            }
            // Some dev servers listen only on `::1` when told `localhost`.
            let app = match TcpStream::connect(("127.0.0.1", port)).await {
                Ok(app) => Ok(app),
                Err(_) => TcpStream::connect(("::1", port)).await,
            };
            let answer = if app.is_ok() { OPEN } else { 0 };
            if karta.write_all(&[answer]).await.is_ok() {
                join(karta, app).await;
            }
        });
    }
}

/// A connection that fails ends alone; the relay goes on.
async fn join<A, B>(mut from: A, to: std::io::Result<B>)
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    if let Ok(mut to) = to {
        let _ = copy_bidirectional(&mut from, &mut to).await;
    }
}

/// Usually too many open files: wait for some to close instead of spinning.
async fn accept_failed(e: std::io::Error) {
    tracing::warn!("relay: {e}");
    tokio::time::sleep(Duration::from_millis(100)).await;
}

#[cfg(test)]
mod tests {
    use tokio::net::UnixListener;

    use super::*;

    async fn read_all(mut s: impl tokio::io::AsyncRead + Unpin) -> String {
        let mut text = String::new();
        s.read_to_string(&mut text).await.unwrap();
        text
    }

    #[tokio::test]
    async fn returns_the_commands_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.sock");
        let argv = ["/bin/sh", "-c", "exit 7"].map(OsString::from);
        assert_eq!(run_on(0, &out, None, &argv).await.unwrap(), 7);
        let argv = ["/bin/sh", "-c", "kill -TERM $$"].map(OsString::from);
        assert_eq!(run_on(0, &out, None, &argv).await.unwrap(), 128 + 15);
    }

    #[tokio::test]
    async fn passes_connections_on() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.sock");

        let karta = UnixListener::bind(&out).unwrap();
        tokio::spawn(async move {
            karta.accept().await.unwrap().0.write_all(b"from karta").await.unwrap();
        });
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(forward_tcp_to_unix(l, out));
        assert_eq!(read_all(TcpStream::connect(("127.0.0.1", port)).await.unwrap()).await, "from karta");
    }
}
