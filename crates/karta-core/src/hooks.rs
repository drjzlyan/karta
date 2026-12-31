//! Extension points that let other crates feed the agent loop without core
//! depending on them: long-term memory, extra prompt sections, and traces.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::llm::{Message, Role};

/// One message, as it goes into episodic memory. Secrets are already removed.
#[derive(Debug, Clone, Copy)]
pub struct Said<'a> {
    pub role: Role,
    pub text: &'a str,
    /// The part the owner typed. Karta sends agents messages too.
    pub typed: Option<&'a str>,
    /// Where outside text in the conversation came from, if there is any.
    pub outside: Option<&'a str>,
}

/// What stands for the older part of a long conversation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Summary {
    pub text: String,
    /// The number of the last message it covers.
    pub upto: i64,
    /// Where outside text in the conversation came from, if there is any.
    pub outside: Option<String>,
}

/// A conversation as it was before a restart. Each message has its number.
#[derive(Debug, Clone, Default)]
pub struct Restored {
    pub summary: Option<Summary>,
    /// What was said since the summary.
    pub messages: Vec<(i64, Message)>,
    /// The last message before the last reset.
    pub cleared: i64,
}

/// What memory adds to the system prompt.
#[derive(Debug, Clone, Default)]
pub struct Recalled {
    pub text: String,
    /// Set if some of it was learned from outside text.
    pub outside: Option<String>,
}

/// Long-term memory, as the agent loop sees it. Implemented by `karta-memory`.
#[async_trait]
pub trait MemoryHook: Send + Sync {
    /// Text for the system prompt: who the owner is, and what's relevant to
    /// `text`, a new message in this conversation that isn't recorded yet.
    async fn context(&self, agent: &str, conversation: &str, text: &str) -> Recalled;
    /// Store one message in episodic memory. Returns its number.
    async fn record(&self, agent: &str, conversation: &str, said: Said<'_>) -> Option<i64>;
    /// A conversation, so a restart doesn't lose the thread.
    async fn recent(&self, agent: &str, conversation: &str) -> Restored;
    /// Where outside text in this conversation came from, if there is any.
    async fn outside(&self, agent: &str, conversation: &str) -> Option<String>;
    /// The owner cleared the conversation; don't reload it. Returns the last
    /// message that is gone.
    async fn cleared(&self, agent: &str, conversation: &str) -> i64;
    /// The agent has only this summary of the messages it covers. It was made
    /// from a chat loaded when there were `forgets`, after the reset `cleared`.
    async fn summarized(&self, _agent: &str, _conv: &str, _s: &Summary, _forgets: u64, _cleared: i64) {}
    /// Goes up each time the owner has something forgotten. A chat loaded
    /// before that may still have it.
    async fn forgets(&self) -> u64 {
        0
    }
}

/// Adds a section to the system prompt each turn (e.g. the skills index).
pub trait PromptSection: Send + Sync {
    fn section(&self, agent: &str) -> String;
}

/// Append-only JSONL log (audit trail, turn traces). Rotates once at 10 MB.
pub struct JsonLog {
    path: PathBuf,
    lock: Mutex<()>,
}

const MAX_LOG: u64 = 10 * 1024 * 1024;

impl JsonLog {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into(), lock: Mutex::new(()) }
    }

    /// Best effort: logging must never break a turn.
    pub fn write(&self, kind: &str, mut fields: Value) {
        fields["ts"] = json!(chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false));
        fields["kind"] = json!(kind);
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if std::fs::metadata(&self.path).is_ok_and(|m| m.len() > MAX_LOG) {
            let _ = std::fs::rename(&self.path, self.path.with_extension("old.jsonl"));
        }
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        if let Err(e) = opts.open(&self.path).and_then(|mut f| writeln!(f, "{fields}")) {
            tracing::warn!("could not write {}: {e}", self.path.display());
        }
    }
}
