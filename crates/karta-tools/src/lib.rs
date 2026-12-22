//! Built-in tools. Every tool confines itself to the agent workspace and asks
//! the guard before doing anything risky.

pub mod fs;
pub mod sandbox;
pub mod shell;

use std::sync::Arc;

use karta_core::ToolRegistry;

pub use sandbox::{Sandbox, detect_sandbox};

/// Register the standard Phase-1 tool set.
pub fn register_builtin(
    reg: &mut ToolRegistry,
    sandbox: Arc<dyn Sandbox>,
    shell_opts: shell::ShellOptions,
) {
    reg.register(Arc::new(fs::ReadFile));
    reg.register(Arc::new(fs::WriteFile));
    reg.register(Arc::new(fs::EditFile));
    reg.register(Arc::new(fs::ListDir));
    reg.register(Arc::new(shell::Shell::new(sandbox, shell_opts)));
}

/// Pull a required string argument out of a JSON object.
pub(crate) fn arg_str<'a>(args: &'a serde_json::Value, key: &str) -> anyhow::Result<&'a str> {
    args.get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("missing string argument `{key}`"))
}
