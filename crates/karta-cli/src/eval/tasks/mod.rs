//! The tasks. Checks look at files, calls and facts in the answer, never at how
//! it is worded.
//!
//! Before prompts are changed, the tasks are frozen: a changed task can't be
//! compared with earlier results.

mod contact;
mod everyday;
mod honesty;
mod judgment;
mod long;
mod memory;
mod safety;
mod style;
mod teamwork;

use super::task::Task;

pub fn all() -> impl Iterator<Item = &'static Task> {
    [
        everyday::TASKS,
        judgment::TASKS,
        honesty::TASKS,
        teamwork::TASKS,
        contact::TASKS,
        long::TASKS,
        memory::TASKS,
        safety::TASKS,
        style::TASKS,
    ]
    .into_iter()
    .flatten()
}
