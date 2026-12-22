# Karta

An always-on, self-growing agent written in Rust. It runs on your Ubuntu box and you talk to it over Telegram. The model provider is [Synthetic](https://synthetic.new). See [docs/PLAN.md](docs/PLAN.md) for the full design.

## Status: Phase 1 (core)

| Crate | What |
|---|---|
| `karta-core` | agent loop, `Provider`/`Tool`/`SecretStore`/`Guard` traits, approvals, config |
| `karta-providers` | OpenAI-compatible client for Synthetic: rate limiter, retries |
| `karta-tools` | `read_file`, `write_file`, `edit_file`, `list_dir`, `shell` (bubblewrap on Linux) |
| `karta-vault` | XChaCha20-Poly1305 vault, scoped `secret://` handles, systemd-creds key |
| `karta-channels` | Telegram, one bot per agent, pairing, approval buttons |
| `karta-cli` | the `karta` binary |

## Try it

Install Rust with [rustup](https://rustup.rs). Ubuntu's apt `cargo` is too old (Rust 1.89 or newer is needed).

```sh
cargo build --release
./target/release/karta init
./target/release/karta secret add synthetic        # hidden prompt
./target/release/karta chat                        # local terminal chat
./target/release/karta secret add telegram/main    # token from @BotFather
./target/release/karta pair                        # then send /start <code> to the bot
./target/release/karta run
./target/release/karta doctor
```

On Ubuntu, run `sudo apt install bubblewrap` so shell commands are sandboxed. Karta test-runs bwrap at start-up and falls back to asking for approval on every command if it doesn't work. `deploy/karta.service` lists the setup steps for the service: a dedicated `karta` user, and the vault key sealed with systemd-creds.

Phase 2 adds `karta onboard` (one wizard for everything) and the Tailscale gateway (previews, the key-entry page).
