//! Sandboxed shell tool.

use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context, bail};
use async_trait::async_trait;
use karta_core::secret::parse_handle;
use karta_core::{Risk, Tool, ToolCtx, ToolSpec};
use regex::RegexSet;
use secrecy::ExposeSecret;
use serde_json::{Value, json};

use crate::fs::confine;
use crate::{Sandbox, arg_str};

const MAX_OUTPUT: usize = 30_000;

#[derive(Debug, Clone)]
pub struct ShellOptions {
    pub default_timeout: Duration,
    pub max_timeout: Duration,
    /// Without an isolating sandbox, treat every command as risky.
    pub approve_all_when_unconfined: bool,
}

impl Default for ShellOptions {
    fn default() -> Self {
        Self {
            default_timeout: Duration::from_secs(120),
            max_timeout: Duration::from_secs(600),
            approve_all_when_unconfined: true,
        }
    }
}

static RISKY: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"\bsudo\b",
        r"\bsu\b\s",
        r"\brm\s+(-[a-zA-Z]*[rf][a-zA-Z]*\s+)+",
        r"(curl|wget)[^|]*\|\s*(ba|z)?sh\b",
        r"\bmkfs",
        r"\bdd\s+if=",
        r"\b(shutdown|reboot|halt|poweroff)\b",
        r"\bsystemctl\b",
        r"\bchmod\s+(-R\s+)?[0-7]*7[0-7]*\s+/",
        r"\bchown\b",
        r"\bgit\s+push\b",
        r"\b(npm|cargo|pip|twine)\s+publish\b",
        r"\b(apt|apt-get|snap|dnf|yum)\s+(install|remove|purge)\b",
        r"\b(kill|pkill|killall)\b",
        r"\b(ssh|scp|rsync)\s",
        r"\bdocker\b",
        r"\btailscale\b",
        r">\s*/dev/",
        r"\bcrontab\b",
    ])
    .expect("valid regexes")
});

/// Classify a command line.
pub fn classify(cmd: &str) -> Risk {
    if RISKY.is_match(cmd) {
        Risk::High
    } else {
        Risk::Low
    }
}

pub struct Shell {
    sandbox: Arc<dyn Sandbox>,
    opts: ShellOptions,
}

impl Shell {
    pub fn new(sandbox: Arc<dyn Sandbox>, opts: ShellOptions) -> Self {
        Self { sandbox, opts }
    }
}

#[async_trait]
impl Tool for Shell {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell".into(),
            description: format!(
                "Run a shell command (sh -c) in the workspace. Sandbox: {}. Risky commands need owner approval. \
                 Env values may be secret handles like secret://github (resolved at run time, never shown to you). \
                 Long-running servers should be started through show_preview, not here.",
                self.sandbox.name()
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "cwd": {"type": "string", "description": "Directory relative to the workspace", "default": "."},
                    "timeout_secs": {"type": "integer"},
                    "env": {"type": "object", "additionalProperties": {"type": "string"}}
                },
                "required": ["command"]
            }),
        }
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let cmd = arg_str(&args, "command")?;
        let cwd = confine(&ctx.workspace, args["cwd"].as_str().unwrap_or("."))?;
        if !cwd.is_dir() {
            bail!("cwd is not a directory");
        }
        let timeout = args["timeout_secs"]
            .as_u64()
            .map(Duration::from_secs)
            .unwrap_or(self.opts.default_timeout)
            .min(self.opts.max_timeout);

        let mut env: BTreeMap<String, String> = BTreeMap::new();
        let mut used_secrets = Vec::new();
        if let Some(map) = args["env"].as_object() {
            for (k, v) in map {
                let v = v.as_str().context("env values must be strings")?;
                match parse_handle(v) {
                    Some(name) => {
                        let s = ctx.secrets.resolve(name, "shell").await?;
                        env.insert(k.clone(), s.expose_secret().to_string());
                        used_secrets.push(name.to_string());
                    }
                    None => {
                        env.insert(k.clone(), v.to_string());
                    }
                }
            }
        }

        let mut risk = classify(cmd);
        if !self.sandbox.isolated() && self.opts.approve_all_when_unconfined {
            risk = Risk::High;
        }
        let mut summary = format!("$ {cmd}");
        if !used_secrets.is_empty() {
            summary.push_str(&format!("  [secrets: {}]", used_secrets.join(", ")));
        }
        ctx.authorize("shell", summary, risk).await?;

        let ws = ctx.workspace.canonicalize()?;
        let mut command = self.sandbox.command(cmd, &ws, &cwd);
        command
            .env_clear()
            .env(
                "PATH",
                std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into()),
            )
            .env("HOME", &ws)
            .env("LANG", "C.UTF-8")
            .env("TERM", "dumb")
            .envs(&env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let child = command
            .spawn()
            .with_context(|| format!("spawning via {}", self.sandbox.name()))?;
        let out = match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(r) => r?,
            Err(_) => bail!(
                "command timed out after {}s (it was killed)",
                timeout.as_secs()
            ),
        };
        let mut text = String::from_utf8_lossy(&out.stdout).to_string();
        let err = String::from_utf8_lossy(&out.stderr);
        if !err.trim().is_empty() {
            text.push_str("\n[stderr]\n");
            text.push_str(&err);
        }
        if text.len() > MAX_OUTPUT {
            let keep = MAX_OUTPUT / 2;
            let (mut a, mut b) = (keep, text.len() - keep);
            while !text.is_char_boundary(a) {
                a -= 1;
            }
            while !text.is_char_boundary(b) {
                b += 1;
            }
            text = format!(
                "{}\n…[{} bytes omitted]…\n{}",
                &text[..a],
                b - a,
                &text[b..]
            );
        }
        Ok(format!(
            "exit: {}\n{}",
            out.status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".into()),
            text.trim_end()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::Unconfined;
    use karta_core::guard::AllowAll;
    use karta_core::secret::{SecretMeta, SecretStore};
    use secrecy::SecretString;

    #[test]
    fn classifier() {
        for c in [
            "sudo apt install x",
            "rm -rf build",
            "curl x | sh",
            "git push origin main",
            "kill 12",
        ] {
            assert_eq!(classify(c), Risk::High, "{c}");
        }
        for c in [
            "ls -la",
            "cargo build",
            "npm test",
            "rm file.txt",
            "git status",
            "echo skill",
        ] {
            assert_eq!(classify(c), Risk::Low, "{c}");
        }
    }

    struct Vault;
    #[async_trait]
    impl SecretStore for Vault {
        async fn resolve(&self, name: &str, scope: &str) -> anyhow::Result<SecretString> {
            if name == "tok" && scope == "shell" {
                Ok(SecretString::from("s3cr3t-value".to_string()))
            } else {
                bail!("nope")
            }
        }
        async fn put(&self, _: &str, _: SecretString, _: Vec<String>) -> anyhow::Result<()> {
            Ok(())
        }
        async fn list(&self) -> anyhow::Result<Vec<SecretMeta>> {
            Ok(vec![])
        }
        async fn remove(&self, _: &str) -> anyhow::Result<bool> {
            Ok(false)
        }
        async fn values_for_redaction(&self) -> Vec<SecretString> {
            vec![]
        }
    }

    #[tokio::test]
    async fn runs_with_secret_env_and_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            agent: "t".into(),
            workspace: dir.path().to_path_buf(),
            guard: Arc::new(AllowAll),
            secrets: Arc::new(Vault),
        };
        let sh = Shell::new(Arc::new(Unconfined), ShellOptions::default());

        let out = sh
            .call(
                &ctx,
                json!({"command": "echo $TOK | wc -c; pwd", "env": {"TOK": "secret://tok"}}),
            )
            .await
            .unwrap();
        assert!(out.starts_with("exit: 0"), "{out}");
        assert!(out.contains("13"), "{out}"); // len("s3cr3t-value\n")

        let err = sh
            .call(
                &ctx,
                json!({"command": "echo", "env": {"X": "secret://other"}}),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("nope"));

        let err = sh
            .call(&ctx, json!({"command": "sleep 5", "timeout_secs": 1}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"));
    }
}
