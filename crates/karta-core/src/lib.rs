//! Karta core: the pieces every other crate builds on.
//!
//! - [`llm`]: provider-neutral chat types and the [`llm::Provider`] trait.
//! - [`tool`]: the [`tool::Tool`] trait and a registry.
//! - [`guard`]: the approval layer every side effect passes through.
//! - [`secret`]: secret handles (`secret://name`) and redaction.
//! - [`agent`]: the agent loop (model turn → tools → reply).
//! - [`config`]: on-disk configuration (`~/.karta/config.toml`, `agents/*/agent.toml`).

pub mod agent;
pub mod config;
pub mod guard;
pub mod llm;
pub mod secret;
pub mod tool;

pub use agent::{Agent, AgentSpec};
pub use guard::{Decision, Guard, Risk};
pub use llm::{ChatRequest, ChatResponse, Message, Provider, Role, ToolCall, ToolSpec};
pub use secret::{SecretMeta, SecretStore};
pub use tool::{Tool, ToolCtx, ToolRegistry};
