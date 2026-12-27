//! May this agent contact this site? One answer for every way out.
//!
//! Sites that work from the start or that the owner approved: yes. Private
//! addresses: no, unless the owner listed them. Anything else: ask.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Context;
use karta_core::guard::{Action, Decision, Guard};
use karta_core::tool::Refused;
use karta_core::{Risk, ToolCtx};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::address::{self, Reach};
use crate::command::Questions;

/// Installing from npm needs no question. It takes uploads at the same address,
/// which can't be helped. PyPI, crates.io and Go ask like any other site: their
/// hosting networks let a connection to one site ask for another inside the
/// encryption, where nothing can check it.
const BUILT_IN: &[&str] = &["registry.npmjs.org"];

/// Why it was blocked, in the log.
pub(crate) const PRIVATE: &str = "a private address";

/// Nobody was asked about these.
pub(crate) fn built_in(site: &Site) -> bool {
    site.usual_port() && BUILT_IN.contains(&site.host.as_str())
}

/// A host and port, the way approvals name them.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Site {
    /// Lowercase ASCII (`xn--…` for other letters), IPv6 in brackets.
    pub host: String,
    pub port: u16,
}

impl Site {
    /// From `example.com:443`; `port` is for when there is none.
    pub fn parse(authority: &str, port: u16) -> anyhow::Result<Self> {
        let url = Url::parse(&format!("http://{authority}/")).context("not a site")?;
        anyhow::ensure!(url.username().is_empty() && url.password().is_none(), "not a site");
        // The URL drops `:80`, so look for a port in the text.
        let written = authority.rsplit_once(':').and_then(|(_, p)| p.parse().ok());
        Ok(Self { port: written.unwrap_or(port), ..Self::of(&url)? })
    }

    pub fn of(url: &Url) -> anyhow::Result<Self> {
        let host = url.host_str().context("no site in the address")?.trim_end_matches('.').to_string();
        // Stricter than URLs are: `*` and `,` mean something in a page's content policy.
        let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '[' | ']' | ':');
        anyhow::ensure!(!host.is_empty() && host.chars().all(plain), "no site in the address");
        Ok(Self { host, port: url.port_or_known_default().context("no port in the address")? })
    }

    /// An approval without a port covers the web's own two.
    pub(crate) fn usual_port(&self) -> bool {
        matches!(self.port, 80 | 443)
    }

    /// One approval covers both: ports 80 and 443 count as the same.
    pub fn same(&self, other: &Site) -> bool {
        self.to_string() == other.to_string()
    }

    fn is_loopback(&self) -> bool {
        matches!(self.host.as_str(), "localhost" | "127.0.0.1")
    }
}

impl std::fmt::Display for Site {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.usual_port() { f.write_str(&self.host) } else { write!(f, "{}:{}", self.host, self.port) }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    /// Devices at home an agent may reach, like `192.168.1.20:8123`. Only the
    /// owner adds these, here; agents can't ask for them.
    #[serde(default)]
    local: Vec<String>,
    #[serde(default)]
    approved: Vec<Approved>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Approved {
    /// `example.com`, or `example.com:5432` for an unusual port.
    pub site: String,
    /// Set if it is only for this MCP server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// The agent that asked, and when.
    #[serde(default)]
    pub by: String,
    #[serde(default)]
    pub on: String,
}

/// `~/.karta/sites.toml`. Read each time, so edits count at once.
#[derive(Default)]
pub struct Sites {
    /// `None`: nothing approved, nothing saved (tests).
    file: Option<PathBuf>,
    writing: Mutex<()>,
}

impl Sites {
    pub fn open(file: impl Into<PathBuf>) -> Arc<Self> {
        Arc::new(Self { file: Some(file.into()), writing: Mutex::default() })
    }

    fn read(&self) -> anyhow::Result<File> {
        let Some(file) = &self.file else { return Ok(File::default()) };
        match std::fs::read_to_string(file) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("{} has a mistake", file.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(File::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", file.display())),
        }
    }

    /// A file that can't be read approves nothing.
    fn load(&self) -> File {
        self.read().unwrap_or_else(|e| {
            tracing::warn!("no approved sites: {e:#}");
            File::default()
        })
    }

    /// How far a connection to a site the owner approved for the team may go.
    pub fn approved(&self, site: &Site) -> Option<Reach> {
        self.approved_for(site, None)
    }

    /// The same for an MCP server, which has approvals of its own.
    fn approved_for(&self, site: &Site, server: Option<&str>) -> Option<Reach> {
        let f = self.load();
        let is = |text: &str| Site::parse(text, site.port).is_ok_and(|s| s == *site);
        if f.local.iter().any(|l| is(l)) {
            return Some(Reach::Anything);
        }
        let name = site.to_string();
        let same = |a: &Approved| {
            a.server.as_deref() == server && Site::parse(&a.site, 443).is_ok_and(|s| s.to_string() == name)
        };
        f.approved.iter().any(same).then_some(Reach::Public)
    }

    pub fn list(&self) -> Vec<Approved> {
        self.load().approved
    }

    /// For the owner to see and change: approved sites, and devices at home.
    pub fn all(&self) -> anyhow::Result<(Vec<Approved>, Vec<String>)> {
        self.read().map(|f| (f.approved, f.local))
    }

    /// The owner lets agents reach a device at home, or this machine.
    pub fn add_local(&self, device: &str) -> anyhow::Result<()> {
        Site::parse(device, 80)?;
        self.change(|f| {
            if !f.local.iter().any(|l| l == device) {
                f.local.push(device.into());
            }
        })
    }

    /// Ask about this site again. Returns false if it wasn't there.
    pub fn remove(&self, site: &str, server: Option<&str>) -> anyhow::Result<bool> {
        self.change(|f| {
            let before = f.approved.len();
            f.approved.retain(|a| !(a.site == site && a.server.as_deref() == server));
            f.approved.len() < before
        })
    }

    pub fn remove_local(&self, device: &str) -> anyhow::Result<bool> {
        self.change(|f| {
            let before = f.local.len();
            f.local.retain(|l| l != device);
            f.local.len() < before
        })
    }

    fn change<T>(&self, f: impl FnOnce(&mut File) -> T) -> anyhow::Result<T> {
        let file = self.file.as_ref().context("there is no list of sites")?;
        let _one = self.writing.lock().expect("not poisoned");
        // Not `load`: a file with a mistake must not be replaced.
        let mut list = self.read()?;
        let out = f(&mut list);
        save(file, &list)?;
        Ok(out)
    }

    /// For a page's content policy: what it may load from besides itself.
    pub fn sources(&self) -> Vec<String> {
        let f = self.load();
        let site = |s: &str| Site::parse(s, 443).ok();
        let team = f.approved.iter().filter(|a| a.server.is_none());
        let web = team.filter_map(|a| site(&a.site));
        let web = web.flat_map(|s| ["https", "http", "wss"].map(|scheme| format!("{scheme}://{s}")));
        web.chain(f.local.iter().filter_map(|l| site(l)).map(|s| format!("http://{s}"))).collect()
    }

    pub fn approve(&self, site: &Site, by: &str, server: Option<&str>) -> anyhow::Result<()> {
        if self.file.is_none() {
            return Ok(());
        }
        let name = site.to_string();
        let on = chrono::Local::now().format("%Y-%m-%d").to_string();
        self.change(|f| {
            if !f.approved.iter().any(|a| a.site == name && a.server.as_deref() == server) {
                f.approved.push(Approved { site: name, server: server.map(Into::into), by: by.into(), on });
            }
        })
    }
}

fn save(file: &Path, f: &File) -> anyhow::Result<()> {
    let text = format!(
        "# Sites your agents may contact without asking. Delete an entry to be asked again.\n\
         # `local` is for devices at home, like \"192.168.1.20:8123\"; agents can't ask for those.\n\n{}",
        toml::to_string(f)?
    );
    let new = file.with_extension("toml.new");
    std::fs::write(&new, text)?;
    std::fs::rename(&new, file).with_context(|| format!("saving {}", file.display()))
}

/// Ports of running previews: the one local address an agent's browser may open.
#[derive(Default, Clone)]
pub struct Previews(Arc<Mutex<Vec<u16>>>);

impl Previews {
    pub fn add(&self, port: u16) {
        self.0.lock().expect("not poisoned").push(port);
    }
    pub fn remove(&self, port: u16) {
        self.0.lock().expect("not poisoned").retain(|p| *p != port);
    }
    pub fn has(&self, site: &Site) -> bool {
        site.is_loopback() && self.0.lock().expect("not poisoned").contains(&site.port)
    }
}

pub struct Policy {
    pub sites: Arc<Sites>,
    /// How far a site may lead that isn't listed as local. `Anything` only in tests.
    reach: Reach,
    offline: bool,
    pub(crate) questions: Mutex<Questions>,
}

impl Policy {
    pub fn new(sites: Arc<Sites>) -> Arc<Self> {
        Arc::new(Self { sites, reach: Reach::Public, offline: false, questions: Mutex::default() })
    }

    /// Nothing can be reached, whatever anyone approves. For `karta eval`.
    pub fn offline() -> Arc<Self> {
        let (sites, questions) = Default::default();
        Arc::new(Self { sites, reach: Reach::Public, offline: true, questions })
    }

    /// Treats this machine as a public site, because test servers run on it.
    #[doc(hidden)]
    pub fn for_tests(sites: Arc<Sites>) -> Arc<Self> {
        Arc::new(Self { sites, reach: Reach::Anything, offline: false, questions: Mutex::default() })
    }

    /// For what needs no approval (an address the agent didn't make up, or a
    /// picture on a page): any public site, and what the owner listed as local.
    pub fn open(&self, site: &Site) -> anyhow::Result<Reach> {
        if self.offline {
            return Err(Refused::new("there is no network here").into());
        }
        if let Some(Reach::Anything) = self.sites.approved(site) {
            return Ok(Reach::Anything);
        }
        if let Ok(ip) = site.host.trim_matches(['[', ']']).parse()
            && !address::allowed(ip, self.reach)
        {
            return Err(address::refused(&site.host));
        }
        Ok(self.reach)
    }

    /// [`open`](Self::open) for an agent's tool. What is refused goes in the log.
    pub fn open_for(&self, ctx: &ToolCtx, site: &Site) -> anyhow::Result<Reach> {
        self.open_logged(ctx.guard.as_ref(), &ctx.agent, site)
    }

    fn open_logged(&self, guard: &dyn Guard, agent: &str, site: &Site) -> anyhow::Result<Reach> {
        self.open(site).inspect_err(|_| guard.blocked(agent, &shown(&site.to_string()), PRIVATE))
    }

    /// `None`: the owner has to be asked. `server`: for this MCP server.
    pub fn known(&self, site: &Site, server: Option<&str>) -> Option<Reach> {
        if self.offline {
            return None;
        }
        let built_in = built_in(site);
        self.sites.approved_for(site, server).map(|r| r.max(self.reach)).or(built_in.then_some(self.reach))
    }

    /// A device at home, which agents may be able to write to.
    pub fn is_local(&self, site: &Site) -> bool {
        self.sites.approved(site) == Some(Reach::Anything)
    }

    /// Ask the owner if needed. `why` says what for. Nothing is looked up before
    /// the answer: a name can carry data too.
    pub async fn allow(&self, ctx: &ToolCtx, site: &Site, why: &str) -> anyhow::Result<Reach> {
        self.ask(ctx.guard.as_ref(), &ctx.agent, None, site, why).await
    }

    /// [`allow`](Self::allow) for `agent`, or for an MCP server.
    pub async fn ask(
        &self,
        guard: &dyn Guard,
        agent: &str,
        server: Option<&str>,
        site: &Site,
        why: &str,
    ) -> anyhow::Result<Reach> {
        if let Some(reach) = self.known(site, server) {
            return Ok(reach);
        }
        let reach = self.open_logged(guard, agent, site)?;
        let action = Action {
            agent: agent.into(),
            tool: "network".into(),
            summary: format!("connect to {}\n\n{why}", shown(&site.to_string())),
            risk: Risk::High,
            offer_always: true,
            private: None,
        };
        match guard.check(&action).await {
            Decision::Allow => {}
            Decision::AllowAlways => self.sites.approve(site, agent, server)?,
            Decision::Deny(why) => return Err(Refused::new(why).into()),
        }
        Ok(reach)
    }
}

/// Cut a long name at the front: its end says who owns it.
fn shown(site: &str) -> String {
    match site.len() {
        0..=80 => site.into(),
        n => format!("…{}", site.get(n - 80..).unwrap_or(site)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(s: &str) -> Site {
        Site::parse(s, 443).unwrap()
    }

    #[test]
    fn names_sites_one_way() {
        assert_eq!(site("Example.COM."), site("example.com:443"));
        assert_eq!(site("example.com:80").port, 80);
        assert_eq!(site("example.com:5432").to_string(), "example.com:5432");
        assert_eq!(site("bücher.example").to_string(), "xn--bcher-kva.example");
        assert_eq!(site("[::1]:8080").to_string(), "[::1]:8080");
        // `*` and `,` would mean something in a page's content policy.
        for bad in ["", "a b", "me@example.com", "*", "*.com", "a,b.com", "a'b.com"] {
            assert!(Site::parse(bad, 443).is_err(), "{bad}");
        }
        let long = format!("{}.evil.com", "good-bank.com.".repeat(20));
        assert!(shown(&long).starts_with('…') && shown(&long).ends_with(".evil.com"));
    }

    #[test]
    fn remembers_exact_sites() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sites.toml");
        let sites = Sites::open(&file);
        assert_eq!(sites.approved(&site("example.com")), None);
        sites.approve(&site("example.com"), "scout", None).unwrap();
        sites.approve(&site("example.com:80"), "scout", None).unwrap(); // the same approval
        sites.approve(&site("db.example.com:5432"), "scout", None).unwrap();
        assert_eq!(sites.list().len(), 2);
        assert_eq!(sites.list()[0].by, "scout");
        let sites = Sites::open(&file);
        for yes in ["example.com", "example.com:80", "db.example.com:5432"] {
            assert_eq!(sites.approved(&site(yes)), Some(Reach::Public), "{yes}");
        }
        for no in ["www.example.com", "example.com:8443", "db.example.com", "example.com.evil.com"] {
            assert_eq!(sites.approved(&site(no)), None, "{no}");
        }
    }

    #[test]
    fn the_owner_edits_the_list() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sites.toml");
        let sites = Sites::open(&file);
        sites.approve(&site("example.com"), "scout", None).unwrap();
        sites.approve(&site("example.com"), "docs", Some("docs")).unwrap();
        // The team's approval goes, the server's own stays.
        assert!(sites.remove("example.com", None).unwrap());
        assert!(!sites.remove("example.com", None).unwrap());
        assert_eq!(sites.approved(&site("example.com")), None);
        assert_eq!(sites.approved_for(&site("example.com"), Some("docs")), Some(Reach::Public));

        sites.add_local("192.168.1.20:8123").unwrap();
        sites.add_local("192.168.1.20:8123").unwrap();
        assert!(sites.add_local("not a device").is_err());
        assert_eq!(sites.approved(&site("192.168.1.20:8123")), Some(Reach::Anything));
        assert_eq!(sites.all().unwrap().1.len(), 1);
        assert!(sites.remove_local("192.168.1.20:8123").unwrap());
        assert_eq!(sites.approved(&site("192.168.1.20:8123")), None);

        std::fs::write(&file, "local = [oops").unwrap();
        assert!(sites.all().is_err() && sites.remove("example.com", Some("docs")).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "local = [oops");
    }

    /// Keeps what was blocked.
    #[derive(Default)]
    struct Log(Mutex<Vec<String>>);
    #[async_trait::async_trait]
    impl Guard for Log {
        async fn check(&self, _: &Action) -> Decision {
            Decision::Allow
        }
        fn blocked(&self, agent: &str, site: &str, why: &str) {
            self.0.lock().unwrap().push(format!("{agent} {site} {why}"));
        }
    }

    #[tokio::test]
    async fn refused_private_addresses_are_logged() {
        let p = Policy::new(Arc::default());
        let log = Log::default();
        assert!(p.ask(&log, "scout", None, &site("127.0.0.1:80"), "x").await.is_err());
        assert!(p.ask(&log, "scout", None, &site("example.com"), "x").await.is_ok());
        assert_eq!(*log.0.lock().unwrap(), ["scout 127.0.0.1 a private address"]);
    }

    #[test]
    fn a_broken_file_approves_nothing_and_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sites.toml");
        std::fs::write(&file, "local = [oops").unwrap();
        let sites = Sites::open(&file);
        assert!(sites.approve(&site("example.com"), "a", None).is_err());
        assert_eq!(sites.approved(&site("example.com")), None);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "local = [oops");
    }

    #[tokio::test]
    async fn offline_reaches_nothing_even_when_approved() {
        let p = Policy::offline();
        for s in ["registry.npmjs.org", "example.com"] {
            assert_eq!(p.known(&site(s), None), None);
            assert!(p.open(&site(s)).is_err());
            assert!(p.ask(&karta_core::guard::AllowAll, "a", None, &site(s), "").await.is_err());
        }
    }

    #[test]
    fn private_addresses_only_from_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sites.toml");
        std::fs::write(&file, "local = [\"192.168.1.20:8123\"]").unwrap();
        let p = Policy::new(Sites::open(&file));
        assert_eq!(p.open(&site("192.168.1.20:8123")).unwrap(), Reach::Anything);
        assert_eq!(p.open(&site("example.com")).unwrap(), Reach::Public);
        for no in ["192.168.1.20", "192.168.1.21:8123", "127.0.0.1:80", "[::1]:80"] {
            assert!(p.open(&site(no)).is_err(), "{no}");
        }
        assert_eq!(p.known(&site("registry.npmjs.org"), None), Some(Reach::Public));
        for asks in ["registry.npmjs.org:8080", "pypi.org", "static.crates.io", "proxy.golang.org"] {
            assert_eq!(p.known(&site(asks), None), None, "{asks}");
        }
        assert_eq!(p.known(&site("github.com"), None), None);
    }
}
