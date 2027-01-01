//! `karta`: the always-on agent.

mod daemon;
mod eval;
mod redesign;
mod runtime;
mod search_model;

use std::io::{BufRead, IsTerminal, Write};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use async_trait::async_trait;
use clap::{Parser, Subcommand};
use karta_channels::Owners;
use karta_core::SecretStore;
use karta_core::config::{KartaConfig, KartaPaths, load_agents};
use karta_core::guard::{Action, Answer, ApprovalBroker, ApprovalGuard, Approver};
use karta_vault::{FileVault, KeySource};
use secrecy::SecretString;

use crate::runtime::Runtime;

#[derive(Parser)]
#[command(name = "karta", version, about = "An always-on, self-growing agent")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Set everything up: key, models, team, Tailscale, Telegram, service.
    Onboard {
        /// Only these steps: system workspace provider models team telegram service
        /// profile browser tailscale link verify group seal. Without a step, setup goes
        /// on with what is open.
        steps: Vec<String>,
        /// Print system commands instead of running them (answers are still saved).
        #[arg(long)]
        dry_run: bool,
        /// Ask nothing: take the answers from this file (see packaging/onboard.example.toml).
        #[arg(long, value_name = "ANSWERS.toml")]
        non_interactive: Option<std::path::PathBuf>,
        /// The wizard started itself again with sudo.
        #[arg(long, hide = true)]
        go_on: bool,
    },
    /// Without questions: create ~/.karta, the vault key, the workspace and one agent.
    Init {
        /// Where agents, skills, memory and projects go. Default: the Karta folder itself.
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Run every agent's Telegram bot (the always-on service).
    Run,
    /// Talk to an agent in this terminal (approvals are asked here).
    Chat {
        #[arg(long)]
        agent: Option<String>,
    },
    /// Manage secrets in the vault.
    Secret {
        #[command(subcommand)]
        cmd: SecretCmd,
    },
    /// Print a one-time code; send `/start <code>` to a bot to become its owner.
    Pair {
        /// Pair with another Telegram account than now, which then can't use Karta any more.
        #[arg(long)]
        replace: bool,
    },
    /// Check the setup without changing anything.
    Doctor,
    /// Choose the model for each role (same as `onboard models`).
    Models,
    /// Add an agent next to the existing ones.
    AgentNew { name: String },
    /// Print a one-time link to the web console.
    Console {
        /// End every console session instead.
        #[arg(long)]
        sign_out: bool,
    },
    /// Connect to every server in mcp.toml and list what it offers.
    Mcp,
    /// Run the nightly memory consolidation now.
    Sleep,
    /// Test how well agents work, or whether a change made them better.
    ///
    /// Runs real agents through set tasks, in a temporary home: your own agents,
    /// memory, chats and files are not touched, and nothing is sent anywhere but
    /// to your model provider. A full run takes about 550 model requests.
    Eval {
        /// Role or model id
        #[arg(default_value = "main")]
        model: String,
        /// Test what agents learn and remember instead: six months of an invented owner, then questions
        #[arg(long)]
        memory: bool,
        /// Test only what memory finds, without a model
        #[arg(long, conflicts_with_all = ["memory", "quick", "runs", "save", "against"])]
        search: bool,
        /// Each task once, for a first look
        #[arg(long, conflicts_with = "runs")]
        quick: bool,
        /// How often to run each task
        #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u8).range(1..=50))]
        runs: u8,
        /// Only tasks with this in their name (repeatable)
        #[arg(long, value_name = "TEXT", conflicts_with = "set_aside")]
        only: Vec<String>,
        /// The tasks kept back for a final check, instead of the others
        #[arg(long)]
        set_aside: bool,
        /// Write the results to a new file
        #[arg(long, value_name = "FILE")]
        save: Option<std::path::PathBuf>,
        /// Compare with saved results
        #[arg(long, value_name = "FILE")]
        against: Option<std::path::PathBuf>,
    },
    /// Runs a command inside a sandbox without a network (started by Karta).
    #[command(hide = true)]
    SandboxRelay {
        #[arg(long)]
        inbound: Option<u16>,
        #[arg(last = true)]
        argv: Vec<std::ffi::OsString>,
    },
}

#[derive(Subcommand)]
enum SecretCmd {
    /// Add or replace a secret (value read from a hidden prompt, or stdin).
    Add {
        name: String,
        /// Tools / servers allowed to use it (repeatable). Defaults by name:
        /// synthetic, openai, anthropic → provider, telegram/* → telegram, otherwise any.
        #[arg(long = "scope")]
        scopes: Vec<String>,
    },
    /// List secret names and scopes (never values).
    List,
    /// Delete a secret.
    Rm { name: String },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    // Agents in an eval fail on purpose; it reports what matters itself.
    let log = match cli.cmd {
        Cmd::Eval { .. } => "off",
        // Between the questions, log lines only confuse.
        Cmd::Onboard { non_interactive: None, .. } | Cmd::Models => "warn,chromiumoxide=off",
        _ => "info,teloxide=warn,rmcp=warn,chromiumoxide=off",
    };
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| log.into()))
        .with_writer(std::io::stderr)
        .init();
    // First, because there is no Karta home inside the sandbox.
    if let Cmd::SandboxRelay { inbound, argv } = &cli.cmd {
        use karta_net::relay::{IN, Inbound, OUT, run};
        let sockets = std::path::Path::new(karta_tools::sandbox::SOCKETS);
        let inbound = inbound.map(|port| Inbound { socket: sockets.join(IN), port });
        std::process::exit(run(&sockets.join(OUT), inbound, argv).await.unwrap_or_else(|e| {
            // Its own code, so it doesn't look like the command failed.
            eprintln!("karta sandbox: {e:#}");
            125
        }));
    }
    // Debug builds, so that Karta can still be worked on there.
    supported(&cli.cmd, cfg!(all(target_os = "macos", not(debug_assertions))))?;
    let paths = KartaPaths::discover();
    // These run agent tools or MCP servers, which must never happen as root.
    if std::env::var_os("SUDO_UID").is_some()
        && matches!(cli.cmd, Cmd::Run | Cmd::Chat { .. } | Cmd::Mcp | Cmd::Eval { .. })
    {
        bail!("don't run this with sudo: agents would act as root. Use your Telegram bot instead");
    }
    let result = dispatch(paths.clone(), cli.cmd).await;
    karta_onboard::hand_back(&paths);
    if !result? {
        std::process::exit(1);
    }
    Ok(())
}

/// A Mac has nothing that keeps an agent's commands off the rest of the machine,
/// so the program people install doesn't set one up, run it or chat with it there.
fn supported(cmd: &Cmd, mac_release: bool) -> anyhow::Result<()> {
    if mac_release && matches!(cmd, Cmd::Onboard { .. } | Cmd::Init { .. } | Cmd::Run | Cmd::Chat { .. }) {
        bail!("Karta doesn't support macOS yet. It needs Linux; Ubuntu is what we test.");
    }
    Ok(())
}

/// Returns false when the command worked but found problems.
async fn dispatch(paths: KartaPaths, cmd: Cmd) -> anyhow::Result<bool> {
    match cmd {
        Cmd::Init { workspace } => init(&paths, workspace),
        Cmd::Run => {
            if daemon::run(paths).await? {
                // Start over in place: the same process for systemd, and a newly
                // installed binary is picked up.
                use std::os::unix::process::CommandExt;
                let mut args = std::env::args_os();
                let me = args.next().context("no program name")?;
                return Err(std::process::Command::new(me).args(args).exec()).context("restarting");
            }
            Ok(())
        }
        Cmd::Console { sign_out } => {
            if sign_out {
                karta_console::Auth::new(&paths.state_dir()).sign_out_everywhere()?;
                println!("Every console session has ended.");
            } else {
                let cfg = KartaConfig::load(&paths.config_file())?;
                println!(
                    "Open this on a linked device (works once, 10 minutes):\n{}",
                    karta_console::sign_in_link(&paths, &cfg)?
                );
            }
            Ok(())
        }
        Cmd::Onboard { steps, dry_run, non_interactive, go_on } => {
            let steps = steps
                .iter()
                .map(|s| {
                    karta_onboard::Step::parse(s)
                        .with_context(|| format!("unknown step `{s}`; see `karta onboard --help`"))
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            match non_interactive {
                Some(file) => karta_onboard::unattended::run(paths, steps, dry_run, &file).await,
                None => karta_onboard::run(paths, steps, dry_run, go_on).await,
            }
        }
        Cmd::Models => karta_onboard::run(paths, vec![karta_onboard::Step::Models], false, false).await,
        Cmd::AgentNew { name } => {
            karta_onboard::steps::team::add_member(&karta_onboard::Onboard::new(paths, false)?, &name)
        }
        Cmd::Mcp => mcp(paths).await,
        Cmd::Sleep => {
            let rt = Runtime::load(paths).await?;
            let night = daemon::consolidate(&rt).await;
            if let Some(note) = &night.note {
                println!("{note}");
            }
            night.told(&rt);
            let rules = rt.memory.untold_rules()?.len();
            if rules > 0 {
                println!(
                    "There are new rules. Karta tells you about them on Telegram, and the console lists them."
                );
            }
            if !rt.memory.rule_questions()?.is_empty() {
                println!(
                    "Something may have changed one of your rules. Karta asks you about it on Telegram."
                );
            }
            rt.chat.notes().iter().for_each(|n| println!("{n}"));
            Ok(())
        }
        Cmd::Eval { model, memory, search, quick, runs, only, set_aside, save, against } => {
            let runs = if quick { 1 } else { runs.into() };
            let part = match (memory, search) {
                (true, _) => eval::Part::Memory,
                (_, true) => eval::Part::Search,
                _ => eval::Part::Work,
            };
            return eval::run(
                paths,
                eval::Options { model, runs, only, aside: set_aside, save, against, part },
            )
            .await;
        }
        Cmd::Chat { agent } => chat(paths, agent).await,
        Cmd::Secret { cmd } => secret(&paths, cmd).await,
        Cmd::Pair { replace } => {
            let fixed = match KartaConfig::load(&paths.config_file()) {
                Ok(cfg) => cfg.telegram.owners,
                Err(_) => vec![],
            };
            if !fixed.is_empty() {
                bail!(
                    "the owner is set in {}: change the id in `owners` under [telegram] and restart Karta",
                    paths.config_file().display()
                );
            }
            if !replace && let Some(id) = Owners::load(paths.state_dir(), &[]).all().await.first() {
                bail!(
                    "Karta is already paired with the Telegram account {id}, and it has one owner. To use another \
                     account instead, run `karta pair --replace`"
                );
            }
            let code = Owners::new_pairing_code(&paths.state_dir(), replace)?;
            println!(
                "Pairing code: {}\nSend `/start {}` to any of your Karta bots within 15 minutes.",
                code.code, code.code
            );
            Ok(())
        }
        Cmd::SandboxRelay { .. } => unreachable!("handled in main"),
        Cmd::Doctor => {
            let fails = karta_onboard::doctor::run(&paths).await;
            return Ok(fails == 0);
        }
    }?;
    Ok(true)
}

fn init(paths: &KartaPaths, workspace: Option<String>) -> anyhow::Result<()> {
    std::fs::create_dir_all(&paths.home)?;
    let cfg_path = paths.config_file();
    let cfg = if cfg_path.exists() {
        println!("• config exists: {}", cfg_path.display());
        KartaConfig::load(&cfg_path)?
    } else {
        if workspace.is_none() {
            karta_onboard::steps::workspace::say_if_old(&karta_onboard::Onboard::new(paths.clone(), false)?);
        }
        let mut cfg = KartaConfig::new(&paths.home);
        cfg.workspace = workspace.unwrap_or(cfg.workspace);
        cfg.save(&cfg_path)?;
        println!("• wrote {}", cfg_path.display());
        cfg
    };
    let (_, src) = FileVault::open_in(&paths.home, true)?;
    println!("• vault key: {}", describe_key(&src));

    let ws = cfg.workspace_dir();
    for d in ["agents", "projects", "skills", "memory"] {
        std::fs::create_dir_all(ws.join(d))?;
    }
    println!("• workspace: {}", ws.display());

    if load_agents(&cfg.agents_dir())?.is_empty() {
        use karta_onboard::team::{only_member, write_member};
        write_member(&only_member("main", "personal assistant"), &ws)?;
        println!("• created agent `main` in {}", cfg.agents_dir().join("main").display());
    }
    println!(
        "\nNext:\n  karta secret add synthetic          # your synthetic.new API key\n  \
         karta onboard models                # choose the models\n  \
         karta secret add telegram/main      # bot token from @BotFather\n  \
         karta pair && karta run"
    );
    Ok(())
}

fn describe_key(src: &KeySource) -> String {
    match src {
        KeySource::SystemdCredential(p) => format!("systemd credential ({})", p.display()),
        KeySource::SealedFile(p) => format!("sealed with systemd-creds ({})", p.display()),
        KeySource::File(p) => format!("file {} (dev mode; use systemd-creds in production)", p.display()),
    }
}

fn default_scopes(name: &str) -> Vec<String> {
    if name == "openai-compatible" || karta_providers::CHOICES.iter().any(|c| c.key == name) {
        vec!["provider".into()]
    } else if name.starts_with("telegram/") {
        vec!["telegram".into()]
    } else {
        vec!["*".into()]
    }
}

async fn secret(paths: &KartaPaths, cmd: SecretCmd) -> anyhow::Result<()> {
    let (vault, _) = FileVault::open_in(&paths.home, false)?;
    match cmd {
        SecretCmd::Add { name, scopes } => {
            let value = if std::io::stdin().is_terminal() {
                rpassword::prompt_password(format!("Value for secret://{name} (hidden): "))?
            } else {
                let mut line = String::new();
                std::io::stdin().lock().read_line(&mut line)?;
                line
            };
            let value = value.trim().to_string();
            if value.is_empty() {
                bail!("empty value, nothing saved");
            }
            let scopes = if scopes.is_empty() { default_scopes(&name) } else { scopes };
            vault.put(&name, SecretString::from(value), scopes.clone()).await?;
            println!("saved secret://{name} (scopes: {})", scopes.join(", "));
        }
        SecretCmd::List => {
            let list = vault.list().await?;
            if list.is_empty() {
                println!("(vault is empty)");
            }
            for m in list {
                println!(
                    "secret://{:<28} scopes: {:<20} created: {}  last used: {}",
                    m.name,
                    m.scopes.join(","),
                    m.created_at,
                    m.last_used_at.as_deref().unwrap_or("never")
                );
            }
        }
        SecretCmd::Rm { name } => {
            if vault.remove(&name).await? {
                println!("removed secret://{name}");
            } else {
                println!("secret://{name} not found");
            }
        }
    }
    Ok(())
}

fn terminal_guard() -> Arc<ApprovalGuard> {
    let broker = ApprovalBroker::new();
    let approver = Arc::new(TerminalApprover { broker: broker.clone() });
    Arc::new(ApprovalGuard::new(broker, approver, Duration::from_secs(300)))
}

async fn mcp(paths: KartaPaths) -> anyhow::Result<()> {
    let rt = Runtime::load(paths).await?;
    rt.ask_about_servers(terminal_guard());
    let results = rt.mcp.warm_up().await;
    if results.is_empty() {
        println!(
            "No MCP servers yet. Add them to {}, for example:\n",
            rt.config.workspace_dir().join("mcp.toml").display()
        );
        println!("[servers.docs]\nurl = \"https://example.com/mcp\"\nauth = \"secret://docs\"   # optional");
    }
    for (name, r) in results {
        match r {
            Ok(n) => println!("✅ {name}: {n} tools"),
            Err(e) => println!("❌ {name}: {e:#}"),
        }
    }
    Ok(())
}

/// Asks for approval on the terminal (used by `karta chat`).
struct TerminalApprover {
    broker: ApprovalBroker,
}

#[async_trait]
impl Approver for TerminalApprover {
    async fn request(&self, id: &str, action: &Action) -> anyhow::Result<()> {
        let (broker, id, prompt) = (
            self.broker.clone(),
            id.to_string(),
            if action.offer_always {
                format!(
                    "\n🌐 {} wants to {}\nAllow? [y = once, a = always, N] ",
                    action.agent, action.summary
                )
            } else {
                format!(
                    "\n🔐 {} wants to run {}:\n   {}\nAllow? [y/N] ",
                    action.agent, action.tool, action.summary
                )
            },
        );
        tokio::task::spawn_blocking(move || {
            eprint!("{prompt}");
            let _ = std::io::stderr().flush();
            let mut ans = String::new();
            let _ = std::io::stdin().lock().read_line(&mut ans);
            let yes = match ans.trim() {
                "y" | "Y" | "yes" => Answer::Once,
                "a" | "A" | "always" => Answer::Always,
                _ => Answer::No,
            };
            tokio::runtime::Handle::current().block_on(broker.resolve(&id, yes));
        });
        Ok(())
    }
}

async fn chat(paths: KartaPaths, agent: Option<String>) -> anyhow::Result<()> {
    let rt = Runtime::load(paths).await?;
    let def = rt.find_agent(agent.as_deref())?;
    let guard = terminal_guard();
    rt.ask_about_servers(guard.clone());
    // Build the whole team so `delegate` works; talk to the chosen one.
    for other in rt.agents.iter().filter(|a| a.file.name != def.file.name) {
        rt.build_agent(other, guard.clone(), Arc::new(karta_core::notify::StderrNotifier))?;
    }
    let agent = rt.build_agent(def, guard, Arc::new(karta_core::notify::StderrNotifier))?;
    let origin = karta_core::Origin::new("cli", agent.spec.name.clone(), "local");
    // Serve previews locally too, so links printed here work on this machine.
    let gw = rt.gateway.clone();
    tokio::spawn(async move {
        if let Err(e) = karta_gateway::serve(gw).await {
            eprintln!(
                "(no gateway here: {e:#}. If the karta service is running, use Telegram for previews and keys.)"
            );
        }
    });
    let mcp = rt.mcp.clone();
    tokio::spawn(async move { mcp.warm_up().await });
    println!("Chatting with {} ({}). Ctrl-D to quit, /reset to clear.", agent.spec.name, agent.spec.model);
    loop {
        print!("\n> ");
        std::io::stdout().flush()?;
        let line = tokio::task::spawn_blocking(|| {
            let mut s = String::new();
            std::io::stdin().lock().read_line(&mut s).map(|n| (n, s))
        })
        .await??;
        if line.0 == 0 {
            break;
        }
        let text = line.1.trim();
        if text.is_empty() {
            continue;
        }
        if text == "/reset" {
            agent.reset(&origin).await;
            println!("(cleared)");
            continue;
        }
        agent.owner_typed(&origin, text);
        match agent.handle(&origin, karta_core::Incoming::typed(text)).await {
            Ok(r) => println!("\n{r}"),
            Err(e) => println!("\n⚠️ {e:#}"),
        }
        rt.chat.notes().iter().for_each(|n| println!("\n{n}"));
    }
    rt.gateway.previews.stop_all().await;
    rt.browsers.close_all().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mac_release_build_does_not_start() {
        let parse = |line: &str| Cli::try_parse_from(line.split(' ')).unwrap().cmd;
        for line in ["karta onboard", "karta init", "karta run", "karta chat"] {
            let refused = supported(&parse(line), true).unwrap_err().to_string();
            assert_eq!(refused, "Karta doesn't support macOS yet. It needs Linux; Ubuntu is what we test.");
            assert!(supported(&parse(line), false).is_ok(), "{line}");
        }
        assert!(supported(&parse("karta doctor"), true).is_ok());
    }
}
