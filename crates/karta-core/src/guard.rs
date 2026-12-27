//! The guard: every side effect the agent wants to perform is described as an
//! [`Action`] and checked here first (the Muse "Sentinel" idea: the agent loop
//! never touches the machine without passing an independent policy layer).
//!
//! [`ApprovalGuard`] auto-allows low-risk actions and asks a human (through an
//! [`Approver`], e.g. Telegram buttons) for risky ones.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, oneshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Risk {
    /// Read-only or confined to the workspace.
    Low,
    /// Has effects outside the workspace or is destructive; needs a human.
    High,
}

#[derive(Debug, Clone, Serialize)]
pub struct Action {
    pub agent: String,
    pub tool: String,
    /// Human-readable one-liner shown in the approval prompt.
    pub summary: String,
    pub risk: Risk,
    /// The answer can be remembered (a site).
    pub offer_always: bool,
    pub private: Option<Private>,
}

/// The summary is only for the owner who is asked.
#[derive(Debug, Clone, Serialize)]
pub struct Private {
    /// What the log keeps instead.
    pub log: String,
    /// The chat it is about. Other owners aren't asked.
    pub chat: String,
}

/// What the owner pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    No,
    Once,
    Always,
}

impl From<bool> for Answer {
    fn from(yes: bool) -> Self {
        if yes { Self::Once } else { Self::No }
    }
}

/// The reason when the owner pressed No, and not when nobody answered.
pub const SAID_NO: &str = "denied by user";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// And don't ask again. Only for an action with `offer_always`.
    AllowAlways,
    Deny(String),
}

#[async_trait]
pub trait Guard: Send + Sync {
    async fn check(&self, action: &Action) -> Decision;
    /// A site was blocked without a question, or after a no. Only for the log.
    fn blocked(&self, _agent: &str, _site: &str, _why: &str) {}
}

/// Allows everything. Only for tests and explicit `--yolo` local runs.
pub struct AllowAll;

#[async_trait]
impl Guard for AllowAll {
    async fn check(&self, _action: &Action) -> Decision {
        Decision::Allow
    }
}

/// Records every risky action, and every denial, in the audit log.
pub struct AuditGuard {
    inner: Arc<dyn Guard>,
    log: Arc<crate::hooks::JsonLog>,
}

impl AuditGuard {
    pub fn new(inner: Arc<dyn Guard>, log: Arc<crate::hooks::JsonLog>) -> Self {
        Self { inner, log }
    }
}

#[async_trait]
impl Guard for AuditGuard {
    async fn check(&self, action: &Action) -> Decision {
        let decision = self.inner.check(action).await;
        if action.risk > Risk::Low || decision != Decision::Allow {
            let (allowed, why) = match &decision {
                Decision::Allow => (true, ""),
                Decision::AllowAlways => (true, "always"),
                Decision::Deny(why) => (false, why.as_str()),
            };
            self.log.write(
                "action",
                serde_json::json!({"agent": action.agent, "tool": action.tool, "summary": action.private.as_ref().map_or(&action.summary, |p| &p.log), "allowed": allowed, "why": why}),
            );
        }
        decision
    }

    fn blocked(&self, agent: &str, site: &str, why: &str) {
        self.log.write("blocked", serde_json::json!({"agent": agent, "site": site, "why": why}));
    }
}

/// Something that can put an approval question in front of a human.
#[async_trait]
pub trait Approver: Send + Sync {
    /// Present the request; the answer arrives later via [`ApprovalBroker::resolve`].
    async fn request(&self, id: &str, action: &Action) -> anyhow::Result<()>;
}

/// Tracks pending approvals and wakes up whoever is waiting on them.
#[derive(Default, Clone)]
pub struct ApprovalBroker {
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<Answer>>>>,
}

impl ApprovalBroker {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn register(&self) -> (String, oneshot::Receiver<Answer>) {
        let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id.clone(), tx);
        (id, rx)
    }

    /// Deliver a human answer. Returns false if the id is unknown or expired.
    pub async fn resolve(&self, id: &str, answer: impl Into<Answer>) -> bool {
        match self.pending.lock().await.remove(id) {
            Some(tx) => tx.send(answer.into()).is_ok(),
            None => false,
        }
    }

    pub async fn forget(&self, id: &str) {
        self.pending.lock().await.remove(id);
    }
}

/// Auto-allows [`Risk::Low`]; asks the approver for anything higher and waits
/// up to `timeout` for an answer (no answer = deny).
pub struct ApprovalGuard {
    broker: ApprovalBroker,
    approver: Arc<dyn Approver>,
    timeout: Duration,
}

impl ApprovalGuard {
    pub fn new(broker: ApprovalBroker, approver: Arc<dyn Approver>, timeout: Duration) -> Self {
        Self { broker, approver, timeout }
    }
}

#[async_trait]
impl Guard for ApprovalGuard {
    async fn check(&self, action: &Action) -> Decision {
        if action.risk == Risk::Low {
            return Decision::Allow;
        }
        let (id, rx) = self.broker.register().await;
        if let Err(e) = self.approver.request(&id, action).await {
            self.broker.forget(&id).await;
            return Decision::Deny(format!("could not ask for approval: {e}"));
        }
        match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(Answer::Always)) if action.offer_always => Decision::AllowAlways,
            Ok(Ok(Answer::Once | Answer::Always)) => Decision::Allow,
            Ok(Ok(Answer::No)) => Decision::Deny(SAID_NO.into()),
            _ => {
                self.broker.forget(&id).await;
                Decision::Deny("approval timed out".into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AutoAnswer(ApprovalBroker, Answer);

    #[async_trait]
    impl Approver for AutoAnswer {
        async fn request(&self, id: &str, _action: &Action) -> anyhow::Result<()> {
            let (broker, id, ans) = (self.0.clone(), id.to_string(), self.1);
            tokio::spawn(async move { broker.resolve(&id, ans).await });
            Ok(())
        }
    }

    fn action(risk: Risk) -> Action {
        Action {
            agent: "a".into(),
            tool: "shell".into(),
            summary: "rm -rf x".into(),
            risk,
            offer_always: false,
            private: None,
        }
    }

    #[tokio::test]
    async fn low_risk_is_auto_allowed_high_risk_follows_human() {
        let broker = ApprovalBroker::new();
        let yes = ApprovalGuard::new(
            broker.clone(),
            Arc::new(AutoAnswer(broker.clone(), Answer::Once)),
            Duration::from_secs(1),
        );
        assert_eq!(yes.check(&action(Risk::Low)).await, Decision::Allow);
        assert_eq!(yes.check(&action(Risk::High)).await, Decision::Allow);

        let no = ApprovalGuard::new(
            broker.clone(),
            Arc::new(AutoAnswer(broker.clone(), Answer::No)),
            Duration::from_secs(1),
        );
        assert!(matches!(no.check(&action(Risk::High)).await, Decision::Deny(_)));

        // "Always" only counts where it was offered.
        let always = ApprovalGuard::new(
            broker.clone(),
            Arc::new(AutoAnswer(broker.clone(), Answer::Always)),
            Duration::from_secs(1),
        );
        assert_eq!(always.check(&action(Risk::High)).await, Decision::Allow);
        let site = Action { offer_always: true, ..action(Risk::High) };
        assert_eq!(always.check(&site).await, Decision::AllowAlways);
    }

    #[tokio::test]
    async fn risky_actions_are_audited() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let g = AuditGuard::new(Arc::new(AllowAll), Arc::new(crate::hooks::JsonLog::new(&path)));
        g.check(&action(Risk::Low)).await;
        g.check(&action(Risk::High)).await;
        let log = std::fs::read_to_string(&path).unwrap();
        assert_eq!(log.lines().count(), 1);
        assert!(log.contains("rm -rf x") && log.contains("\"allowed\":true"));
        let private = Private { log: "2 memories".into(), chat: "1".into() };
        g.check(&Action { private: Some(private), ..action(Risk::High) }).await;
        let log = std::fs::read_to_string(&path).unwrap();
        assert!(log.lines().last().unwrap().contains("2 memories"));
        assert_eq!(log.matches("rm -rf x").count(), 1);
    }

    struct Silent;
    #[async_trait]
    impl Approver for Silent {
        async fn request(&self, _: &str, _: &Action) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn no_answer_times_out_to_deny() {
        let g = ApprovalGuard::new(ApprovalBroker::new(), Arc::new(Silent), Duration::from_millis(20));
        assert_eq!(g.check(&action(Risk::High)).await, Decision::Deny("approval timed out".into()));
    }
}
