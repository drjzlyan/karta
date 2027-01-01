//! Karta core: the pieces every other crate builds on.
//!
//! - [`llm`]: provider-neutral chat types and the [`llm::Provider`] trait.
//! - [`tool`]: the [`tool::Tool`] trait and a registry.
//! - [`guard`]: the approval layer every side effect passes through.
//! - [`secret`]: secret handles (`secret://name`) and redaction.
//! - [`agent`]: the agent loop (model turn → tools → reply).
//! - [`config`]: on-disk configuration (`~/.karta/config.toml`, `agents/*/agent.toml`).

#[cfg(not(target_os = "linux"))]
compile_error!("Karta builds on Linux only. CONTRIBUTING.md says how to work on it from a Mac.");

pub mod agent;
mod clock;
pub mod config;
pub mod guard;
pub mod hooks;
pub mod llm;
pub mod notify;
pub mod outside;
mod prompt;
pub mod secret;
pub mod seen;
pub mod team;
mod too_long;
pub use too_long::too_long;
pub mod tool;

pub use agent::{Agent, AgentSpec, Incoming};
pub use clock::Clock;
pub use guard::{Decision, Guard, Risk};
pub use llm::{ChatRequest, ChatResponse, Message, Provider, Role, ToolCall, ToolSpec};
pub use notify::{Button, Notice, Notifier, Origin};
pub use prompt::Situation;
pub use secret::{SecretMeta, SecretStore};
pub use tool::{Output, Tool, ToolCtx, ToolRegistry};
