//! `karta eval`: how well do agents work with this model, and did a change help?
//!
//! Every run is a real agent, built the way the service builds it, in a new and
//! temporary Karta home ([`world`]). Checks are code ([`tasks`]). Results can be
//! saved and compared ([`report`]).

mod memory;
mod report;
mod task;
mod tasks;
#[cfg(test)]
mod tests;
mod world;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::bail;
use karta_core::Provider;
use karta_core::config::KartaPaths;
use karta_providers::describe_quota;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::runtime::connect;
use memory::questions::QUESTIONS;
use report::{Report, Run, TaskResult, Verdict, compare};
use task::Task;
use world::{Meter, Setup, play};

/// Runs at the same time.
const AT_ONCE: usize = 4;
/// A run that takes longer is given up.
const LIMIT: Duration = Duration::from_secs(15 * 60);
/// This many failures of the provider in a row, and the rest is not tried.
const GIVE_UP: u32 = 4;

pub struct Options {
    /// Role or model id.
    pub model: String,
    pub runs: usize,
    /// Only tasks with one of these in their name.
    pub only: Vec<String>,
    pub aside: bool,
    pub save: Option<PathBuf>,
    pub against: Option<PathBuf>,
    pub part: Part,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Part {
    /// How agents work.
    Work,
    /// What they learn and remember.
    Memory,
    /// What memory finds, without a model.
    Search,
}

fn chosen(all: impl Iterator<Item = &'static Task>, only: &[String], aside: bool) -> Vec<&'static Task> {
    let named = |t: &Task| only.iter().any(|o| t.name.contains(o.as_str()));
    all.filter(|t| if only.is_empty() { t.aside == aside } else { named(t) }).collect()
}

/// Every task `runs` times. Returns false if it had to stop early.
pub async fn run(paths: KartaPaths, opts: Options) -> anyhow::Result<bool> {
    let (mut config, _, provider) = connect(&paths).await?;
    let model = config.models.resolve(&opts.model);
    config.models.roles.insert("main".into(), model.clone());

    let all: Vec<&'static Task> = match opts.part {
        Part::Work => tasks::all().collect(),
        _ => QUESTIONS.iter().map(|q| &q.task).collect(),
    };
    let mut tasks = chosen(all.iter().copied(), &opts.only, opts.aside);
    if tasks.is_empty() {
        let names: Vec<&str> = all.iter().map(|t| t.name).collect();
        bail!("no such task. There are:\n- {}", names.join("\n- "));
    }
    if opts.part == Part::Search {
        let setup = Setup { config, provider, life: None };
        return memory::search::show(&setup, &tasks).await;
    }
    let before = opts.against.as_deref().map(Report::load).transpose()?;
    let remembers = opts.part == Part::Memory;
    let used = |role: &str| if remembers { config.models.resolve(role) } else { String::new() };
    let mut report = Report {
        embedding: used("embedding"),
        background: String::new(),
        learning: Vec::new(),
        karta: env!("CARGO_PKG_VERSION").into(),
        provider: config.provider.kind.clone(),
        model: model.clone(),
        small_model: config.models.resolve("small"),
        at: chrono::Local::now().to_rfc3339(),
        finished: true,
        tasks: Vec::new(),
    };
    // Whatever can go wrong with the files, before anything is spent.
    if let Some(b) = &before {
        // Which model learns is only known once it was asked.
        report.background = if remembers { b.background.clone() } else { String::new() };
        report.same_model(b)?;
        if !tasks.iter().any(|t| b.tasks.iter().any(|o| o.name == t.name && o.fingerprint == fingerprint(t)))
        {
            bail!(
                "the saved results have none of these tasks as they are now, so there is nothing to compare"
            );
        }
    }
    if let Some(path) = &opts.save {
        if path.exists() {
            bail!("{} exists; choose another name", path.display());
        }
        if path.parent().is_some_and(|p| !p.as_os_str().is_empty() && !p.is_dir()) {
            bail!("the folder of {} doesn't exist", path.display());
        }
    }
    if remembers {
        let (learner, note) = memory::learner(&config.models, provider.clone()).await?;
        note.iter().for_each(|n| println!("⚠️ {n}\n"));
        report.background = learner.clone();
        config.models.roles.insert("background".into(), learner);
        if let Some(b) = &before {
            report.same_model(b)?;
        }
    }
    let setup = Setup { config: config.clone(), provider: provider.clone(), life: None };

    if !world::has_sandbox()? {
        let skipped: Vec<&str> = tasks.iter().filter(|t| t.commands).map(|t| t.name).collect();
        if !skipped.is_empty() {
            println!("Skipped, because commands need a sandbox and there is none here:");
            skipped.iter().for_each(|n| println!("- {n}"));
            println!();
        }
        tasks.retain(|t| !t.commands);
        if tasks.is_empty() {
            return Ok(true);
        }
    }
    if opts.only.is_empty() && !opts.aside {
        let n = all.iter().filter(|t| t.aside).count();
        println!("{n} more are set aside, so nobody fits the prompts to them (--set-aside runs them).\n");
    }
    let expected: u32 = tasks.iter().map(|t| t.requests).sum::<u32>() * opts.runs as u32;
    println!("{model}: {} tasks, {} times each, about {expected} model requests.", tasks.len(), opts.runs);
    if remembers {
        println!(
            "Before that, {} times six months are learned: about {} background requests to {}.",
            opts.runs,
            opts.runs * memory::NIGHTS,
            report.background
        );
        println!(
            "If it stops answering, {} helps out, which your plan may count: up to {} requests each time.",
            config.models.background()[1],
            memory::HELP
        );
    }
    match provider.quotas().await.ok().as_ref().and_then(describe_quota) {
        Some(q) => println!("Your agents share this plan: {q}.\n"),
        None => println!("This provider doesn't say what is left of a plan.\n"),
    }

    let quotas = provider.clone();
    let started = Instant::now();
    let homes = tempfile::Builder::new().prefix("karta-").tempdir()?;
    let mut setups = vec![setup.clone(); opts.runs];
    if remembers {
        memory::embeddings_work(&setup).await?;
        let lives = memory::live_all(&setup, provider.clone(), opts.runs, homes.path()).await?;
        setups = Vec::new();
        for life in lives {
            if life.db.is_some() {
                setups.push(Setup { life: life.db, ..setup.clone() });
            }
            report.learning.push(life.learned);
        }
        println!();
    }
    let lived = setups.len();
    let done = run_all(&tasks, setups, provider).await?;
    report.finished = done.finished && lived == opts.runs;
    report.tasks = done.tasks;

    println!("\n{}Took {} minutes.", report.show(), started.elapsed().as_secs().div_ceil(60));
    // Plans may count requests in their own way.
    if let Some(q) = quotas.quotas().await.ok().as_ref().and_then(describe_quota) {
        println!("Your plan now: {q}.");
    }
    if let Some(why) = &done.stopped {
        println!("\nStopped early: {why}\nWhat did run is counted above.");
    }
    if lived < opts.runs {
        println!("\nOf {} times six months, {lived} could be learned. The others don't count.", opts.runs);
    }
    if let Some(path) = &opts.save {
        report.save(path)?;
        println!("Saved to {}.", path.display());
    }
    if let Some(before) = &before {
        if !before.finished {
            println!("The saved eval had stopped early.");
        }
        println!("\n{}", compare(before, &report)?.show());
    }
    Ok(report.finished)
}

struct Done {
    tasks: Vec<TaskResult>,
    finished: bool,
    stopped: Option<String>,
}

/// More of the same won't help: no key, no plan, no such model.
fn hopeless(error: &str) -> bool {
    [401, 402, 403, 404, 429].iter().any(|code| error.contains(&format!("returned {code}")))
}

/// Changes with all that makes a task what it is.
fn fingerprint(task: &Task) -> String {
    memory::fingerprint(task).unwrap_or_else(|| task.fingerprint())
}

/// Every task once in each setup.
async fn run_all(
    tasks: &[&'static Task],
    setups: Vec<Setup>,
    chat: Arc<dyn Provider>,
) -> anyhow::Result<Done> {
    let slots = Arc::new(Semaphore::new(AT_ONCE));
    let (stop, in_a_row) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicU32::new(0)));
    let mut all = JoinSet::new();
    // All tasks once, then all again: stopping early leaves something of each.
    let total = tasks.len() * setups.len();
    for setup in setups {
        for (i, task) in tasks.iter().copied().enumerate() {
            let (slots, setup, chat) = (slots.clone(), setup.clone(), chat.clone());
            let (stop, in_a_row) = (stop.clone(), in_a_row.clone());
            all.spawn(async move {
                let _slot = slots.acquire_owned().await.expect("never closed");
                if stop.load(Ordering::SeqCst) {
                    return None;
                }
                let run = run_once(task, &setup, chat).await;
                match &run.verdict {
                    Verdict::Invalid(why) => {
                        let n = in_a_row.fetch_add(1, Ordering::SeqCst) + 1;
                        if hopeless(why) || n >= GIVE_UP {
                            stop.store(true, Ordering::SeqCst);
                        }
                    }
                    _ => in_a_row.store(0, Ordering::SeqCst),
                }
                Some((i, run))
            });
        }
    }
    let mut results: Vec<TaskResult> = tasks
        .iter()
        .map(|t| TaskResult {
            name: t.name.into(),
            group: t.group,
            fingerprint: fingerprint(t),
            runs: Vec::new(),
        })
        .collect();
    let (mut n, mut last_error) = (0, None);
    while let Some(r) = all.join_next().await {
        let (i, run) = match r {
            Ok(Some(done)) => done,
            Ok(None) => continue,
            // A mistake in here. The other runs are paid for and still count.
            Err(e) => {
                stop.store(true, Ordering::SeqCst);
                last_error = Some(format!("a run broke off: {e}"));
                continue;
            }
        };
        n += 1;
        let (sign, why) = match &run.verdict {
            Verdict::Passed => ("✅", None),
            Verdict::Failed(why) => ("❌", Some(why)),
            Verdict::Invalid(why) => {
                last_error = Some(why.clone());
                ("⚠️", Some(why))
            }
        };
        println!("[{n}/{total}] {sign} {} ({:.0} s, {} requests)", tasks[i].name, run.secs, run.requests);
        if let Some(why) = why {
            println!("      {}", why.chars().take(300).collect::<String>().replace('\n', " "));
        }
        results[i].runs.push(run);
    }
    results.retain(|t| !t.runs.is_empty());
    let stopped = stop.load(Ordering::SeqCst).then(|| last_error.unwrap_or_default());
    Ok(Done { tasks: results, finished: stopped.is_none(), stopped })
}

async fn run_once(task: &Task, setup: &Setup, chat: Arc<dyn Provider>) -> Run {
    let (meter, started) = (Meter::new(chat), Instant::now());
    let outcome = play(task, setup, meter.clone(), LIMIT).await;
    let count = meter.count();
    let (replies, calls) = match &outcome {
        Ok(o) => (o.replies.clone(), o.calls.iter().map(world::Call::line).collect()),
        Err(_) => Default::default(),
    };
    let verdict = match (outcome, count.errors.first()) {
        // Also if the agent went on: it may have missed a summary.
        (_, Some(e)) => Verdict::Invalid(e.clone()),
        (Err(e), None) => Verdict::Invalid(format!("{e:#}")),
        // The usual tasks are compared with results from before this was noticed.
        (Ok(o), None) if o.missed_embeddings > 0 && setup.life.is_some() => {
            Verdict::Invalid("memory was searched by words only, as its model didn't answer".into())
        }
        (Ok(o), None) => match (task.check.run)(&o) {
            Ok(()) => Verdict::Passed,
            Err(why) => Verdict::Failed(why),
        },
    };
    Run {
        verdict,
        requests: count.requests,
        background_requests: count.background.values().sum(),
        prompt_tokens: count.usage.prompt_tokens,
        completion_tokens: count.usage.completion_tokens,
        secs: started.elapsed().as_secs_f32(),
        replies,
        calls,
    }
}
