//! A sandbox without a network: a command reaches Karta's socket and nothing else.
#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use karta_tools::sandbox::{Bubblewrap, Network, Sandbox, clean_env, which};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;

struct Trial {
    _dir: tempfile::TempDir,
    sockets: PathBuf,
    workspace: PathBuf,
    sandbox: Bubblewrap,
}

/// `None` where bubblewrap isn't installed and isn't required.
fn trial(inbound: Option<u16>) -> Option<Trial> {
    let Some(bwrap) = which("bwrap") else {
        assert!(std::env::var_os("KARTA_REQUIRE_SANDBOX").is_none(), "bubblewrap must be installed here");
        return None;
    };
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let (sockets, workspace) = (base.join("s"), base.join("ws"));
    std::fs::create_dir(&sockets).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    let sandbox = Bubblewrap {
        bwrap,
        seccomp: Some(karta_tools::seccomp::write_filter(&base.join("seccomp.bpf")).unwrap()),
        disable_userns: true,
        network: Network::Private {
            relay: env!("CARGO_BIN_EXE_karta").into(),
            sockets: sockets.clone(),
            inbound,
        },
        ..Default::default()
    };
    Some(Trial { _dir: dir, sockets, workspace, sandbox })
}

impl Trial {
    fn command(&self, script: &str) -> Command {
        let mut c = self.sandbox.command(script, &self.workspace, &self.workspace);
        clean_env(&mut c, &self.workspace, &BTreeMap::new());
        c
    }

    async fn sh(&self, script: &str) -> Output {
        let child = self.command(script).spawn().unwrap();
        tokio::time::timeout(Duration::from_secs(30), child.wait_with_output()).await.unwrap().unwrap()
    }
}

/// A server on this machine's localhost that counts who connects.
fn host_server() -> (u16, Arc<AtomicUsize>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let seen = Arc::new(AtomicUsize::new(0));
    let count = seen.clone();
    std::thread::spawn(move || {
        for mut c in l.incoming().flatten() {
            count.fetch_add(1, Ordering::SeqCst);
            let _ = c.read(&mut [0; 1024]);
            let _ = c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nhost");
        }
    });
    (port, seen)
}

/// curl's exit code for "couldn't connect", so a missing curl can't pass for a closed network.
const NO_CONNECTION: Option<i32> = Some(7);

#[tokio::test]
async fn reaches_the_socket() {
    let Some(t) = trial(None) else { return };
    let karta = UnixListener::bind(t.sockets.join("out.sock")).unwrap();
    tokio::spawn(async move {
        loop {
            let (mut c, _) = karta.accept().await.unwrap();
            let _ = c.read(&mut [0; 1024]).await;
            let _ = c
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nvia karta")
                .await;
        }
    });
    let o = t.sh("curl -sS http://example.com/").await;
    assert_eq!(String::from_utf8_lossy(&o.stdout), "via karta", "{o:?}");
}

// This and `no_dns` also pass on a machine without internet; `no_host_localhost`
// is the one that shows the difference to a shared network.
#[tokio::test]
async fn no_direct_connection() {
    let Some(t) = trial(None) else { return };
    let o = t.sh("curl -sS --noproxy '*' -m 5 http://1.1.1.1/").await;
    assert_eq!(o.status.code(), NO_CONNECTION, "{o:?}");
}

#[tokio::test]
async fn no_host_localhost() {
    let Some(mut t) = trial(None) else { return };
    let (port, seen) = host_server();
    let script = format!("curl -sS --noproxy '*' -m 5 http://127.0.0.1:{port}/");
    let o = t.sh(&script).await;
    assert_eq!(o.status.code(), NO_CONNECTION, "{o:?}");
    assert_eq!(seen.load(Ordering::SeqCst), 0);
    // The same command with today's shared network does get there, so the test can tell.
    t.sandbox.network = Network::Shared;
    let o = t.sh(&script).await;
    assert_eq!(String::from_utf8_lossy(&o.stdout), "host", "{o:?}");
}

#[tokio::test]
async fn no_dns() {
    let Some(t) = trial(None) else { return };
    let o = t.sh("getent hosts example.com").await;
    assert_eq!(o.status.code(), Some(2), "{o:?}"); // 2: not found
}

#[tokio::test]
async fn keeps_stdin_stdout_and_code() {
    let Some(t) = trial(None) else { return };
    let mut child = t.command("cat; exit 7").stdin(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"a\0b\n").await.unwrap();
    let o = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output()).await.unwrap().unwrap();
    assert_eq!((o.stdout.as_slice(), o.status.code()), (b"a\0b\n".as_slice(), Some(7)), "{o:?}");
}

#[tokio::test]
async fn preview_is_reachable() {
    let Some(t) = trial(Some(5173)) else { return };
    let _server = t.command("exec python3 -m http.server 5173 --bind 127.0.0.1").spawn().unwrap();
    let ask = async || -> std::io::Result<String> {
        let mut c = UnixStream::connect(t.sockets.join("in.sock")).await?;
        c.write_all(b"GET / HTTP/1.0\r\n\r\n").await?;
        let mut answer = String::new();
        c.read_to_string(&mut answer).await?;
        Ok(answer)
    };
    let start = Instant::now();
    loop {
        let answer = ask().await;
        if answer.as_ref().is_ok_and(|a| a.starts_with("HTTP/1.0 200")) {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{answer:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test]
async fn stopping_the_relay_gains_nothing() {
    let Some(mut t) = trial(None) else { return };
    let (port, seen) = host_server();
    // Killing the relay would end the sandbox before curl gets anywhere, so freeze it.
    let script = format!(
        "kill -STOP $PPID; curl -sS --noproxy '*' -m 5 http://127.0.0.1:{port}/; c=$?; kill -CONT $PPID; exit $c"
    );
    let o = t.sh(&script).await;
    assert_eq!(o.status.code(), NO_CONNECTION, "{o:?}");
    assert_eq!(seen.load(Ordering::SeqCst), 0);
    // There is no relay to freeze here, only bubblewrap itself; the connection works.
    t.sandbox.network = Network::Shared;
    let o = t.sh(&script).await;
    assert_eq!(String::from_utf8_lossy(&o.stdout), "host", "{o:?}");
}

#[tokio::test]
async fn killing_the_relay_ends_the_command() {
    let Some(t) = trial(None) else { return };
    let o = t.sh("kill -9 $PPID; sleep 5; echo still here").await;
    assert_eq!((o.status.code(), o.stdout.as_slice()), (Some(128 + 9), b"".as_slice()), "{o:?}");
}
