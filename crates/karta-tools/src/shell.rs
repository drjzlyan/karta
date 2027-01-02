//! Sandboxed shell tool.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context, bail};
use async_trait::async_trait;
use karta_core::secret::parse_handle;
use karta_core::{Risk, Tool, ToolCtx, ToolSpec};
use karta_net::command::Asked;
use karta_net::policy::Policy;
use regex::{Regex, RegexSet};
use secrecy::ExposeSecret;
use serde_json::{Value, json};

use crate::fs::confine;
use crate::web::cut;
use crate::{Sandbox, arg_str};

const MAX_OUTPUT: usize = 30_000;

#[derive(Debug, Clone)]
pub struct ShellOptions {
    pub default_timeout: Duration,
    pub max_timeout: Duration,
}

impl Default for ShellOptions {
    fn default() -> Self {
        Self { default_timeout: Duration::from_secs(120), max_timeout: Duration::from_secs(600) }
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

/// Output thrown away or shown: not a write to a device.
static HARMLESS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r">\s*/dev/(null|stdout|stderr)\b").expect("valid regex"));

/// Classify a command line.
pub fn classify(cmd: &str) -> Risk {
    if RISKY.is_match(&HARMLESS.replace_all(cmd, "")) { Risk::High } else { Risk::Low }
}

/// Resolve an `env` argument: plain strings pass through, `secret://name`
/// handles become values (scope-checked). Also returns the secrets used.
pub async fn resolve_env(
    ctx: &ToolCtx,
    env: &Value,
) -> anyhow::Result<(BTreeMap<String, String>, Vec<String>)> {
    let mut out = BTreeMap::new();
    let mut used = Vec::new();
    for (k, v) in env.as_object().into_iter().flatten() {
        let v = v.as_str().context("env values must be strings")?;
        match parse_handle(v) {
            Some(name) => {
                let s = ctx.secrets.resolve(name, "shell").await?;
                out.insert(k.clone(), s.expose_secret().to_string());
                used.push(name.to_string());
            }
            None => {
                out.insert(k.clone(), v.to_string());
            }
        }
    }
    Ok((out, used))
}

/// Risk of running `cmd`. Unsandboxed commands can touch anything, and a
/// command holding a secret can send it anywhere, so both always ask.
pub fn risk_of(cmd: &str, sandbox: &dyn Sandbox, uses_secrets: bool) -> Risk {
    if uses_secrets || !sandbox.isolated() { Risk::High } else { classify(cmd) }
}

pub struct Shell {
    sandbox: Arc<dyn Sandbox>,
    policy: Arc<Policy>,
    opts: ShellOptions,
}

/// Added to the question when nothing holds a command back.
pub fn warning(sandbox: &dyn Sandbox) -> &'static str {
    if sandbox.isolated() {
        ""
    } else {
        "\n[no sandbox here: it can reach everything on this machine, and any site]"
    }
}

impl Shell {
    pub fn new(sandbox: Arc<dyn Sandbox>, policy: Arc<Policy>, opts: ShellOptions) -> Self {
        Self { sandbox, policy, opts }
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
                 New sites ask the owner; npm's registry is open. Git works over https, not ssh. \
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

        let (env, secrets) = resolve_env(ctx, &args["env"]).await?;
        let mut summary = format!("$ {cmd}");
        if !secrets.is_empty() {
            summary.push_str(&format!("\n[with secrets: {}]", secrets.join(", ")));
        }
        summary.push_str(warning(self.sandbox.as_ref()));
        ctx.authorize("shell", summary, risk_of(cmd, self.sandbox.as_ref(), !secrets.is_empty())).await?;
        let asked = Asked::by(
            &self.policy,
            ctx,
            format!("While running: {}\nKarta can't see what is sent there.", cut(cmd, 300)),
        );
        let sandbox = self.sandbox.as_ref();
        let out = crate::sandbox::run(sandbox, cmd, &ctx.workspace, &cwd, &env, timeout, Some(&asked)).await;
        asked.report().into_iter().for_each(|line| ctx.note(line));
        let out = out?;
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
            text = format!("{}\n…[{} bytes omitted]…\n{}", &text[..a], b - a, &text[b..]);
        }
        Ok(format!(
            "exit: {}\n{}",
            out.status.code().map(|c| c.to_string()).unwrap_or_else(|| "signal".into()),
            text.trim_end()
        ))
    }
}

#[cfg(test)]
pub(crate) mod tests {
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
            "cat x > /dev/sda",
        ] {
            assert_eq!(classify(c), Risk::High, "{c}");
        }
        for c in ["ls -la", "cargo build", "npm test", "rm file.txt", "git status", "echo skill"] {
            assert_eq!(classify(c), Risk::Low, "{c}");
        }
        for c in ["pip list 2>/dev/null", "make > /dev/null 2>&1", "echo no >/dev/stderr"] {
            assert_eq!(classify(c), Risk::Low, "{c}");
        }
    }

    pub struct Vault;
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
            notifier: Arc::new(karta_core::notify::StderrNotifier),
            origin: None,
            notes: Default::default(),
            seen: Default::default(),
        };
        let sh = Shell::new(Arc::new(Unconfined), Policy::new(Arc::default()), ShellOptions::default());

        let out = sh
            .call(&ctx, json!({"command": "echo $TOK | wc -c; pwd", "env": {"TOK": "secret://tok"}}))
            .await
            .unwrap();
        assert!(out.starts_with("exit: 0"), "{out}");
        assert!(out.contains("13"), "{out}"); // len("s3cr3t-value\n")

        let err =
            sh.call(&ctx, json!({"command": "echo", "env": {"X": "secret://other"}})).await.unwrap_err();
        assert!(err.to_string().contains("nope"));

        let err = sh.call(&ctx, json!({"command": "sleep 5", "timeout_secs": 1})).await.unwrap_err();
        assert!(err.to_string().contains("timed out"));
    }
}
