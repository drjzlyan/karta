//! One sandboxed command's connection to the outside.
//!
//! The sandbox has no network. Karta listens on sockets in a folder that is
//! mounted read-only, so the command can't put something else in their place.
//! What comes out goes to the proxy, which asks the owner about new sites. For
//! previews the way in works backwards: the relay inside connects to Karta and
//! waits, and Karta uses such a waiting connection when someone opens the app.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use async_trait::async_trait;
use karta_core::ToolCtx;
use karta_core::guard::Guard;
use karta_core::tool::Refused;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use crate::address::Reach;
use crate::policy::{Policy, Site};
use crate::proxy::{self, Rule};
use crate::relay::{IN, OPEN, OUT};

/// New sites one command may have unanswered or refused.
const MAX_SITES: usize = 5;
/// Blocked sites worth telling; a command can try any number.
const MAX_TOLD: usize = 20;

/// Who is asking, and what for.
pub struct Caller {
    pub guard: Arc<dyn Guard>,
    pub agent: String,
    /// Set for an MCP server: its approvals are its own, because it may hold a key.
    pub server: Option<String>,
    pub why: String,
}

type Answer = Option<Result<Reach, String>>;

#[derive(Default)]
struct State {
    answers: BTreeMap<String, watch::Receiver<Answer>>,
    blocked: BTreeMap<String, String>,
}

struct Inner {
    policy: Arc<Policy>,
    caller: Caller,
    state: Mutex<State>,
    asking: AtomicUsize,
}

/// The questions of one command. Requests for the same site share one, and an
/// answer holds until the command ends.
#[derive(Clone)]
pub struct Asked(Arc<Inner>);

impl Asked {
    pub fn new(policy: Arc<Policy>, caller: Caller) -> Self {
        Self(Arc::new(Inner { policy, caller, state: Mutex::default(), asking: AtomicUsize::new(0) }))
    }

    pub fn by(policy: &Arc<Policy>, ctx: &ToolCtx, why: String) -> Self {
        let (guard, agent) = (ctx.guard.clone(), ctx.agent.clone());
        Self::new(policy.clone(), Caller { guard, agent, server: None, why })
    }

    /// The owner has a question open.
    pub fn waiting(&self) -> bool {
        self.0.asking.load(Ordering::SeqCst) > 0
    }

    /// What was blocked, for the agent.
    pub fn report(&self) -> Vec<String> {
        let s = self.0.state.lock().expect("not poisoned");
        let open = s.answers.iter().filter(|(_, a)| a.borrow().is_none());
        let open = open
            .map(|(site, _)| format!("the owner hasn't answered about {site} yet; try again when they have"));
        s.blocked.iter().map(|(site, why)| format!("blocked: {site} ({why})")).chain(open).collect()
    }

    fn block(&self, site: &str, why: &str) -> anyhow::Error {
        let mut s = self.0.state.lock().expect("not poisoned");
        if s.blocked.len() < MAX_TOLD && s.blocked.insert(site.into(), why.into()).is_none() {
            self.0.caller.guard.blocked(&self.0.caller.agent, site, why);
        }
        anyhow::anyhow!("{site}: {why}")
    }

    /// The answer to come, or `None` if it already has too many.
    fn ask(&self, site: &Site) -> Option<watch::Receiver<Answer>> {
        let name = site.to_string();
        let mut s = self.0.state.lock().expect("not poisoned");
        if let Some(answer) = s.answers.get(&name) {
            return Some(answer.clone());
        }
        let used = s.answers.values().filter(|a| !matches!(*a.borrow(), Some(Ok(_)))).count();
        if used >= MAX_SITES {
            return None;
        }
        let (tx, rx) = watch::channel(None);
        s.answers.insert(name, rx.clone());
        self.0.asking.fetch_add(1, Ordering::SeqCst);
        // On its own: the answer counts even if the program gave up waiting.
        let (me, site) = (self.0.clone(), site.clone());
        tokio::spawn(async move {
            let c = &me.caller;
            let last = "\nThis is the last new site it may ask about.";
            let why = format!("{}{}", c.why, if used + 1 == MAX_SITES { last } else { "" });
            let answer = me.policy.ask(c.guard.as_ref(), &c.agent, c.server.as_deref(), &site, &why).await;
            let _ = tx.send(Some(answer.map_err(|e| match e.downcast_ref::<Refused>() {
                Some(refused) => refused.why().to_string(),
                None => format!("{e:#}"),
            })));
            me.asking.fetch_sub(1, Ordering::SeqCst);
        });
        Some(rx)
    }
}

#[async_trait]
impl Rule for Asked {
    async fn check(&self, site: &Site) -> anyhow::Result<Reach> {
        if let Some(reach) = self.0.policy.known(site, self.0.caller.server.as_deref()) {
            return Ok(reach);
        }
        let name = site.to_string();
        // Nothing to ask about an address that is never allowed.
        self.0.policy.open(site).map_err(|_| self.block(&name, "a private address"))?;
        let Some(mut answer) = self.ask(site) else {
            return Err(self.block(&name, "too many new sites in one command"));
        };
        let answer = answer.wait_for(Option::is_some).await.map(|a| a.clone());
        match answer.ok().flatten() {
            Some(Ok(reach)) => Ok(reach),
            Some(Err(why)) => Err(self.block(&name, &why)),
            None => Err(self.block(&name, "the question got lost")),
        }
    }

    fn failed(&self, site: &Site, why: &anyhow::Error) {
        if why.is::<Refused>() {
            self.block(&site.to_string(), "it leads to a private address");
        }
    }
}

/// Wait for `work`, at most `limit`, not counting the time the owner takes to answer.
pub async fn within<T>(limit: Duration, asked: Option<&Asked>, work: impl Future<Output = T>) -> Option<T> {
    const STEP: Duration = Duration::from_millis(200);
    tokio::pin!(work);
    let mut left = limit;
    loop {
        let step = STEP.min(left);
        tokio::select! {
            biased;
            done = &mut work => return Some(done),
            () = tokio::time::sleep(step) => {}
        }
        if !asked.is_some_and(Asked::waiting) {
            left -= step;
            if left.is_zero() {
                return None;
            }
        }
    }
}

/// The sockets of one command. Dropping it cuts the command off.
pub struct Connection {
    dir: PathBuf,
    app: Option<App>,
    _tasks: JoinSet<()>,
}

impl Connection {
    /// `base` is only for these folders. With `inbound`, Karta listens on that
    /// port of this machine for the server the command runs.
    pub async fn open(base: &Path, asked: Asked, inbound: Option<u16>) -> anyhow::Result<Self> {
        // First, so that a port in use leaves nothing behind.
        let listener =
            match inbound {
                Some(port) => Some(TcpListener::bind(("127.0.0.1", port)).await.with_context(|| {
                    format!("port {port} is already in use on this machine; pick another")
                })?),
                None => None,
            };
        let id = uuid::Uuid::new_v4().simple().to_string();
        let mut c = Self { dir: base.join(&id[..10]), app: None, _tasks: JoinSet::new() };
        std::fs::create_dir_all(&c.dir)?;
        let out = UnixListener::bind(c.dir.join(OUT)).context("opening the command's way out")?;
        let rule: Arc<dyn Rule> = Arc::new(asked);
        c._tasks.spawn(async move {
            let mut open = JoinSet::new();
            loop {
                while open.try_join_next().is_some() {}
                match out.accept().await {
                    Ok((stream, _)) => drop(open.spawn(proxy::serve(stream, rule.clone()))),
                    Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        });
        if let Some(listener) = listener {
            let inn = UnixListener::bind(c.dir.join(IN)).context("opening the way to the app")?;
            let (tx, rx) = mpsc::channel(32);
            c._tasks.spawn(async move {
                loop {
                    match inn.accept().await {
                        Ok((stream, _)) => {
                            if tx.send(stream).await.is_err() {
                                return;
                            }
                        }
                        Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                    }
                }
            });
            let app = App(Arc::new(tokio::sync::Mutex::new(rx)));
            c.app = Some(app.clone());
            c._tasks.spawn(async move {
                let mut open = JoinSet::new();
                loop {
                    while open.try_join_next().is_some() {}
                    let Ok((mut from, _)) = listener.accept().await else {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    };
                    let app = app.clone();
                    open.spawn(async move {
                        if let Ok(mut to) = app.connect().await {
                            let _ = tokio::io::copy_bidirectional(&mut from, &mut to).await;
                        }
                    });
                }
            });
        }
        Ok(c)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The server inside accepts connections. (Karta's own port always does.)
    pub async fn ready(&self) -> bool {
        match &self.app {
            Some(app) => app.connect().await.is_ok(),
            None => false,
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Connections the relay has ready, each good for one visitor.
#[derive(Clone)]
struct App(Arc<tokio::sync::Mutex<mpsc::Receiver<UnixStream>>>);

impl App {
    async fn connect(&self) -> anyhow::Result<UnixStream> {
        let opened = async {
            loop {
                let mut c = self.0.lock().await.recv().await.context("the app has stopped")?;
                let mut answer = [0];
                // One that ended while it waited is no answer; take the next.
                if c.write_all(&[OPEN]).await.is_err() || c.read_exact(&mut answer).await.is_err() {
                    continue;
                }
                if answer[0] != OPEN {
                    bail!("the app isn't listening yet");
                }
                return Ok(c);
            }
        };
        tokio::time::timeout(Duration::from_secs(10), opened).await.context("the app didn't answer")?
    }
}

#[cfg(test)]
mod tests {
    use karta_core::Decision;
    use karta_core::guard::Action;
    use tokio::sync::Semaphore;

    use super::*;
    use crate::policy::Sites;

    /// Answers when it gets a permit: yes to names with "good" in them.
    struct Owner(Mutex<Vec<String>>, Semaphore, Mutex<Vec<String>>);
    #[async_trait]
    impl Guard for Owner {
        async fn check(&self, a: &Action) -> Decision {
            self.0.lock().unwrap().push(format!("{}: {}", a.agent, a.summary));
            self.1.acquire().await.unwrap().forget();
            if a.summary.contains("good") {
                Decision::AllowAlways
            } else {
                Decision::Deny("denied by user".into())
            }
        }
        fn blocked(&self, _: &str, site: &str, _: &str) {
            self.2.lock().unwrap().push(site.into());
        }
    }

    fn asked(permits: usize, server: Option<&str>, sites: Arc<Sites>) -> (Asked, Arc<Owner>) {
        let owner = Arc::new(Owner(Mutex::default(), Semaphore::new(permits), Mutex::default()));
        let caller = Caller {
            guard: owner.clone(),
            agent: "scout".into(),
            server: server.map(Into::into),
            why: "While running: npm run x".into(),
        };
        (Asked::new(Policy::new(sites), caller), owner)
    }
    fn site(s: &str) -> Site {
        Site::parse(s, 443).unwrap()
    }

    #[tokio::test]
    async fn requests_for_one_site_share_a_question() {
        let (a, owner) = asked(0, None, Arc::default());
        let all: Vec<_> = (0..4)
            .map(|i| {
                let a = a.clone();
                tokio::spawn(async move {
                    a.check(&site(if i % 2 == 0 { "good.com" } else { "good.com:80" })).await
                })
            })
            .collect();
        // The first program gives up; its question stays.
        tokio::time::sleep(Duration::from_millis(50)).await;
        all[0].abort();
        assert!(a.waiting() && a.report()[0].contains("good.com yet"), "{:?}", a.report());
        owner.1.add_permits(1);
        for t in all.into_iter().skip(1) {
            assert_eq!(t.await.unwrap().unwrap(), Reach::Public);
        }
        assert_eq!(a.check(&site("good.com")).await.unwrap(), Reach::Public);
        let q = owner.0.lock().unwrap();
        assert!(q.len() == 1 && q[0].contains("npm run x"), "{q:?}");
        assert!(!a.waiting() && a.report().is_empty());
    }

    #[tokio::test]
    async fn only_so_many_questions() {
        let (a, owner) = asked(99, None, Arc::default());
        for i in 0..8 {
            assert!(a.check(&site(&format!("bad{i}.com"))).await.is_err());
            assert!(a.check(&site(&format!("bad{i}.com"))).await.is_err()); // not asked again
        }
        assert!(a.check(&site("pypi.org")).await.is_ok(), "known sites still work");
        assert!(a.check(&site("10.0.0.1")).await.is_err());
        let q = owner.0.lock().unwrap();
        assert_eq!(q.len(), MAX_SITES);
        assert!(q[4].contains("last new site") && !q[3].contains("last new site"));
        assert_eq!(owner.2.lock().unwrap().len(), 9, "each blocked site is logged once");
        assert!(a.report().iter().any(|r| r == "blocked: bad0.com (denied by user)"), "{:?}", a.report());
    }

    #[tokio::test]
    async fn a_servers_approvals_are_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let sites = Sites::open(dir.path().join("sites.toml"));
        sites.approve(&site("team-good.com"), "a", None).unwrap();
        let (a, owner) = asked(9, Some("notes"), sites.clone());
        a.check(&site("good.com")).await.unwrap();
        a.check(&site("team-good.com")).await.unwrap();
        assert_eq!(owner.0.lock().unwrap().len(), 2, "the team's approvals don't cover servers");
        for (server, yes) in [(Some("notes"), true), (Some("other"), false), (None, false)] {
            let p = Policy::new(sites.clone());
            assert_eq!(p.known(&site("good.com"), server).is_some(), yes, "{server:?}");
        }
        assert!(!sites.sources().iter().any(|s| s == "https://good.com"));
    }

    #[tokio::test]
    async fn the_owners_time_does_not_count() {
        let (a, owner) = asked(0, None, Arc::default());
        let work = async {
            a.check(&site("good.com")).await.unwrap();
            "done"
        };
        let answer = async {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            owner.1.add_permits(1);
        };
        let (r, ()) = tokio::join!(within(Duration::from_millis(600), Some(&a), work), answer);
        assert_eq!(r, Some("done"));
        let forever = std::future::pending::<()>();
        assert_eq!(within(Duration::from_millis(300), Some(&a), forever).await, None);
    }

    #[tokio::test]
    async fn an_app_is_reached_through_the_relay() {
        let base = tempfile::tempdir().unwrap();
        let free = || std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let (outside, inside) = (free(), free());
        let (a, _) = asked(0, None, Arc::default());
        let c = Connection::open(base.path(), a.clone(), Some(outside)).await.unwrap();
        // The same port again: refused, and no folder left behind.
        assert!(Connection::open(base.path(), a, Some(outside)).await.is_err());
        assert_eq!(std::fs::read_dir(base.path()).unwrap().count(), 1);
        let relay = tokio::spawn(crate::relay::serve_app(c.dir().join(IN), inside));
        assert!(!c.ready().await, "nothing listens inside yet");

        let app = TcpListener::bind(("127.0.0.1", inside)).await.unwrap();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = app.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut b = [0; 5];
                    if s.read_exact(&mut b).await.is_ok() {
                        s.write_all(&b).await.unwrap();
                    }
                });
            }
        });
        assert!(c.ready().await);
        // More at once than the relay keeps ready.
        let visits: Vec<_> = (0..40)
            .map(|i| {
                tokio::spawn(async move {
                    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", outside)).await.unwrap();
                    let text = format!("hi{i:03}");
                    s.write_all(text.as_bytes()).await.unwrap();
                    let mut b = [0; 5];
                    s.read_exact(&mut b).await.unwrap();
                    assert_eq!(b, text.as_bytes());
                })
            })
            .collect();
        for v in visits {
            v.await.unwrap();
        }
        relay.abort();
        let dir = c.dir().to_path_buf();
        drop(c);
        assert!(!dir.exists());
    }
}
