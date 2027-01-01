# Plan: Karta — an always-on, self-growing agent in Rust

## Shape
- One small Rust binary running as a `systemd` service on your always-on Ubuntu machine (`Restart=always`, its own `karta` user, data in `/var/lib/karta`). Inspired by ZeroClaw: a tiny core with pluggable traits.
- Muse-style split between the agent loop and the machine (Meta's Hatch/Sentinel idea): the loop is the "brain", and everything it does on the machine goes through a separate `karta-guard` layer. Guard checks permissions, asks you on Telegram (Approve/Deny buttons) before risky actions, and keeps an audit log.
- A Cargo workspace: `karta-core` (loop, events, scheduler), `karta-channels`, `karta-providers`, `karta-tools`, `karta-skills`, `karta-mcp`, `karta-memory`, `karta-vault`, `karta-sandbox`, `karta-guard`, `karta-agents` (registry, delegation, team memory), `karta-onboard`, `karta-gateway` (previews, the vault page, the dashboard), `karta-cli`.
- Traits: `Channel`, `Provider`, `Tool`, `MemoryStore`, `SecretStore`, so each part can grow without touching the core.
- Multiple agents from the start: an agent registry plus a message bus inside the program. The core runs N agents, each with its own config, model, tools and memory scope. A single agent is just a team of one.
- Core loop: event in → build context → model turn → tools → reply → write memory. Inspired by the OpenClaw gateway.
- Heartbeat and cron through `tokio-cron-scheduler`, so the agent can wake itself for reminders, consolidation and follow-ups.

## Channel and provider
- Telegram through `teloxide`: one long-polling dispatcher per member bot, all inside one process, each sending messages to its own agent. Only allowlisted user IDs are accepted, with a pairing code the first time.
- Synthetic (synthetic.new) is the provider, called directly with `reqwest` and streaming over SSE. Its OpenAI-compatible endpoint is `https://api.synthetic.new/openai/v1/chat/completions`, with tools, `parallel_tool_calls` and `reasoning_effort`.
- Model routing in config, using Synthetic's aliases: `syn:large:text` (DeepSeek V4.1 Flash) for the main agent, `syn:small:text` (GLM-4.7 Flash) for cheap jobs like summaries, memory extraction and consolidation, and `syn:large:vision` (Kimi K3.1 Pro) for screenshots and images. Each can be pinned to an `hf:` model id, such as GLM-5.3.
- Background jobs like the nightly "sleep" run on `infinite:*` models, which are slow but don't count against rate limits.
- Call `/quotas` to see how much budget is left, and slow the agent down when it gets low.
- The `Provider` trait stays, so the Anthropic-compatible endpoint or other providers can be added later.
- You're on the Standard plan, so no `fast:` models. A token-bucket limiter keeps the agent under the rate limit, and work is put in priority order: replies to you first, background jobs last.
- Before committing to a default model, run a small eval to check how well each candidate handles tool calls.

## Tools and skills
- Built-in tools: file read/write/edit, shell (each command runs in a `bubblewrap` sandbox with Landlock and seccomp limits, inside its own workspace directory; risky commands go through guard approval), web fetch and search, scheduler, memory, send message.
- Standard Agent Skills (folders with `SKILL.md`): load only the names at first and the full skill when needed. The agent writes or improves its own skills after a task works (the Hermes-style learning loop).
- Browser through `chromiumoxide` (Chrome DevTools Protocol) running headless Chromium on the Ubuntu box with a persistent profile: snapshot, click, type and screenshot tools, plus a browser skill.

## MCP the Cloudflare way ("Code Mode")
- Connect MCP servers over stdio or HTTP with `rmcp`, the official Rust SDK.
- Turn each server's tools into a generated TypeScript API with types, and show that API to the model.
- The model writes a short script that calls those APIs, and the script runs in an embedded JS sandbox (`rquickjs`, or `deno_core` if we need more). The sandbox has no network or filesystem access; the only way out is through host bindings that call the real MCP tools.
- This means fewer round-trips, fewer tokens, and results can be chained inside code.

## Secrets
- A headless Ubuntu box has no desktop keyring, so secrets go in an `age`-encrypted vault. The vault's key is sealed with `systemd-creds` (using the TPM if the machine has one) and given to the service only at start-up, through `LoadCredentialEncrypted=`.
- The secrets file is owned by `karta`, mode 0600, and never readable by the sandboxes. Values are held with `secrecy` so they are zeroed in memory and never printed.
- The model only ever sees handles like `secret://github`. Keys are put in at the tool or MCP boundary when a call runs, and stripped out of logs and transcripts.
- Each secret has a scope (which tools or servers may use it).

## Two first-class agent tools: `show_preview` and `request_secret`
- `show_preview { kind, target, title, note }`. It is the only way the agent shows you its work, and it always ends with a Telegram message that has a link, a screenshot and Looks good / Request changes / Stop buttons.
  - `kind: "server"` starts or attaches to a dev server (command + port) and proxies it at `/p/<name>/`.
  - `kind: "diff"` shows the code changes since the task started (git diff of the workspace) as a side-by-side page at `/d/<id>/`, with a short summary of the changes in the Telegram message.
  - `kind: "file"` serves a generated file or folder (HTML, image, PDF, build output) at `/a/<id>/`.
  - It returns `{ url, preview_id }`. The agent waits for your button press or reply, and feedback flows back into the same task. Companion calls: `update_preview` (rebuild and send again) and `stop_preview`.
- `request_secret { name, reason, scope, ttl? }`.
  - If `secret://<name>` is already in the vault and the scope allows it, the tool returns the handle straight away (it never returns the value).
  - Otherwise it sends the one-time Tailscale key-entry link described below, pauses the task until you submit, saves the value encrypted with the scope you approve, and returns the handle.
  - Saved secrets are kept for future tasks. The agent records "has GITHUB_TOKEN for github-mcp" in memory, so next time it uses the key instead of asking again.
  - Other tools refer to keys by handle (`env: { GITHUB_TOKEN: "secret://github" }`, an MCP server's auth). Guard puts the real value in only when the call runs, and only if the scope matches.
  - Companion calls: `list_secrets` (names, scopes and last used, never values) and `revoke_secret` (needs your approval).

## Giving it API keys from your phone (keys never pass through Telegram)
- Telegram bot chats are not end-to-end encrypted, so keys are never typed into the chat.
- When a tool needs a key it doesn't have, the agent pauses that task and sends a Telegram button: "GITHUB_TOKEN needed for <task> → Add key".
- The button opens a one-time page on the gateway, reachable only on your tailnet (`https://<machine>.<tailnet>.ts.net:8080/vault/new/<token>`). The token works once and expires after 10 minutes, and the page is a plain form with a password field.
- The gateway checks that the request came over Tailscale, using the `Tailscale-User-Login` header that `tailscale serve` adds, and that this login is on your allowlist.
- The value goes straight into the vault and the model never sees it. The agent gets "secret://github saved, scope: github-mcp" and the task picks up where it stopped.
- The same page lets you list, rotate and revoke keys (names only, never values). `karta secret add` on the machine also works.

## Previews and outputs over Tailscale
- One gateway (`karta-gateway`, built on `axum`) listens on `127.0.0.1:8080`, and `tailscale serve` publishes it to the tailnet with HTTPS. Nothing else on the machine is reachable from outside.
- At start-up the agent finds its own address with `tailscale status --json` (`Self.DNSName`, e.g. `ubuntu-box.tail1234.ts.net`) and saves it in config. That is how it builds links to send you.
- A `preview` tool: the agent starts a dev server inside the sandbox on a free local port (bound to localhost only) and registers it. Opening `/p/<name>/` shows it at `/`, through the same port as everything else, WebSockets included, so hot reload works.
- Generated files (HTML reports, images, PDFs, build output) are served read-only at `/a/<id>/`.
- When something is ready, the agent sends a Telegram message with: a headless-Chromium screenshot, the tailnet link, and buttons for Looks good / Request changes / Stop server. Replying "change X" goes back into the same task.
- A small dashboard at `/` shows running previews, logs (`/p/<name>/_logs`), pending approvals and recent tasks.
- Previews stop after being idle for a while (default 2h) and are cleaned up. Every gateway request is checked against the Tailscale identity allowlist.

## `karta onboard`: one wizard for all setup
- A terminal wizard on the machine (`dialoguer`/`inquire`). Each step is detect → show what it found → fix it (asking first) or guide you → check again.
- Every step can be run again on its own (`karta onboard tailscale`, `karta onboard models`, …). Answers are saved in `~/.karta/` or `/etc/karta/config.toml`, and it can run without prompts for scripted installs (`--non-interactive --config file.toml`).
- 1. System checks: Ubuntu version, the `karta` user, the systemd unit, `bubblewrap`, Chromium, free ports. It installs what's missing with your approval.
- 2. Synthetic API key: typed into a hidden terminal prompt and saved straight to the vault as `secret://synthetic`. It is checked with a `/models` call and `/quotas`, which also show your plan (Standard) and rate limits.
- 3. Choosing models: the wizard gets the live list from `/models` and lets you pick one list for all tasks, or one for each. Nothing is picked for you. Memory search has its own list.
  - It then runs a quick tool-calling test on each chosen model and shows pass/fail and how long it took, so you can switch before committing. You can change models later with `karta models` or the Telegram command `/model`.
- 4. Workspace: creates, in `~/.karta/`, `skills/`, `mcp.toml`, `memory/`, `projects/` and `agents/`. It asks: one agent, or a team?
  - One agent: `agents/main/` with `SOUL.md`, `agent.toml` (model, tools, skills, secret scopes).
  - A team, generated from what you describe: the wizard asks "What will this team do for you?" (e.g. "build and ship small web apps, research competitors, and watch my servers"). The main model picked in step 3 turns your answer into a team spec (`team.toml`, checked against a JSON schema):
    - Each member gets a unique name and a one-line role (e.g. "Vega — lead/planner", "Forge — full-stack builder", "Scout — researcher", "Sentry — ops watcher").
    - Each member gets a generated `SOUL.md` (personality, duties, limits), a model role (big model for builders, small model for watchers), a tool allowlist, the skills it starts with, secret scopes, and the members it may hand work to.
    - The team has one lead, which receives your messages, and a map of who reports to whom.
    - You see the team as a short card in the terminal and can accept it, regenerate it ("fewer agents", "add a designer"), rename members, or edit any field before anything is written.
    - The same generator runs later through `karta team design "<description>"` or `/team redesign` in Telegram, which proposes a change (adding or retiring members) instead of starting over.
    - Each member gets its own folder, private memory and its own Telegram bot (step 6), and shares a team memory.
  - Every member is its own Telegram bot, so you can DM any of them a task directly. The lead also hands work to the others with a `delegate` tool.
  - Agents can be added later with `karta agent new <name>` or `/agent new` in Telegram.
- 5. Tailscale (Karta configures it, even though yours is already set up):
  - It checks the install and login, and takes over the existing setup: it reads `tailscale status --json` and `tailscale serve status --json` and shows you the current serve/funnel config.
  - With your approval it sets `--operator=karta` and adds Karta's own serve route (`https://<machine>.<tailnet>.ts.net:8080` → the gateway). Existing routes are kept, and you choose another port if 8080 is taken. It records the MagicDNS name in config.
  - Things the CLI can't change (MagicDNS, the HTTPS-certificate toggle) come with a deep link to the admin console, and the wizard waits until `tailscale cert` works. Funnel must stay off for Karta's port.
  - If Tailscale isn't installed or logged in, it offers the install script and `tailscale up` with a QR code for the login link.
- 6. Telegram, set up entirely inside the wizard:
  - One bot per team member (or one bot total for a single agent). The wizard goes through the members generated in step 4 one at a time:
    - It shows a QR code and link to @BotFather with the name and username filled in for you (e.g. `Forge` / `@karta_forge_bot`), plus the exact steps (`/newbot`). The Bot API can't create bots, so this is the one manual step, about 20 seconds per member.
    - You paste the token into a hidden prompt. The wizard checks it with `getMe`, saves it to the vault as `secret://telegram/<member>`, and links it to that member's `agent.toml`.
    - It sets the profile through the API: `setMyName`, `setMyDescription` / `setMyShortDescription` (taken from the member's role), and `setMyCommands`. Lead and members get slightly different command sets: `/start /status /task /model /secrets /previews /stop`, and the lead also gets `/team /setup`. A profile photo is optional (a guided `/setuserpic` in BotFather, with an avatar generated for you to upload).
  - Pairing once for all bots: you send `/start <code>` to the lead bot. The wizard (using `getUpdates` long polling, no public webhook needed) records your Telegram user ID as the owner on every member bot. Messages to any bot from anyone else are ignored and logged.
  - Talking to members directly: DM any bot a task and that member does it. It can still ask teammates for help through the internal bus, and its replies and `show_preview` links come back in the same DM.
  - Optional team room: the wizard guides you to create a private group and add every bot. Telegram bots can't see each other's messages, so teammates coordinate over Karta's internal bus, and the lead posts handoffs and status in the group so you can follow the work.
  - When `team redesign` adds a member, it repeats the BotFather step just for that member. A retired member's bot is turned off and its token revoked in the vault.
  - Karta has one owner. `karta pair --replace` moves it to another Telegram account.
  - The wizard finishes by sending a test message with inline buttons from every bot, and checks that pressing a button reaches the agent.
- 7. Linking your identities: open the QR tailnet URL on your phone, and your `Tailscale-User-Login` and Telegram ID are saved as the allowlist for previews, the key-entry page and approvals.
- 8. A full test: one model call, one `request_secret` round trip through the tailnet page, and one `show_preview` with a screenshot sent to Telegram. Then it enables and starts the systemd service.
- `karta doctor` runs the same checks read-only. The agent runs it at start-up and every few hours, and reports problems on Telegram with a fix link or button. `/setup` in Telegram repeats the steps that don't need the terminal.

## Memory ("superbrain")
- Working memory: the current conversation, compacted when it gets too long.
- Episodic: every event, timestamped, in SQLite (`rusqlite`).
- Semantic: facts and entities pulled from episodes into a graph plus vector search (`sqlite-vec`), using Synthetic's `/embeddings` endpoint (`hf:nomic-ai/nomic-embed-text-v1.5`, which is included in the plan and not rate-limited), with local `fastembed` as an offline fallback.
- Procedural: skills, which are learned habits.
- Self/identity: `SOUL.md` and `USER.md`, kept up to date by the agent.
- Learning after a pause: once a chat has been quiet for 15 minutes, read it with dates and in full, one chat at a time.
- A nightly "sleep" job: read what was missed, merge duplicates, settle contradictions (the older version becomes history), and learn the owner's rules. Nothing fades.
- Recall: search by keyword, vector and graph neighbours, ranked by relevance and importance; age only decides between equals.

## Phases
1. Workspace, core loop, Telegram, Synthetic provider, file and shell tools, vault (the first secret, `secret://synthetic`, is added with the CLI).
2. `karta onboard` (key, models, workspace, Tailscale, Telegram) and `doctor`, then the gateway behind `tailscale serve`: the key-entry page, the preview proxy, file links, screenshots in Telegram.
3. Skills loader and MCP Code Mode sandbox.
4. Memory layers and the nightly consolidation job.
5. Browser, scheduler, self-written skills.
6. Hardening: tests, tracing (`tracing`), evals, then more channels and providers.

## Open questions
- None blocking.

## Status
Phases 1 to 6 are built. Where the code differs from the plan above:
- Vectors are compared in Rust instead of `sqlite-vec`: loading that extension needs `unsafe`, which the workspace forbids, and a personal memory is small enough.
- Memory search uses the provider's embeddings. Providers without any (Claude) use a small model compiled into Karta (`potion-base-8M`) instead of `fastembed`. When a provider's embeddings are down, recall uses words and entities, and missing vectors are filled in at the next start or at night.
- The scheduler is a small file-backed loop with `croner` instead of `tokio-cron-scheduler`, so tasks survive restarts.
- The vault uses XChaCha20-Poly1305 directly instead of `age`.
- Only one port has to be reachable. A server preview is shown at `/` to whoever opened its link, one at a time, because many apps break under a path prefix. It shares an origin with the console, so it is served with a CSP sandbox like the files agents make.
- `show_preview` returns at once, and your feedback arrives as the next message.
- The sandbox is bubblewrap plus seccomp, without Landlock. Files are covered by bubblewrap; localhost is not restricted, so Chrome is controlled over a private pipe instead of its open debugging port.
- Only the lead's bot is made in @BotFather. Telegram now lets a bot create others for its owner, who opens a link and confirms the name (`updates.rs`).
- Not built: more channels. Letting other people use the bots was dropped: not needed.
- Added after the plan: the console (`crates/karta-console`), a page behind the gateway for editing everything. Sandboxed commands can reach the gateway on localhost and forge the Tailscale header, so it also needs a one-time link and a session key. The key is not a cookie, because cookies are sent to every port of a host and agents run dev servers there. For the same reason files and pages made by agents are served with a CSP sandbox.
- macOS isn't supported (2027-01-01): Karta doesn't build there; packaging/linux.sh is for working on it from one. Before it comes back it needs what Ubuntu has: a sandbox that hides the home folder and the vault, network that only goes through Karta, an always-on service and a sealed vault key.
