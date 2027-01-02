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

Run [the install command](../README.md#install) of the newer version and choose upgrade, or end it in `sh -s -- upgrade`. It replaces the program everywhere it is installed, restarts Karta and checks that it stays up. Your agents, keys and memory stay as they are.

If you installed from source, install from source again, then `sudo install -m 755 ~/.cargo/bin/karta /usr/local/bin/karta` and `sudo systemctl restart karta`.

Before the first start after an upgrade changes the memory database, Karta keeps a copy next to it (like `memory.v1.db`) for 30 days.

## Uninstall

End the install command in `sh -s -- uninstall`, or `sh -s -- uninstall --keep-data`.

It stops and removes the service and the program, the sealed key in `/etc/karta`, the AppArmor profile, Karta's Tailscale route and its firewall rule. Without `--keep-data` it also deletes `~/.karta`. In a workspace somewhere else it deletes only what Karta made there (`agents`, `projects`, `skills`, `memory`, `retired-agents`, `mcp.toml` and `team.toml`), names whatever else is left, and leaves a workspace that is your home folder alone.

With `--keep-data`, a sealed vault key is written back to `~/.karta/vault.key` first, readable only by you, so the data can still be opened. Seal it again after a new install.

Your Telegram bots stay until you delete them with @BotFather. Tailscale, Chrome and bubblewrap stay installed, and your user stays the Tailscale operator if setup made it one (`sudo tailscale set --operator=` undoes that). An install from Homebrew is upgraded and removed with `brew`.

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
