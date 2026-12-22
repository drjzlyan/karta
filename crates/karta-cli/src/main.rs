//! `karta`: the always-on agent.

mod runtime;

use std::io::{BufRead, IsTerminal, Write};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use async_trait::async_trait;
use clap::{Parser, Subcommand};
use karta_channels::Owners;
use karta_channels::telegram::{BotCtx, BotExit, TelegramApprover, run_bot};
use karta_core::SecretStore;
use karta_core::config::{KartaConfig, KartaPaths, load_agents};
use karta_core::guard::{Action, ApprovalBroker, ApprovalGuard, Approver};
use karta_core::secret::parse_handle;
use karta_vault::{FileVault, KeySource};
use secrecy::SecretString;
use tracing::{info, warn};

use crate::runtime::Runtime;

#[derive(Parser)]
#[command(name = "karta", version, about = "An always-on, self-growing agent")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create ~/.karta, the vault key, the workspace and a first agent.
    Init {
        #[arg(long, default_value = "~/karta-workspace")]
        workspace: String,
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
    Pair,
    /// Check the setup without changing anything.
    Doctor,
}

#[derive(Subcommand)]
enum SecretCmd {
    /// Add or replace a secret (value read from a hidden prompt, or stdin).
    Add {
        name: String,
        /// Tools / servers allowed to use it (repeatable). Defaults by name:
        /// synthetic → provider, telegram/* → telegram, otherwise any.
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
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,teloxide=warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();
    let paths = KartaPaths::discover();
    match cli.cmd {
        Cmd::Init { workspace } => init(&paths, &workspace),
        Cmd::Run => run(paths).await,
        Cmd::Chat { agent } => chat(paths, agent).await,
        Cmd::Secret { cmd } => secret(&paths, cmd).await,
        Cmd::Pair => {
            let code = Owners::new_pairing_code(&paths.state_dir())?;
            println!(
                "Pairing code: {}\nSend `/start {}` to any of your Karta bots within 15 minutes.",
                code.code, code.code
            );
            Ok(())
        }
        Cmd::Doctor => doctor(&paths).await,
    }
}

fn init(paths: &KartaPaths, workspace: &str) -> anyhow::Result<()> {
    std::fs::create_dir_all(&paths.home)?;
    let cfg_path = paths.config_file();
    let cfg = if cfg_path.exists() {
        println!("• config exists: {}", cfg_path.display());
        KartaConfig::load(&cfg_path)?
    } else {
        let cfg = KartaConfig {
            workspace: workspace.to_string(),
            ..Default::default()
        };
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
        let dir = cfg.agents_dir().join("main");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("agent.toml"),
            "name = \"main\"\nrole = \"personal assistant\"\nlead = true\nmodel = \"main\"\ntools = [\"*\"]\ntelegram_bot = \"secret://telegram/main\"\n",
        )?;
        std::fs::write(
            dir.join("SOUL.md"),
            "You are a calm, capable personal agent. You prefer doing over describing, verify your work, \
             and keep your owner informed with short, concrete updates.\n",
        )?;
        println!("• created agent `main` in {}", dir.display());
    }
    println!(
        "\nNext:\n  karta secret add synthetic          # your synthetic.new API key\n  \
         karta secret add telegram/main      # bot token from @BotFather\n  \
         karta pair && karta run\n\n(Phase 2 replaces these steps with `karta onboard`.)"
    );
    Ok(())
}

fn describe_key(src: &KeySource) -> String {
    match src {
        KeySource::SystemdCredential(p) => format!("systemd credential ({})", p.display()),
        KeySource::File(p) => format!(
            "file {} (dev mode; use systemd-creds in production)",
            p.display()
        ),
    }
}

fn default_scopes(name: &str) -> Vec<String> {
    if name == "synthetic" {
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
            let scopes = if scopes.is_empty() {
                default_scopes(&name)
            } else {
                scopes
            };
            vault
                .put(&name, SecretString::from(value), scopes.clone())
                .await?;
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

async fn run(paths: KartaPaths) -> anyhow::Result<()> {
    let rt = Runtime::load(paths).await?;
    let owners = Arc::new(Owners::load(
        rt.paths.state_dir(),
        &rt.config.telegram.owners,
    ));
    if owners.all().await.is_empty() {
        warn!("no owner paired yet: run `karta pair` and send /start <code> to a bot");
    }
    let broker = ApprovalBroker::new();
    let timeout = Duration::from_secs(rt.config.telegram.approval_timeout_secs);
    let mut tasks = tokio::task::JoinSet::new();

    for def in &rt.agents {
        let Some(handle) = def.file.telegram_bot.as_deref() else {
            warn!(agent = %def.file.name, "no telegram_bot configured; skipping");
            continue;
        };
        let name = parse_handle(handle).context("telegram_bot must be a secret:// handle")?;
        let token = match rt.vault.resolve(name, "telegram").await {
            Ok(t) => t,
            Err(e) => {
                warn!(agent = %def.file.name, "{e}; add it with `karta secret add {name}`");
                continue;
            }
        };
        let bot = teloxide::Bot::new(secrecy::ExposeSecret::expose_secret(&token));
        let approver = Arc::new(TelegramApprover {
            bot: bot.clone(),
            owners: owners.clone(),
        });
        let guard = Arc::new(ApprovalGuard::new(broker.clone(), approver, timeout));
        let agent = rt.build_agent(def, guard)?;
        let ctx = BotCtx {
            agent,
            owners: owners.clone(),
            broker: broker.clone(),
        };
        let agent_name = def.file.name.clone();
        tasks.spawn(async move { (agent_name, run_bot(bot, ctx).await) });
    }
    if tasks.is_empty() {
        bail!("no agent has a usable Telegram bot token");
    }
    info!(bots = tasks.len(), "karta is running");

    // Exit non-zero if every bot dies or one stops unexpectedly, so systemd's
    // Restart=always brings the service back. SIGINT/SIGTERM exit cleanly.
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = sigterm.recv() => break,
            joined = tasks.join_next() => match joined {
                None => bail!("all Telegram bots stopped"),
                Some(Ok((name, BotExit::InvalidToken))) => {
                    warn!(agent = %name, "bot disabled until its token is fixed");
                    if tasks.is_empty() {
                        bail!("no Telegram bot could start (all tokens rejected)");
                    }
                }
                Some(Ok((name, BotExit::Stopped))) => bail!("telegram bot for `{name}` stopped unexpectedly"),
                Some(Err(e)) => bail!("a bot task crashed: {e}"),
            },
        }
    }
    info!("shutting down");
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
            format!(
                "\n🔐 {} wants to run {}:\n   {}\nAllow? [y/N] ",
                action.agent, action.tool, action.summary
            ),
        );
        tokio::task::spawn_blocking(move || {
            eprint!("{prompt}");
            let _ = std::io::stderr().flush();
            let mut ans = String::new();
            let _ = std::io::stdin().lock().read_line(&mut ans);
            let yes = matches!(ans.trim(), "y" | "Y" | "yes");
            tokio::runtime::Handle::current().block_on(broker.resolve(&id, yes));
        });
        Ok(())
    }
}

async fn chat(paths: KartaPaths, agent: Option<String>) -> anyhow::Result<()> {
    let rt = Runtime::load(paths).await?;
    let def = rt.find_agent(agent.as_deref())?;
    let broker = ApprovalBroker::new();
    let guard = Arc::new(ApprovalGuard::new(
        broker.clone(),
        Arc::new(TerminalApprover { broker }),
        Duration::from_secs(300),
    ));
    let agent = rt.build_agent(def, guard)?;
    println!(
        "Chatting with {} ({}). Ctrl-D to quit, /reset to clear.",
        agent.spec.name, agent.spec.model
    );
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
            agent.reset("cli").await;
            println!("(cleared)");
            continue;
        }
        match agent.handle("cli", text).await {
            Ok(r) => println!("\n{r}"),
            Err(e) => println!("\n⚠️ {e:#}"),
        }
    }
    Ok(())
}

async fn doctor(paths: &KartaPaths) -> anyhow::Result<()> {
    let mut problems = 0;
    let mut check = |ok: bool, what: &str, fix: &str| {
        if ok {
            println!("✅ {what}");
        } else {
            problems += 1;
            println!("❌ {what}\n   → {fix}");
        }
    };
    let cfg = KartaConfig::load(&paths.config_file());
    check(
        cfg.is_ok(),
        &format!("config at {}", paths.config_file().display()),
        "run `karta init`",
    );
    let Ok(cfg) = cfg else { return Ok(()) };

    let vault = FileVault::open_in(&paths.home, false);
    match &vault {
        Ok((_, src)) => check(true, &format!("vault key: {}", describe_key(src)), ""),
        Err(e) => check(false, &format!("vault: {e}"), "run `karta init`"),
    }
    if let Ok((vault, _)) = &vault {
        let names: Vec<String> = vault.list().await?.into_iter().map(|m| m.name).collect();
        let key = parse_handle(&cfg.provider.api_key).unwrap_or("synthetic");
        check(
            names.iter().any(|n| n == key),
            &format!("provider key secret://{key}"),
            &format!("karta secret add {key}"),
        );
        for a in load_agents(&cfg.agents_dir())? {
            let bot = a
                .file
                .telegram_bot
                .as_deref()
                .and_then(parse_handle)
                .unwrap_or("");
            check(
                !bot.is_empty() && names.iter().any(|n| n == bot),
                &format!("agent `{}` telegram token secret://{bot}", a.file.name),
                &format!(
                    "karta secret add {}",
                    if bot.is_empty() {
                        "telegram/<agent>"
                    } else {
                        bot
                    }
                ),
            );
        }
    }
    let sandbox = karta_tools::detect_sandbox();
    check(
        sandbox.isolated(),
        &format!("shell sandbox: {}", sandbox.name()),
        "install bubblewrap (`sudo apt install bubblewrap`); until then every shell command asks for approval",
    );
    let owners = Owners::load(paths.state_dir(), &cfg.telegram.owners)
        .all()
        .await;
    check(
        !owners.is_empty(),
        &format!("telegram owners: {owners:?}"),
        "run `karta pair`, then send /start <code> to a bot",
    );
    println!(
        "\n{}",
        if problems == 0 {
            "All good.".to_string()
        } else {
            format!("{problems} problem(s) found.")
        }
    );
    Ok(())
}
