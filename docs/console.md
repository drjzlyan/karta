# The console

Send `/console` to a bot and open the link it answers with. It works once, for ten minutes, on a device whose Tailscale login you linked; after that the browser stays signed in for a week. It is made for phones and works on a computer too.

There you can see and change agents (character, model, tools, skills, checklist, bot token), skills and their files, MCP servers, what the team remembers, the schedule, keys, models and other settings, or `config.toml` itself. You can also read the log of approvals and messages, and run the health checks.

- It edits the same [files](setup.md#where-things-are), so your editor works just as well. If an agent changed a text while you had it open, saving is refused instead of overwriting it.
- Changes to `config.toml` and `agent.toml` need a restart; the console offers one. Everything else applies from the next message.
- A long chat goes on after a restart: Karta saves the summary of its older part. What commands and web pages answered since then is read again if needed.
- Keys can be replaced but never shown. You get a Telegram message about every sign-in.
