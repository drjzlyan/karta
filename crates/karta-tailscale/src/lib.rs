//! A small, testable wrapper over the `tailscale` CLI.
//!
//! Everything goes through a [`Runner`], so onboarding, `doctor` and the
//! preview manager can be tested against JSON fixtures, and `--dry-run` can
//! print commands without running them.
//!
//! Karta only ever touches its own serve routes (the gateway port and the
//! preview ports). It never runs `tailscale serve reset`.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, bail};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, Default)]
pub struct Output {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

#[async_trait]
pub trait Runner: Send + Sync {
    /// Run `program args...`, killing it after `timeout`.
    async fn run(&self, program: &str, args: &[String], timeout: Duration) -> anyhow::Result<Output>;
}

#[async_trait]
impl Runner for Box<dyn Runner> {
    async fn run(&self, program: &str, args: &[String], timeout: Duration) -> anyhow::Result<Output> {
        (**self).run(program, args, timeout).await
    }
}

#[async_trait]
impl Runner for std::sync::Arc<dyn Runner> {
    async fn run(&self, program: &str, args: &[String], timeout: Duration) -> anyhow::Result<Output> {
        (**self).run(program, args, timeout).await
    }
}

/// Runs real processes.
pub struct SystemRunner;

/// Let sudo ask for the password first, on the terminal and without a time
/// limit, so typing it doesn't eat into the command's own timeout.
async fn sudo_ready() -> anyhow::Result<()> {
    let quiet = tokio::process::Command::new("sudo")
        .args(["-n", "true"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .context("running sudo")?;
    if !quiet.success() && !tokio::process::Command::new("sudo").arg("-v").status().await?.success() {
        bail!("sudo did not accept the password");
    }
    Ok(())
}

#[async_trait]
impl Runner for SystemRunner {
    async fn run(&self, program: &str, args: &[String], timeout: Duration) -> anyhow::Result<Output> {
        if program == "sudo" {
            sudo_ready().await?;
        }
        let child = tokio::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("running {program}"))?;
        match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(out) => {
                let out = out?;
                Ok(Output {
                    success: out.status.success(),
                    stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                })
            }
            // e.g. `tailscale serve` waiting for HTTPS to be enabled in the admin console.
            Err(_) => bail!("`{program} {}` did not finish within {}s", args.join(" "), timeout.as_secs()),
        }
    }
}

/// Prints what would run and returns empty success (for `--dry-run`).
pub struct DryRunner;

#[async_trait]
impl Runner for DryRunner {
    async fn run(&self, program: &str, args: &[String], _timeout: Duration) -> anyhow::Result<Output> {
        println!("  would run: {program} {}", args.join(" "));
        Ok(Output { success: true, ..Default::default() })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawStatus {
    #[serde(default)]
    backend_state: String,
    #[serde(default, rename = "AuthURL")]
    auth_url: String,
    #[serde(default, rename = "Self")]
    self_node: Option<RawSelf>,
    #[serde(default)]
    cert_domains: Option<Vec<String>>,
    #[serde(default)]
    current_tailnet: Option<RawTailnet>,
    #[serde(default)]
    peer: Option<BTreeMap<String, RawPeer>>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawPeer {
    #[serde(default, rename = "OS")]
    os: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawSelf {
    #[serde(default, rename = "DNSName")]
    dns_name: String,
    #[serde(default, rename = "TailscaleIPs")]
    tailscale_ips: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawTailnet {
    #[serde(default, rename = "MagicDNSEnabled")]
    magic_dns_enabled: Option<bool>,
}

/// The Tailscale program: `tailscale`, unless `KARTA_TAILSCALE` names another.
/// The tests do, so they never change the Tailscale of the machine they run on.
pub fn program() -> String {
    std::env::var("KARTA_TAILSCALE").unwrap_or_else(|_| "tailscale".into())
}

/// The parts of `tailscale status --json` Karta cares about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub backend_state: String,
    /// MagicDNS name without the trailing dot, e.g. `box.tail1234.ts.net`.
    pub dns_name: String,
    pub ips: Vec<String>,
    /// Non-empty when HTTPS certificates are enabled for the tailnet.
    pub cert_domains: Vec<String>,
    pub magic_dns: Option<bool>,
    /// Login URL when `backend_state == "NeedsLogin"`.
    pub auth_url: Option<String>,
    /// Another device on the tailnet is a phone or tablet.
    pub has_phone: bool,
}

impl Status {
    pub fn parse(json: &str) -> anyhow::Result<Self> {
        let raw: RawStatus = serde_json::from_str(json).context("parsing `tailscale status --json`")?;
        let me = raw.self_node.unwrap_or(RawSelf { dns_name: String::new(), tailscale_ips: None });
        Ok(Self {
            backend_state: raw.backend_state,
            dns_name: me.dns_name.trim_end_matches('.').to_string(),
            ips: me.tailscale_ips.unwrap_or_default(),
            cert_domains: raw.cert_domains.unwrap_or_default(),
            magic_dns: raw.current_tailnet.and_then(|t| t.magic_dns_enabled),
            auth_url: Some(raw.auth_url).filter(|u| !u.is_empty()),
            has_phone: raw
                .peer
                .unwrap_or_default()
                .values()
                .any(|p| p.os.eq_ignore_ascii_case("ios") || p.os.eq_ignore_ascii_case("android")),
        })
    }

    pub fn running(&self) -> bool {
        self.backend_state == "Running"
    }

    pub fn https_enabled(&self) -> bool {
        !self.cert_domains.is_empty()
    }
}

/// `tailscale serve status --json` (an `ipn.ServeConfig`).
#[derive(Debug, Clone, Default)]
pub struct ServeStatus {
    pub raw: Value,
}

/// One served port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeRoute {
    pub port: u16,
    pub https: bool,
    /// Path → proxy target / handler description.
    pub handlers: BTreeMap<String, String>,
    pub funnel: bool,
}

impl ServeStatus {
    pub fn parse(json: &str) -> anyhow::Result<Self> {
        let raw = if json.trim().is_empty() {
            Value::Object(Default::default())
        } else {
            serde_json::from_str(json)?
        };
        Ok(Self { raw })
    }

    pub fn routes(&self) -> Vec<ServeRoute> {
        let mut out = Vec::new();
        let tcp = self.raw.get("TCP").and_then(Value::as_object);
        for (port_s, handler) in tcp.into_iter().flatten() {
            let Ok(port) = port_s.parse::<u16>() else { continue };
            let https = handler.get("HTTPS").and_then(Value::as_bool).unwrap_or(false);
            let mut handlers = BTreeMap::new();
            let mut funnel = false;
            for (hostport, web) in self.raw.get("Web").and_then(Value::as_object).into_iter().flatten() {
                if hostport.rsplit(':').next() != Some(port_s.as_str()) {
                    continue;
                }
                for (path, h) in web.get("Handlers").and_then(Value::as_object).into_iter().flatten() {
                    let target = h
                        .get("Proxy")
                        .or_else(|| h.get("Path"))
                        .or_else(|| h.get("Text"))
                        .and_then(Value::as_str)
                        .unwrap_or("?")
                        .to_string();
                    handlers.insert(path.clone(), target);
                }
                funnel |= self
                    .raw
                    .get("AllowFunnel")
                    .and_then(|f| f.get(hostport))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            }
            out.push(ServeRoute { port, https, handlers, funnel });
        }
        out.sort_by_key(|r| r.port);
        out
    }

    pub fn route(&self, port: u16) -> Option<ServeRoute> {
        self.routes().into_iter().find(|r| r.port == port)
    }

    /// True if `port` is served and its `/` handler proxies to `target`.
    pub fn proxies_to(&self, port: u16, target: &str) -> bool {
        self.route(port).and_then(|r| r.handlers.get("/").cloned()).is_some_and(|t| same_target(&t, target))
    }
}

fn same_target(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.trim_end_matches('/').replace("localhost", "127.0.0.1");
    norm(a) == norm(b)
}

pub struct Tailscale<R: Runner> {
    pub runner: R,
    pub bin: String,
    pub timeout: Duration,
    /// Prefix commands with `sudo` (for `set --operator`, `up`).
    pub sudo: bool,
}

impl Tailscale<SystemRunner> {
    pub fn system() -> Self {
        Self::with_runner(SystemRunner)
    }
}

impl<R: Runner> Tailscale<R> {
    pub fn with_runner(runner: R) -> Self {
        Self { runner, bin: program(), timeout: Duration::from_secs(20), sudo: false }
    }

    async fn ts(&self, args: &[&str]) -> anyhow::Result<Output> {
        let mut argv: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        if self.sudo {
            argv.insert(0, self.bin.clone());
            return self.runner.run("sudo", &argv, self.timeout).await;
        }
        self.runner.run(&self.bin, &argv, self.timeout).await
    }

    async fn ts_ok(&self, args: &[&str]) -> anyhow::Result<String> {
        let out = self.ts(args).await?;
        if !out.success {
            bail!("tailscale {} failed: {}", args.join(" "), out.stderr.trim());
        }
        Ok(out.stdout)
    }

    /// `tailscale version` (first line), or an error if it isn't installed.
    pub async fn version(&self) -> anyhow::Result<String> {
        Ok(self.ts_ok(&["version"]).await?.lines().next().unwrap_or_default().trim().to_string())
    }

    pub async fn status(&self) -> anyhow::Result<Status> {
        // `status --json` exits non-zero when logged out but still prints JSON.
        let out = self.ts(&["status", "--json"]).await?;
        Status::parse(&out.stdout)
    }

    pub async fn serve_status(&self) -> anyhow::Result<ServeStatus> {
        ServeStatus::parse(&self.ts_ok(&["serve", "status", "--json"]).await?)
    }

    /// Publish `target` (must be `http://127.0.0.1:<port>`) on tailnet HTTPS `port`.
    pub async fn serve_add(&self, port: u16, target: &str) -> anyhow::Result<()> {
        if !target.starts_with("http://127.0.0.1:") {
            bail!("refusing to serve non-local target {target}");
        }
        self.ts_ok(&["serve", "--bg", &format!("--https={port}"), target]).await.map(|_| ())
    }

    /// Remove Karta's route on `port` (never touches other ports).
    pub async fn serve_remove(&self, port: u16) -> anyhow::Result<()> {
        self.ts_ok(&["serve", &format!("--https={port}"), "off"]).await.map(|_| ())
    }

    /// `tailscale set --operator=<user>` so that user can run `serve` without root.
    /// Needs root: use an instance with `sudo = true`.
    pub async fn set_operator(&self, user: &str) -> anyhow::Result<()> {
        self.ts_ok(&["set", &format!("--operator={user}")]).await.map(|_| ())
    }

    /// `tailscale up` (needs root). Prints a login URL when not logged in.
    pub async fn up(&self) -> anyhow::Result<Output> {
        self.ts(&["up"]).await
    }
}

/// Admin-console page where MagicDNS and HTTPS certificates are switched on.
pub const ADMIN_DNS_URL: &str = "https://login.tailscale.com/admin/dns";

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn parses_status_fixture() {
        let s = Status::parse(include_str!("../tests/fixtures/status.json")).unwrap();
        assert!(s.running());
        assert_eq!(s.dns_name, "ubuntu-box.tail1234.ts.net");
        assert!(s.https_enabled());
        assert_eq!(s.magic_dns, Some(true));
        assert_eq!(s.auth_url, None);

        let s = Status::parse(include_str!("../tests/fixtures/status_needs_login.json")).unwrap();
        assert!(!s.running());
        assert!(!s.https_enabled());
        assert_eq!(s.auth_url.as_deref(), Some("https://login.tailscale.com/a/abc123"));
    }

    /// A new install, before `tailscale up`.
    #[test]
    fn parses_a_logged_out_status_with_nulls() {
        let s = Status::parse(
            r#"{"BackendState":"NeedsLogin","AuthURL":"","TailscaleIPs":null,
                "Self":{"DNSName":"","TailscaleIPs":null},
                "CurrentTailnet":null,"CertDomains":null,"Peer":null}"#,
        )
        .unwrap();
        assert_eq!(s.backend_state, "NeedsLogin");
        assert!(s.ips.is_empty() && s.auth_url.is_none());
    }

    #[test]
    fn parses_serve_status_fixture() {
        let s = ServeStatus::parse(include_str!("../tests/fixtures/serve_status.json")).unwrap();
        let routes = s.routes();
        assert_eq!(routes.len(), 2);
        let r443 = s.route(443).unwrap();
        assert!(r443.funnel);
        let r8080 = s.route(8080).unwrap();
        assert!(!r8080.funnel);
        assert!(s.proxies_to(8080, "http://localhost:8080/"));
        assert!(!s.proxies_to(8080, "http://127.0.0.1:18080"));
        assert!(ServeStatus::parse("").unwrap().routes().is_empty());
        assert!(ServeStatus::parse("{}").unwrap().routes().is_empty());
    }

    struct Recorder(Mutex<Vec<String>>);
    #[async_trait]
    impl Runner for Recorder {
        async fn run(&self, p: &str, a: &[String], _: Duration) -> anyhow::Result<Output> {
            self.0.lock().unwrap().push(format!("{p} {}", a.join(" ")));
            Ok(Output { success: true, ..Default::default() })
        }
    }

    #[tokio::test]
    async fn builds_serve_commands_and_refuses_remote_targets() {
        let ts = Tailscale::with_runner(Recorder(Mutex::new(vec![])));
        ts.serve_add(8080, "http://127.0.0.1:18080").await.unwrap();
        ts.serve_remove(8081).await.unwrap();
        assert!(ts.serve_add(8082, "http://10.0.0.5:80").await.is_err());
        let log = ts.runner.0.lock().unwrap().clone();
        assert_eq!(
            log,
            vec![
                "tailscale serve --bg --https=8080 http://127.0.0.1:18080",
                "tailscale serve --https=8081 off"
            ]
        );
    }
}
