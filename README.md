# Karta

An always-on personal agent, or a team of them, that you talk to on Telegram. It runs on your own Ubuntu machine, uses models from [Synthetic](https://synthetic.new), OpenAI or Claude, shows you its work over your tailnet, and gets better over time by remembering and writing its own skills.

## Install

On the Ubuntu machine, as your normal user (not root). Either of these:

```sh
# Script: downloads this release and checks its checksum
curl -fsSL https://raw.githubusercontent.com/drjzlyan/karta/main/install.sh | KARTA_VERSION=v0.1.0-rc.9 sh

# From source (Rust 1.89 or newer, build-essential)
cargo install --locked --git https://github.com/drjzlyan/karta karta-cli
```

Karta has only test releases so far. Homebrew comes with the first full release.

Then:

```sh
karta onboard
```

To upgrade a machine where Karta runs as a service, install again as above, then replace the program the service uses:

```sh
sudo install -m 755 ~/.local/bin/karta /usr/local/bin/karta
sudo systemctl restart karta
```

If you installed from source, the program is `~/.cargo/bin/karta` instead. Your agents, keys and memory stay as they are.

`onboard` first asks only what a chat needs: your AI provider and its key, the models, a name and a job for your first agent, its Telegram bot, and whether Karta should run as a service. Then your agent writes to you.

The rest can wait: a few words about you, Chrome for screenshots, Tailscale and your phone, more agents with their own bots, a group with all of them, and sealing the vault key. `karta onboard` lists what is still open and lets you choose, or goes on where you stopped halfway. What you don't want moves to the end of the list. After a new setup, Karta reminds you up to three times in the first month if your phone isn't linked, the sandbox doesn't work or the vault key isn't sealed. Repeat a single step with `karta onboard <step>`:

`system` `workspace` `provider` `models` `team` `telegram` `service` `profile` `browser` `tailscale` `link` `verify` `group` `seal`

`seal` lets only the service and root open your keys. It comes last because steps that need your keys ask for sudo afterwards. If Karta is running, setup asks for a restart only when something has changed.

`--dry-run` prints system commands instead of running them. Your answers are still saved.

## Everyday use

Message any bot. `/help` lists the commands: `/status /stop /reset /model /previews /secrets /skills /schedule /team /agent /console /setup`. Photos and documents you send land in `projects/inbox/`.

Change the team by asking: `/team redesign add someone who writes my newsletter` shows what would change and waits for your yes. `karta onboard team` does the same in the terminal. `/agent new scout looks things up` adds one directly, and `/team` gives it a bot: tap the button, confirm the name, and the lead sets it up. Only bots that you create yourself count. You can also paste a token from @BotFather on the private key page.

To set up a machine without questions, copy [packaging/onboard.example.toml](packaging/onboard.example.toml), fill it in and run `karta onboard --non-interactive onboard.toml`. Keys come from environment variables or files, never from this file. Karta first lists everything that is missing, and changes the machine only with `system_changes = true`. At the end it tells you what only you can do, like pressing Start on each bot.

Only the lead's bot is made in @BotFather; the lead then creates the others for you. Telegram usually lets one person create about five bots a day. An agent doesn't need its own: without one it works through the lead, and its questions and messages come from the lead's bot. `karta onboard telegram` adds its bot when you have one.

With more than one agent, `karta onboard group` helps you put them all in one Telegram group. The lead answers there, unless you mention another bot (`@scout_bot look this up`) or reply to one. Only you can give orders, but everyone in the group can read the answers, and approvals still come to your private chat. When the lead hands work to a teammate, you see the task and the answer in the group. Handoffs from your private chats stay out of it; `show_private_handoffs = true` under `[telegram]` in `~/.karta/config.toml` shows them too.

**Long jobs.** An agent works in steps: one step is one answer from the model, often with a tool call. A new agent gets 40 steps for each message. Shortly before they run out it is told to finish up, and if the job isn't done it tells you how far it got. Write "continue" and it goes on. For bigger jobs, raise the number for that agent in the console, or set `max_steps` in its `agent.toml` (up to 200 in the console, 24 if the line is missing). More steps can use more of your plan.

On the machine:

| Command | What it does |
|---|---|
| `karta console` | Prints a one-time link to the web console (`--sign-out` ends all sessions) |
| `karta doctor` | Checks the setup, changes nothing |
| `karta chat` | Talk to an agent in the terminal (only while the vault key is not sealed) |
| `karta secret add/list/rm` | Manage keys (use `sudo` once the vault key is sealed) |
| `karta models` | Choose models |
| `karta pair --replace` | Move Karta to another Telegram account of yours. It has one owner, so the old account stops working |
| `karta agent-new <name>` | Add an agent |
| `karta mcp` | Test the servers in `mcp.toml` |
| `karta eval [model]` | Test how well agents work with a model, or whether a change helped (`--save`, `--against`). About 550 model requests; `--quick` takes a third |
| `karta eval --memory` | Test what agents learn and remember: six months of an invented owner, then questions. About 330 model requests, and about 750 for the learning |
| `karta eval --search` | Test only what memory finds. No model requests |
| `karta sleep` | Run the nightly memory work now |

## The console

Send `/console` to a bot and open the link it answers with. It works once, for ten minutes, on a device whose Tailscale login you linked; after that the browser stays signed in for a week. It is made for phones and works on a computer too.

There you can see and change agents (character, model, tools, skills, checklist, bot token), skills and their files, MCP servers, what the team remembers, the schedule, keys, models and other settings, or `config.toml` itself. You can also read the log of approvals and messages, and run the health checks.

- It edits the same files listed below, so your editor works just as well. If an agent changed a text while you had it open, saving is refused instead of overwriting it.
- Changes to `config.toml` and `agent.toml` need a restart; the console offers one. Everything else applies from the next message.
- A long chat goes on after a restart: Karta saves the summary of its older part. What commands and web pages answered since then is read again if needed.
- Keys can be replaced but never shown. You get a Telegram message about every sign-in.

## What it can do

- **Files and shell** in `projects/`, inside a bubblewrap sandbox.
- **Previews**: dev servers, diffs and files, as a private link with a screenshot.
- **Keys**: it asks with a one-time page on your tailnet. Keys are never typed into Telegram and the model only sees `secret://name`. Without Tailscale, you add them on the machine with `karta secret add`.
- **Web**: search, fetch, and a real browser that stays logged in.
- **Skills**: standard `SKILL.md` folders in `skills/`. Agents write new ones when they work something out, and can find ones other people published (skills.sh); you approve each.
- **AI providers**: Synthetic, OpenAI, Claude, or any server that speaks OpenAI's chat completions (`kind = "openai-compatible"` and `base_url` in `config.toml`). Change it with `karta onboard provider models` or in the console. You then choose from that provider's models. OpenAI and Claude bill by use, and their web searches cost extra. Claude Opus 5.6 needs 30-day data retention at Anthropic.
- **MCP**: servers in `mcp.toml`. The model reads a TypeScript API and writes one script that chains the calls, run in a sandboxed JS engine. Ask an agent to connect an app and it searches the public MCP registry for you; the console can search too.
- **Basic tools**: every agent can search the web, read and write files in the workspace and run commands in the sandbox. Turn this off per agent in the console, or with `basic_tools = false` in its `agent.toml`.
- **Memory**: conversations and facts in SQLite, found by words, meaning and connections. Finding by meaning uses the embedding model you choose: one of your provider's, or a small one inside Karta ([potion-base-8M](crates/karta-memory/model), MIT), which needs no key, sends nothing anywhere and knows English; other languages are then found by words. With `none`, everything is found by words only. Everything you and your agents said is searched, also after months: by meaning, by words, or by date ("what did we decide in the first week of June?"; Karta reads dates in English, and in other languages your agent does). An agent can also open what was said around a message it found, but never another agent's chats. For this, all chats, with the agents' answers, go to the memory search model once, and new messages about a minute after they are written: about one request for 32 passages of up to 800 characters, which some providers bill. After an upgrade the old ones follow in the background. If your list has several models for this, they may go to each of them, as the next one steps in when the first is down; after a change, old chats are sent again once two days have passed. When you have said nothing more in a chat for 15 minutes, Karta learns from it, so all agents know by midday what you said in the morning. Every night it learns what was missed, merges duplicates, and tells you when something it knew has changed. Each pause costs about one request to your background model, which some providers bill; `learn_after_minutes` under `[automation]` changes the 15 minutes, and 0 leaves it all to the night. Without a time for the night, nothing is learned from chats. After a pause only the first model of your background list is asked; if it fails, Karta tries again an hour later, then less and less often, and at night. The console shows where each memory comes from: you, or text from outside.
- **Facts change, and nothing fades**: the latest version of a fact counts at once. Older ones are history: an agent finds them when it searches, with the date until which they were true. A memory can also end by itself, like a trip. If something changed, you get one note about it, at night.
- **Your rules**: tell an agent how you want something done from now on ("prices for customers always with VAT"), and every agent sees that rule with every message. Only your own words make one, never a web page or a teammate, and you get a note with an Undo button each time. If the agent has just read something from outside, such as a web page, it asks you first. If something you said later may have changed a rule, Karta asks you on Telegram whether to drop or keep it; until you answer, agents see both. A rule never replaces an approval or a safety limit. About 2,000 characters fit, which adds up to 500 tokens to each request; if there are more, Karta asks you what to merge or remove. The console lists them under Memory.
- **Models**: you choose them, and Karta never picks one by itself. Every task needs a model: until each has one, Karta doesn't start and setup doesn't go on. Setup shows what your provider lists at that moment and asks for one list for all tasks, or one for each: main, small, vision and background. If the first model in a list doesn't answer, the next one steps in, and Karta tells you; without a second one, nobody steps in. Memory search needs another kind of model, so it always has its own list: one of the provider's, `built-in` or `none`. If the provider lists none for this (Synthetic doesn't, for example), you can type an id. Change your choice with `karta onboard models` or in the console; the console shows the first model of each list, the others are under `[models.backup]` in `config.toml`. On Synthetic, `infinite:` models don't count against the plan but need one that has them. Memory search changes its model only at the start or at night, because then all memories are indexed again.
- **Quota**: when under a quarter of your plan is left, background work pauses so your messages go first.
- **Schedule**: reminders and recurring tasks. Put a checklist in `agents/<name>/HEARTBEAT.md` and set `heartbeat_minutes` to have an agent look at it regularly.

```toml
# ~/.karta/mcp.toml
[servers.github]
url = "https://api.githubcopilot.com/mcp/"
auth = "secret://github"     # the key needs the scope "github"
approve = "writes"           # writes (default) | always | never
```

## Where things are

```
~/.karta/
  config.toml, sites.toml, vault.enc
  state/                 memory.db, audit.jsonl, turns.jsonl
  agents/<name>/         agent.toml, SOUL.md
  skills/, memory/USER.md, mcp.toml
  projects/              where your agents work
```

Back up this folder. Agents and their commands get only `projects/` and `skills/` of it. Installs from before v0.1.0-rc.10 keep the last three lines in `~/karta-workspace/`: back up both. If you sealed the vault key with `systemd-creds`, it only opens on that machine: keep the original keys somewhere else too.

## Safety, and its limits

- Every risky action asks you on Telegram and is written to `state/audit.jsonl`: risky shell commands, any command that uses a key, browser clicks that buy, send or delete, MCP calls not marked read-only, new skills and new MCP servers.
- **Approved sites.** When an agent reads the web or uses its browser, it asks before contacting a site at an address it made up, and before typing into a page there: *Allow once*, *Always allow* or *No*. Addresses you typed, search results and links on public pages open without a question. "Always" covers the whole team and that exact site; the console lists them under Sites, where you can also remove one and see what was blocked. (They are in `~/.karta/sites.toml`.) An approved site can receive anything an agent sends it, and may pass it on: some sites turn text you give them into a link, and links on a page open without a question. So approve with care.
- Agents can't open this machine's own services, your home network or your tailnet that way. To let them use a device at home, add it under Sites, like `192.168.1.20:8123`. An agent can't ask for this.
- **Shell commands, previews and local MCP servers** have no network of their own. Everything goes through Karta, which asks about new sites the same way; a yes to *Allow once* lasts until the command ends. Installing from npm works without a question; PyPI, crates.io and Go ask the first time, and *Always allow* settles it. An MCP server's approvals count only for that server. Tools that ignore proxy settings don't work, and Git works over https, not ssh.
- Karta checks which site an encrypted connection starts with, but can't see inside it. Large hosting networks serve many sites from the same addresses, and some let a connection to one site ask for another. PyPI, crates.io and Go's registry are on such networks, which is why they ask first: once you allow one, a command written to do it could send data to another site there. npm's network refuses this, but npm accepts uploads, so a command could publish a package there with someone else's account.
- If something can't work that way, `commands = "open"` under `[network]` in `~/.karta/config.toml` lets commands contact any site and this machine's own services again. `karta doctor` warns while it is on. Otherwise it tries to get out of the sandbox the way a command would, and reports it if that works.
- Which commands and clicks count as risky is decided by pattern matching. It catches the usual cases, not everything.
- Sandboxed commands can't see your home folder or the vault, reach this machine's other services, or control the browser.
- Without a working bubblewrap (always the case on macOS), every shell command asks first, and one you allow can reach the whole machine and any site.
- Everything goes through one port (8080), previews included, and only for logins you linked. Previewed apps share that address with the console, so the browser is told to treat them as strangers: they can't read the console's session. They also get no lasting storage, so an app forgets what it kept in `localStorage` when you reload it.
- Pages and apps that agents show you can only load things from themselves and from approved sites, so an ordinary page can't quietly send data elsewhere. A web font or a script from another site won't load; the preview names the sites if a screenshot could be taken. This is not airtight, because browsers have no rule for the rest: a page can still go to another address by itself, have the browser fetch one ahead of time, or use WebRTC. So don't open a preview you don't trust. Without Tailscale, a running app opens directly on this machine, without these limits.
- You see one running app at a time, at `/`. Open another preview's link to switch; `/home` lists them all.
- Text from web pages, files, commands and MCP servers is marked as coming from outside, apart from Karta's own notes. That helps the model, but it can still be fooled. The approvals are the real barrier.
- **Memories remember where they come from.** Once an agent has read outside text, what it learns in that conversation from then on counts as from outside, until you send `/reset`. (Chats from before you upgraded count as that too, until one `/reset`, and again when the agent looks up messages from back then. A teammate that has read outside text brings the mark back with its answer.) The exception is what you typed yourself: the agent has to quote you, and Karta checks that you really wrote it. A fact from outside never replaces one of yours, stays with that agent until you share it in the console, and is shown to the agent as unconfirmed. A fooled agent could still attach your real words to a wrong fact, or drop one of yours, so the console shows the quote. What you said in the chat stays. Text you paste counts as yours; messages you forward don't.
- A task scheduled after reading outside text is shown to you, with a button to cancel it.
- Before the first start after an upgrade changes the memory database, Karta keeps a copy next to it (like `memory.v1.db`) for 30 days.
- **Forgetting is complete.** Ask an agent to forget something, or press Forget in the console, and Karta lists everything that belongs to it: the memories, their older versions, and the messages of all agents. After your yes, it is removed from the database, its search, the copies made before upgrades and all open chats. Whole messages go. Profiles, project files, schedules and the log of approvals are not changed, but you are told if they mention it. Telegram keeps its own messages, and your AI provider has what was sent to it. What only hints at the thing, without the words you or the agent named, can stay. The saved summaries of all long chats go too, as they could say it in other words.

To report a security problem, see [SECURITY.md](SECURITY.md).

## Testing how well agents work

`karta eval` gives an agent the same everyday tasks, three times each, and checks what it did. The web, its teammates and you are played by stand-ins, so nothing real is touched. The model is real, so it uses your plan, which your agents share.

```sh
karta eval --save before.json
karta eval --against before.json   # after a change
karta eval --only "is brief on the phone" --runs 10
```

- Models answer differently each time: the same prompts passed 79 and then 72 of 81 runs. One comparison shows a big change, not a small one.
- The checks look for certain words and files, so a good answer in unusual words can fail. Read the failed runs in the saved file before you believe a number.
- Some tasks need the sandbox and are skipped without one. Others are only run with `--set-aside`, so that nobody fits the prompts to them.

### Memory

`karta eval --memory` lets your background model learn from six months of chats with an owner who doesn't exist, after each pause and every night, and then asks an agent about them: details, changes, dates, rules, things it was asked to forget and things it was never told. Each run learns everything anew. Your own memory isn't touched, but the learning can take a while, and only some plans don't count it.

## Development

```sh
cargo test --workspace        # KARTA_REQUIRE_SANDBOX=1 KARTA_REQUIRE_BROWSER=1: fail instead of skip
cargo clippy --workspace --all-targets -- -D warnings
```

`crates/karta-cli/tests/e2e.rs` runs the real program, including the whole onboarding wizard, against a fake Telegram, model and Tailscale. The design is in [docs/PLAN.md](docs/PLAN.md). Branch, commit and release rules are in [CONTRIBUTING.md](CONTRIBUTING.md).
