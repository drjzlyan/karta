# Everyday use

Message any bot. `/help` lists the commands: `/status /stop /reset /model /previews /secrets /skills /schedule /team /agent /console /setup`. Photos and documents you send land in `projects/inbox/`.

## Your team

Change the team by asking: `/team redesign add someone who writes my newsletter` shows what would change and waits for your yes. `karta onboard team` does the same in the terminal. `/agent new scout looks things up` adds one directly, and `/team` gives it a bot: tap the button, confirm the name, and the lead sets it up. Only bots that you create yourself count. You can also paste a token from @BotFather on the private key page.

Only the lead's bot is made in @BotFather; the lead then creates the others for you. Telegram usually lets one person create about five bots a day. An agent doesn't need its own: without one it works through the lead, and its questions and messages come from the lead's bot. `karta onboard telegram` adds its bot when you have one.

With more than one agent, `karta onboard group` helps you put them all in one Telegram group. The lead answers there, unless you mention another bot (`@scout_bot look this up`) or reply to one. Only you can give orders, but everyone in the group can read the answers, and approvals still come to your private chat. When the lead hands work to a teammate, you see the task and the answer in the group. Handoffs from your private chats stay out of it; `show_private_handoffs = true` under `[telegram]` in `~/.karta/config.toml` shows them too.

## Long jobs

An agent works in steps: one step is one answer from the model, often with a tool call. A new agent gets 40 steps for each message. Shortly before they run out it is told to finish up, and if the job isn't done it tells you how far it got. Write "continue" and it goes on. For bigger jobs, raise the number for that agent in the console, or set `max_steps` in its `agent.toml` (up to 200 in the console, 24 if the line is missing). More steps can use more of your plan.

## What agents can do

- **Files and shell** in `projects/`, inside a bubblewrap sandbox.
- **Previews**: dev servers, diffs and files, as a private link with a screenshot.
- **Keys**: it asks with a one-time page on your tailnet. Keys are never typed into Telegram and the model only sees `secret://name`. Without Tailscale, you add them on the machine with `karta secret add`.
- **Web**: search, fetch, and a real browser that stays logged in.
- **Skills**: standard `SKILL.md` folders in `skills/`. Agents write new ones when they work something out, and can find ones other people published (skills.sh); you approve each.
- **Basic tools**: every agent can search the web, read and write files in the workspace and run commands in the sandbox. Turn this off per agent in the console, or with `basic_tools = false` in its `agent.toml`.
- **MCP**: servers in `mcp.toml`. The model reads a TypeScript API and writes one script that chains the calls, run in a sandboxed JS engine. Ask an agent to connect an app and it searches the public MCP registry for you; the console can search too.
- **Schedule**: reminders and recurring tasks. Put a checklist in `agents/<name>/HEARTBEAT.md` and set `heartbeat_minutes` to have an agent look at it regularly.

An MCP server in `mcp.toml` looks like this:

```toml
# ~/.karta/mcp.toml
[servers.github]
url = "https://api.githubcopilot.com/mcp/"
auth = "secret://github"     # the key needs the scope "github"
approve = "writes"           # writes (default) | always | never
```

What they remember is in [memory.md](memory.md), and what they ask you first in [safety.md](safety.md).

## On the machine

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
