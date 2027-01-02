# Karta

An always-on personal agent, or a team of them, that you talk to on Telegram. It runs on your own Ubuntu machine (macOS isn't supported yet), uses models from [Synthetic](https://synthetic.new), OpenAI or Claude, shows you its work over your tailnet, and gets better over time by remembering and writing its own skills.

## See it

<a href="docs/media/karta-demo.mp4"><img src="docs/media/karta-demo.gif" width="320" alt="A phone chat with Karta: the owner sets a price rule, gets a post written by a second agent, sends an invoice for a reminder, previews a menu page and approves a deletion."></a>

A bakery owner and two agents on Telegram: a standing rule, work handed to a second agent, a reminder from a photographed invoice, a page previewed on the phone, and an approval before anything is deleted. Recorded with Karta on Ubuntu 24.04. The names are made up, waiting time is cut out and the server's address is hidden. [Video](docs/media/karta-demo.mp4).

## Install

On the Ubuntu machine, as your normal user (not root). Any of these:

```sh
# Script: downloads this release and checks its checksum
curl -fsSL https://raw.githubusercontent.com/drjzlyan/karta/main/install.sh | KARTA_VERSION=v0.1.0 sh

# Homebrew
brew install drjzlyan/tap/karta

# From source (Rust 1.89 or newer, build-essential)
cargo install --locked --git https://github.com/drjzlyan/karta karta-cli
```

## Upgrade, reinstall, uninstall

Run the script on a machine that has Karta and it asks what to do. To upgrade, use the command of the newer version. You can also name the action:

```sh
curl -fsSL https://raw.githubusercontent.com/drjzlyan/karta/main/install.sh | KARTA_VERSION=v0.1.0 sh -s -- upgrade
```

Instead of `upgrade`:

| Action | What it does |
|---|---|
| `reinstall` | Puts the program and service back; keeps your agents, keys and memory |
| `reinstall --fresh` | Deletes your data, installs and sets up again |
| `uninstall` | Removes Karta and your data |
| `uninstall --keep-data` | Removes Karta, keeps `~/.karta` |

Whatever deletes data shows it first and asks you to type `delete`. [More](docs/setup.md#uninstall).

## Set up

```sh
karta onboard
```

It asks what a first chat needs: your AI provider and its key, the models, a name and a job for your first agent, its Telegram bot, and whether Karta should run as a service. Then your agent writes to you. The rest can wait; run `karta onboard` again to choose what comes next, such as your phone, Chrome or more agents. [More about setup](docs/setup.md), also how to upgrade and back up.

## Things to try

- "Remind me every Friday at 4 to send my hours."
- "From now on, prices for customers always with VAT." Every agent then sees this rule with every message.
- Send a photo or a document, and ask about it.
- "Build a small web page with our opening hours." You get a private link with a screenshot once Tailscale is set up.
- `/team redesign add someone who writes my newsletter` shows what would change and waits for your yes.
- `/console` opens the settings in your browser, and `/help` lists all commands.

## Safety in short

- Risky actions ask you on Telegram first. What counts as risky is decided by pattern matching, which catches the usual cases, not everything.
- Shell commands run in a sandbox. Without a working one, every command asks first, and one you allow can reach the whole machine.
- Agents ask before they contact a site at an address they made up; only npm's registry works from the start. A site you approve can receive anything an agent sends it.
- Keys are never typed into Telegram, and the model only sees their names.
- It has one owner: only you can give orders.

A model can be fooled by what it reads, and none of this is airtight. Read [what each limit does and where it ends](docs/safety.md).

## More

- [Setup](docs/setup.md): steps, upgrade, setup without questions, folders and backup
- [Everyday use](docs/using.md): teams, groups, long jobs, tools, commands
- [The console](docs/console.md)
- [Memory](docs/memory.md): what Karta learns, your rules, forgetting
- [Providers and models](docs/models.md)
- [Safety, and its limits](docs/safety.md), and [how to report a problem](SECURITY.md)
- [Testing how well agents work](docs/eval.md)

## Development

Contributions are welcome: start with [CONTRIBUTING.md](CONTRIBUTING.md).

On a Mac, run these through [packaging/linux.sh](packaging/linux.sh).

```sh
cargo test --workspace        # KARTA_REQUIRE_SANDBOX=1 KARTA_REQUIRE_BROWSER=1: fail instead of skip
cargo clippy --workspace --all-targets -- -D warnings
```

`crates/karta-cli/tests/e2e.rs` runs the real program, including the whole onboarding wizard, against a fake Telegram, model and Tailscale. The design is in [docs/PLAN.md](docs/PLAN.md). Branch, commit and release rules are in [CONTRIBUTING.md](CONTRIBUTING.md).
