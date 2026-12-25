//! Built-in tools. Every tool confines itself to the agent workspace and asks
//! the guard before doing anything risky.

pub mod fs;
pub mod sandbox;
#[cfg(target_os = "linux")]
pub mod seccomp;
pub mod shell;
pub mod web;

use std::sync::Arc;

use karta_core::ToolRegistry;
use karta_core::llm::WebSearch;

pub use sandbox::{Sandbox, detect_sandbox, find_browser};

/// Register files, shell, web and messaging tools.
pub fn register_builtin(
    reg: &mut ToolRegistry,
    sandbox: Arc<dyn Sandbox>,
    search: Arc<dyn WebSearch>,
    vision: Arc<web::Vision>,
    policy: Arc<karta_net::policy::Policy>,
) {
    reg.register(Arc::new(fs::ReadFile));
    reg.register(Arc::new(fs::WriteFile));
    reg.register(Arc::new(fs::EditFile));
    reg.register(Arc::new(fs::ListDir));
    reg.register(Arc::new(shell::Shell::new(sandbox, policy.clone(), shell::ShellOptions::default())));
    reg.register(Arc::new(web::WebFetch::new(policy)));
    reg.register(Arc::new(web::WebSearchTool { backend: search }));
    reg.register(Arc::new(web::LookAtImage { vision }));
    reg.register(Arc::new(web::SendMessage));
}

/// Pull a required string argument out of a JSON object.
pub fn arg_str<'a>(args: &'a serde_json::Value, key: &str) -> anyhow::Result<&'a str> {
    args.get(key).and_then(|v| v.as_str()).ok_or_else(|| anyhow::anyhow!("missing string argument `{key}`"))
}

#[cfg(test)]
pub(crate) fn test_ctx(workspace: std::path::PathBuf) -> karta_core::ToolCtx {
    karta_core::ToolCtx {
        agent: "t".into(),
        workspace,
        guard: Arc::new(karta_core::guard::AllowAll),
        secrets: Arc::new(shell::tests::Vault),
        notifier: Arc::new(karta_core::notify::StderrNotifier),
        origin: None,
        notes: Default::default(),
        seen: Default::default(),
    }
}
