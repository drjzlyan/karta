//! Extension points that let other crates feed the agent loop without core
//! depending on them: long-term memory, extra prompt sections, and traces.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::llm::{Message, Role};

/// Long-term memory, as the agent loop sees it. Implemented by `karta-memory`.
#[async_trait]
pub trait MemoryHook: Send + Sync {
    /// Text for the system prompt: who the owner is, and what's relevant now.
    async fn context(&self, agent: &str, text: &str) -> String;
    /// Store one message in episodic memory.
    async fn record(&self, agent: &str, conversation: &str, role: Role, text: &str);
    /// Recent messages of a conversation, so a restart doesn't lose the thread.
    async fn recent(&self, agent: &str, conversation: &str) -> Vec<Message>;
    /// The owner cleared the conversation; don't reload it.
    async fn cleared(&self, agent: &str, conversation: &str);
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
