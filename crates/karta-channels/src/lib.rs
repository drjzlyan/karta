//! Channels. Telegram is the only one in Phase 1: every team member runs its
//! own bot, so you can DM any agent directly.

pub mod owners;
mod paste;
pub mod telegram;
pub mod updates;

pub use owners::Owners;
