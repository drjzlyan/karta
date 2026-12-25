//! Where an agent's Chrome may go.
//!
//! Two kinds of browser, never mixed. The ordinary one loads any public site,
//! so that pages work, but nothing on this machine or the home network. The one
//! for previews opens what agents made; such a page could carry something
//! private in an image address, so it reaches only approved sites.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::fetch::{
    ContinueRequestParams, EnableParams, EventRequestPaused, FailRequestParams, RequestPattern,
};
use chromiumoxide::cdp::browser_protocol::network::{ErrorReason, ResourceType};
use futures::StreamExt;
use karta_net::address::Reach;
use karta_net::policy::{Policy, Previews, Site};
use karta_net::proxy::Rule;
use url::Url;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Web,
    Preview,
}

/// Decides about each connection Chrome makes.
pub struct Connections {
    pub kind: Kind,
    pub policy: Arc<Policy>,
    pub previews: Previews,
}

#[async_trait]
impl Rule for Connections {
    async fn check(&self, site: &Site) -> anyhow::Result<Reach> {
        match self.kind {
            Kind::Web => self.policy.open(site),
            Kind::Preview if self.previews.has(site) => Ok(Reach::Anything),
            Kind::Preview => self.policy.known(site, None).ok_or_else(|| {
                anyhow::anyhow!("{site} is not an approved site; a preview can't load it. Use browser_open")
            }),
        }
    }
}

/// Follows one browser around: sites allowed for now, and redirects.
pub struct Watch {
    policy: Arc<Policy>,
    /// Sites the owner allowed once, until the browser leaves them.
    once: Mutex<Vec<Site>>,
    /// The agent made up the address, so it may not redirect to a new site.
    pub strict: AtomicBool,
    /// Where it wanted to go.
    stopped: Mutex<Option<Url>>,
}

impl Watch {
    pub fn new(policy: Arc<Policy>) -> Arc<Self> {
        Arc::new(Self {
            policy,
            once: Mutex::default(),
            strict: AtomicBool::new(true),
            stopped: Mutex::default(),
        })
    }

    pub fn may(&self, site: &Site) -> bool {
        self.policy.known(site, None).is_some()
            || self.once.lock().expect("not poisoned").iter().any(|s| s.same(site))
    }

    /// Agents may be able to write there, so links on it could be made up.
    pub fn is_local(&self, site: &Site) -> bool {
        self.policy.is_local(site)
    }

    pub fn allow(&self, site: Site) {
        self.once.lock().expect("not poisoned").push(site);
    }

    /// Forget the sites it has left.
    pub fn now_at(&self, site: Option<&Site>) {
        self.once.lock().expect("not poisoned").retain(|s| site.is_some_and(|site| s.same(site)));
    }

    pub fn take_stopped(&self) -> Option<Url> {
        self.stopped.lock().expect("not poisoned").take()
    }

    /// Whether the page may go to this address by itself.
    fn follow(&self, url: &str) -> bool {
        if !self.strict.load(Ordering::SeqCst) {
            return true;
        }
        let Ok(url) = Url::parse(url) else { return false };
        if !matches!(url.scheme(), "http" | "https") || Site::of(&url).is_ok_and(|s| self.may(&s)) {
            return true;
        }
        *self.stopped.lock().expect("not poisoned") = Some(url);
        false
    }

    /// Check every address the page itself goes to, redirects included.
    pub async fn start(self: &Arc<Self>, page: &Page) -> anyhow::Result<()> {
        let mut paused = page.event_listener::<EventRequestPaused>().await?;
        let main = page.mainframe().await?;
        let documents = RequestPattern::builder().resource_type(ResourceType::Document).build();
        page.execute(EnableParams::builder().pattern(documents).build()).await?;
        let (watch, page) = (self.clone(), page.clone());
        tokio::spawn(async move {
            while let Some(e) = paused.next().await {
                let id = e.request_id.clone();
                // Frames inside the page are like its images: not asked about.
                let inside = main.as_ref().is_some_and(|m| *m != e.frame_id);
                let _ = if inside || watch.follow(&e.request.url) {
                    page.execute(ContinueRequestParams::new(id)).await.map(drop)
                } else {
                    page.execute(FailRequestParams::new(id, ErrorReason::BlockedByClient)).await.map(drop)
                };
            }
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_yes_covers_both_web_ports_until_the_browser_leaves() {
        let watch = Watch::new(Policy::new(Arc::default()));
        let site = |s: &str| Site::parse(s, 443).unwrap();
        watch.allow(site("a.com:80"));
        assert!(watch.may(&site("a.com")) && !watch.may(&site("a.com:8443")) && !watch.may(&site("b.a.com")));
        watch.now_at(Some(&site("a.com")));
        assert!(watch.may(&site("a.com")));
        watch.now_at(Some(&site("b.com")));
        assert!(!watch.may(&site("a.com")));
    }
}
