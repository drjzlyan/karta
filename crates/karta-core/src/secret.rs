//! Secrets are referred to by handle (`secret://name`) everywhere the model can
//! see. Real values are only resolved at the tool boundary, with a scope check,
//! and are scrubbed from any text going back to the model or the logs.

use async_trait::async_trait;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};

pub const HANDLE_PREFIX: &str = "secret://";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretMeta {
    pub name: String,
    /// Tools / MCP servers allowed to use this secret. `*` means any.
    pub scopes: Vec<String>,
    pub created_at: String,
    pub last_used_at: Option<String>,
}

impl SecretMeta {
    pub fn allows(&self, scope: &str) -> bool {
        self.scopes.iter().any(|s| s == "*" || s == scope)
    }
}

#[async_trait]
pub trait SecretStore: Send + Sync {
    /// Resolve a secret for use by `scope`. Errors if missing or out of scope.
    async fn resolve(&self, name: &str, scope: &str) -> anyhow::Result<SecretString>;
    async fn put(&self, name: &str, value: SecretString, scopes: Vec<String>)
    -> anyhow::Result<()>;
    async fn list(&self) -> anyhow::Result<Vec<SecretMeta>>;
    async fn remove(&self, name: &str) -> anyhow::Result<bool>;
    /// All values currently stored, for redaction only.
    async fn values_for_redaction(&self) -> Vec<SecretString>;
}

/// Parse `secret://name` into `name`.
pub fn parse_handle(s: &str) -> Option<&str> {
    s.strip_prefix(HANDLE_PREFIX).filter(|n| !n.is_empty())
}

pub fn handle(name: &str) -> String {
    format!("{HANDLE_PREFIX}{name}")
}

/// Replace any occurrence of a known secret value with `[REDACTED]`.
/// Values shorter than 6 chars are skipped to avoid shredding normal text.
pub fn redact(text: &str, secrets: &[SecretString]) -> String {
    let mut out = text.to_string();
    for s in secrets {
        let v = s.expose_secret();
        if v.len() >= 6 && out.contains(v) {
            out = out.replace(v, "[REDACTED]");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_and_redaction() {
        assert_eq!(parse_handle("secret://github"), Some("github"));
        assert_eq!(parse_handle("secret://"), None);
        assert_eq!(parse_handle("github"), None);
        let s = vec![
            SecretString::from("sk-abcdef123".to_string()),
            SecretString::from("abc".to_string()),
        ];
        assert_eq!(redact("token=sk-abcdef123 abc", &s), "token=[REDACTED] abc");
    }

    #[test]
    fn scopes() {
        let m = SecretMeta {
            name: "x".into(),
            scopes: vec!["shell".into()],
            created_at: String::new(),
            last_used_at: None,
        };
        assert!(m.allows("shell"));
        assert!(!m.allows("github-mcp"));
    }
}
