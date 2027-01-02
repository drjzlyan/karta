# Contributing

Bug reports, ideas and pull requests are welcome. By taking part you agree to follow the [code of conduct](CODE_OF_CONDUCT.md). What you contribute is released under the [MIT licence](LICENSE).

- Found a bug or have an idea? [Open an issue](https://github.com/drjzlyan/karta/issues/new/choose).
- Found a security problem? Report it privately, as [SECURITY.md](SECURITY.md) says.
- Planning something big, or something that changes what agents may do without asking? Open an issue first, so you don't build what can't be merged.

## Send a change

1. Fork the repository and clone your fork.
2. Make a branch named like `fix/telegram-timeout` (see [Branches](#branches)). A check fails on other names, such as `main` or the `patch-1` that GitHub's web editor suggests.
3. Make the change, with a test, and run the [checks](#before-you-push).
4. Open a pull request against `main`, titled like `fix: retry when Telegram times out`.

If it's your first pull request here, the checks start once the maintainer has approved the run.

Changes reach `main` through a pull request that passes the checks and is approved by @drjzlyan. Each one is squashed into a single commit, so `main` reads as one line per change. Only the repository owner can merge without that approval.

## Find your way around

| Crate (in `crates/`) | What is in it |
|---|---|
| `karta-cli` | The `karta` program, and the tests of how well agents work |
| `karta-core` | The agent loop, the approval guard, settings |
| `karta-channels` | Telegram |
| `karta-providers` | Model providers |
| `karta-tools` | Files and the sandboxed shell |
| `karta-browser` | The browser |
| `karta-net` | Approved sites and the network proxy |
| `karta-memory` | Long-term memory |
| `karta-mcp` | MCP servers |
| `karta-skills` | Skills |
| `karta-scheduler` | Reminders and recurring tasks |
| `karta-gateway` | Pages served on your tailnet: previews, key entry |
| `karta-console` | The web console |
| `karta-vault` | The encrypted key store |
| `karta-tailscale` | Calls to the Tailscale program |
| `karta-onboard` | `karta onboard` and `karta doctor` |

The design is in [docs/PLAN.md](docs/PLAN.md).

## Branches

`type/short-description`, in lowercase letters, digits and dashes: `feat/voice-notes`, `fix/telegram-timeout`, `chore/release-0.2.0`.

| Type | For |
|---|---|
| `feat` | Something new for users |
| `fix` | A bug fix |
| `docs` | Documentation only |
| `refactor` | Code changes that don't change behaviour |
| `perf` | Making it faster or lighter |
| `test` | Tests only |
| `build` | Dependencies, packaging, installer |
| `ci` | GitHub Actions |
| `chore` | Everything else, including releases |

## Pull requests and commits

- The pull request's title becomes the commit message, so write it as `type: what it does`: `fix: retry when Telegram times out`. At most 72 characters, no full stop at the end. A scope is optional: `fix(vault): …`. Add `!` if users have to change something: `feat!: …`.
- The description becomes the rest of the commit message. Say why, and how you tested it.
- One change per pull request. Commits on the branch can be messy; they are squashed.

## Before you push

Karta builds on Linux only, with stable Rust (1.89 or newer). Tests that need [bubblewrap](https://github.com/containers/bubblewrap) or Chrome are skipped without them; CI runs them all. They need no keys or accounts. On a Mac, `packaging/linux.sh` runs the checks in a Docker container, and `packaging/linux.sh <command>` runs anything else there.

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Never commit keys or tokens. Tests use made-up ones.

## Releases (owner only)

```sh
packaging/release.sh          # the next test release
packaging/release.sh 0.2.0    # a full release; asks first
```

It opens the `chore: release v0.2.0` pull request, waits for the checks, merges it, tags it, waits for the build and checks the published files. If it stops half-way, run it again with the same version.

The tag starts the release build. A version with a dash, like `v0.2.0-rc.1`, becomes a test release and doesn't update Homebrew. Published tags are never moved.
