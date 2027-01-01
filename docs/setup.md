# Setting up Karta

Install it first, as the [README](../README.md#install) says. Then run `karta onboard` on that machine.

## The first chat

`onboard` first asks only what a chat needs: your AI provider and its key, the models, a name and a job for your first agent, its Telegram bot, and whether Karta should run as a service. Then your agent writes to you.

## The rest

The rest can wait: a few words about you, Chrome for screenshots, Tailscale and your phone, more agents with their own bots, a group with all of them, and sealing the vault key. `karta onboard` lists what is still open and lets you choose, or goes on where you stopped halfway. What you don't want moves to the end of the list.

After a new setup, Karta reminds you up to three times in the first month if your phone isn't linked, the sandbox doesn't work or the vault key isn't sealed.

## Single steps

Repeat a single step with `karta onboard <step>`:

`system` `workspace` `provider` `models` `team` `telegram` `service` `profile` `browser` `tailscale` `link` `verify` `group` `seal`

`seal` lets only the service and root open your keys. It comes last because steps that need your keys ask for sudo afterwards. If Karta is running, setup asks for a restart only when something has changed.

`--dry-run` prints system commands instead of running them. Your answers are still saved.

## Without questions

To set up a machine without questions, copy [packaging/onboard.example.toml](../packaging/onboard.example.toml), fill it in and run `karta onboard --non-interactive onboard.toml`. Keys come from environment variables or files, never from this file. Karta first lists everything that is missing, and changes the machine only with `system_changes = true`. At the end it tells you what only you can do, like pressing Start on each bot.

## Upgrade

To upgrade a machine where Karta runs as a service, [install again](../README.md#install), then replace the program the service uses:

```sh
sudo install -m 755 ~/.local/bin/karta /usr/local/bin/karta
sudo systemctl restart karta
```

If you installed from source, the program is `~/.cargo/bin/karta` instead. Your agents, keys and memory stay as they are.

Before the first start after an upgrade changes the memory database, Karta keeps a copy next to it (like `memory.v1.db`) for 30 days.

## Where things are

```
~/.karta/
  config.toml, sites.toml, vault.enc
  state/                 memory.db, audit.jsonl, turns.jsonl
  agents/<name>/         agent.toml, SOUL.md
  skills/, memory/USER.md, mcp.toml
  projects/              where your agents work
```

Back up this folder. Agents and their commands get only `projects/` and `skills/` of it. Installs from before v0.1.0-rc.10 keep the last three lines in `~/karta-workspace/`: back up both.

If you sealed the vault key with `systemd-creds`, it only opens on that machine: keep the original keys somewhere else too.
