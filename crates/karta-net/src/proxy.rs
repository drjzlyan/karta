//! The proxy between a program and the network. It asks a [`Rule`] about each
//! site, looks the name up only afterwards, and connects to the address it checked.
//!
//! It can't see into encrypted connections: it knows the site they start with,
//! not what is sent.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use async_trait::async_trait;
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::{Bytes, Incoming};
use hyper::header::{CONNECTION, HOST, HeaderName, HeaderValue, UPGRADE};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

use crate::address::{self, Reach};
use crate::hello::{self, First};
use crate::policy::Site;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// Decides about one connection. An error is a no, with the reason.
#[async_trait]
pub trait Rule: Send + Sync {
    async fn check(&self, site: &Site) -> anyhow::Result<Reach>;
    /// Whether an encrypted connection may carry a second, hidden name.
    fn allows_hidden_names(&self, _site: &Site) -> bool {
        true
    }
    /// It was allowed, but then asked for something else.
    fn misused(&self, _site: &Site, _why: &anyhow::Error) {}
    /// It was allowed, but the connection failed.
    fn failed(&self, _site: &Site, _why: &anyhow::Error) {}
}

pub type Answer = Response<BoxBody<Bytes, hyper::Error>>;

/// Serve until dropped; that also ends the connections still open.
pub async fn serve_tcp(listener: TcpListener, rule: Arc<dyn Rule>) {
    let mut open = JoinSet::new();
    loop {
        // Finished ones are kept until someone looks.
        while open.try_join_next().is_some() {}
        match listener.accept().await {
            Ok((stream, _)) => drop(open.spawn(serve(stream, rule.clone()))),
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

/// One client connection.
pub async fn serve(stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static, rule: Arc<dyn Rule>) {
    let answer = service_fn(move |req| {
        let rule = rule.clone();
        async move { Ok::<_, Infallible>(handle(req, rule).await) }
    });
    let _ = hyper::server::conn::http1::Builder::new()
        .preserve_header_case(true)
        .serve_connection(TokioIo::new(stream), answer)
        .with_upgrades()
        .await;
}

/// Answer one request made to a proxy: `CONNECT site:443` or `GET http://site/`.
pub async fn handle(req: Request<Incoming>, rule: Arc<dyn Rule>) -> Answer {
    let tunnel = req.method() == Method::CONNECT;
    let site = match req.uri().authority() {
        Some(a) if tunnel || req.uri().scheme_str() == Some("http") => {
            Site::parse(a.as_str(), if tunnel { 443 } else { 80 })
        }
        _ => Err(anyhow::anyhow!("this is a proxy, not a website")),
    };
    let site = match site {
        Ok(s) => s,
        Err(e) => return text(StatusCode::BAD_REQUEST, format!("{e:#}\n")),
    };
    let reach = match rule.check(&site).await {
        Ok(r) => r,
        Err(e) => return text(StatusCode::FORBIDDEN, format!("blocked by Karta: {e:#}\n")),
    };
    let stream = match connect(&site, reach).await {
        Ok(s) => s,
        Err(e) => {
            rule.failed(&site, &e);
            return text(StatusCode::BAD_GATEWAY, format!("Karta could not connect to {site}: {e:#}\n"));
        }
    };
    if tunnel {
        tokio::spawn(async move {
            let Ok(client) = hyper::upgrade::on(req).await else { return };
            let hidden = rule.allows_hidden_names(&site);
            match pass(TokioIo::new(client), stream, &site, hidden).await {
                // A lost connection is nothing to report.
                Err(e) if !e.is::<std::io::Error>() => rule.misused(&site, &e),
                _ => {}
            }
        });
        return text(StatusCode::OK, String::new());
    }
    match forward(req, stream).await {
        Ok(r) => r,
        Err(e) => text(StatusCode::BAD_GATEWAY, format!("Karta lost the connection to {site}: {e:#}\n")),
    }
}

/// Pass bytes both ways, once the client has shown that it wants this site.
/// The site's bytes aren't held back: with some protocols it speaks first.
async fn pass(
    client: impl AsyncRead + AsyncWrite,
    site: TcpStream,
    name: &Site,
    allow_hidden: bool,
) -> anyhow::Result<()> {
    let (mut from_client, mut to_client) = tokio::io::split(client);
    let (mut from_site, mut to_site) = site.into_split();
    let there = async {
        let mut sent = Vec::new();
        loop {
            match hello::read(&sent)? {
                First::Hello(h) => break hello::check(&h, &name.host, allow_hidden)?,
                // Unencrypted, it could name any site.
                First::Plain if name.usual_port() => bail!("the connection isn't encrypted"),
                First::Plain => break,
                First::Part => {}
            }
            if from_client.read_buf(&mut sent).await? == 0 {
                return Ok(());
            }
        }
        to_site.write_all(&sent).await?;
        tokio::io::copy(&mut from_client, &mut to_site).await?;
        to_site.shutdown().await?;
        anyhow::Ok(())
    };
    let back = async {
        tokio::io::copy(&mut from_site, &mut to_client).await?;
        to_client.shutdown().await?;
        Ok(())
    };
    tokio::try_join!(there, back).map(|_| ())
}

/// Connect to an address that `reach` allows, trying each in turn.
pub async fn connect(site: &Site, reach: Reach) -> anyhow::Result<TcpStream> {
    let found = tokio::net::lookup_host((site.host.trim_matches(['[', ']']), site.port)).await?.collect();
    let ok = address::keep(found, reach).map_err(|_| address::refused(&site.host))?;
    tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&ok[..]))
        .await
        .context("no answer")?
        .map_err(Into::into)
}

/// Pass a plain `http://` request on, as an ordinary one.
async fn forward(mut req: Request<Incoming>, stream: TcpStream) -> anyhow::Result<Answer> {
    let host = req.uri().authority().context("no site")?.as_str().to_string();
    let path = req.uri().path_and_query().map_or("/", |p| p.as_str()).to_string();
    *req.uri_mut() = path.parse()?;
    let h = req.headers_mut();
    let named: Vec<HeaderName> = h
        .get_all(CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|n| n.trim().parse().ok())
        .collect();
    for n in named {
        h.remove(n);
    }
    for n in ["proxy-connection", "proxy-authorization", "keep-alive", "te", "trailer"] {
        h.remove(n);
    }
    h.remove(UPGRADE);
    // The site must match the one that was checked.
    h.insert(HOST, HeaderValue::from_str(&host)?);
    h.insert(CONNECTION, HeaderValue::from_static("close"));
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(conn);
    let mut answer = sender.send_request(req).await?;
    answer.headers_mut().remove(CONNECTION);
    Ok(answer.map(BodyExt::boxed))
}

pub fn text(status: StatusCode, body: String) -> Answer {
    let mut r = Response::new(Full::from(body).map_err(|e: Infallible| match e {}).boxed());
    *r.status_mut() = status;
    r
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// Allows sites whose name is in the list, as far as `Reach` says.
    struct Only(&'static [&'static str], Reach, Mutex<Vec<String>>);

    #[async_trait]
    impl Rule for Only {
        async fn check(&self, site: &Site) -> anyhow::Result<Reach> {
            self.2.lock().unwrap().push(site.to_string());
            anyhow::ensure!(self.0.contains(&site.host.as_str()), "the owner said no");
            Ok(self.1)
        }
    }

    async fn proxy(names: &'static [&'static str], reach: Reach) -> (u16, Arc<Only>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let rule = Arc::new(Only(names, reach, Mutex::default()));
        tokio::spawn(serve_tcp(l, rule.clone()));
        (port, rule)
    }

    /// Answers every connection with what it was sent, as an HTTP body.
    async fn site_here() -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut c, _) = l.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0; 4096];
                    let n = c.read(&mut buf).await.unwrap_or(0);
                    let got = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let _ = c
                        .write_all(
                            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{got}", got.len())
                                .as_bytes(),
                        )
                        .await;
                });
            }
        });
        port
    }

    async fn say(port: u16, text: &str) -> String {
        let mut c = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        c.write_all(text.as_bytes()).await.unwrap();
        let mut buf = vec![0; 8192];
        let n = c.read(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }

    #[tokio::test]
    async fn passes_requests_to_the_site_that_was_checked() {
        let site = site_here().await;
        let (p, rule) = proxy(&["localhost"], Reach::Anything).await;
        let r = say(
            p,
            &format!("GET http://localhost:{site}/a?b=1 HTTP/1.1\r\nHost: other.example\r\nProxy-Authorization: x\r\nConnection: X-Hop\r\nX-Hop: 1\r\nX-Kept: 2\r\n\r\n"),
        )
        .await
        .to_lowercase();
        assert!(r.starts_with("http/1.1 200") && r.contains("get /a?b=1 http/1.1"), "{r}");
        assert!(r.contains(&format!("host: localhost:{site}")) && r.contains("x-kept"), "{r}");
        assert!(!r.contains("other.example") && !r.contains("x-hop") && !r.contains("proxy-auth"), "{r}");
        assert_eq!(*rule.2.lock().unwrap(), [format!("localhost:{site}")]);
    }

    #[tokio::test]
    async fn tunnels_and_refuses() {
        let site = site_here().await;
        let (p, _) = proxy(&["localhost"], Reach::Anything).await;
        let mut c = TcpStream::connect(("127.0.0.1", p)).await.unwrap();
        c.write_all(format!("CONNECT localhost:{site} HTTP/1.1\r\n\r\n").as_bytes()).await.unwrap();
        let mut buf = vec![0; 4096];
        let n = c.read(&mut buf).await.unwrap();
        assert!(buf[..n].starts_with(b"HTTP/1.1 200"));
        c.write_all(b"secret bytes").await.unwrap();
        let n = c.read(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).ends_with("secret bytes"));

        let r = say(p, "CONNECT evil.example:443 HTTP/1.1\r\n\r\n").await;
        assert!(r.starts_with("HTTP/1.1 403") && r.contains("the owner said no"), "{r}");
        assert!(say(p, "GET / HTTP/1.1\r\nHost: x\r\n\r\n").await.starts_with("HTTP/1.1 400"));
    }

    /// Two sites on one hosting network share addresses.
    #[tokio::test]
    async fn a_tunnel_is_only_for_its_site() {
        let site = site_here().await;
        let (p, _) = proxy(&["localhost"], Reach::Anything).await;
        for (name, passes) in [("localhost", true), ("other.example", false)] {
            let mut c = TcpStream::connect(("127.0.0.1", p)).await.unwrap();
            c.write_all(format!("CONNECT localhost:{site} HTTP/1.1\r\n\r\n").as_bytes()).await.unwrap();
            let mut buf = vec![0; 4096];
            let n = c.read(&mut buf).await.unwrap();
            assert!(buf[..n].starts_with(b"HTTP/1.1 200"));
            let hello = crate::hello::tests::hello_for(name);
            let (one, two) = hello.split_at(20);
            c.write_all(one).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            c.write_all(two).await.unwrap();
            let n = c.read(&mut buf).await.unwrap_or(0);
            assert_eq!(n > 0, passes, "{name}: {:?}", String::from_utf8_lossy(&buf[..n]));
        }
    }

    #[tokio::test]
    async fn an_allowed_name_cannot_lead_home() {
        let site = site_here().await;
        let (p, _) = proxy(&["localhost", "127.0.0.1"], Reach::Public).await;
        for host in ["localhost", "127.0.0.1"] {
            let r = say(p, &format!("CONNECT {host}:{site} HTTP/1.1\r\n\r\n")).await;
            assert!(r.starts_with("HTTP/1.1 502") && r.contains("private address"), "{r}");
        }
    }
}
