# Contributing

Changes reach `main` through a pull request that passes the checks and is approved by @drjzlyan. Each one is squashed into a single commit, so `main` reads as one line per change. The repository owner can bypass these rules; nobody else can.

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

Karta builds on Linux only. On a Mac, `packaging/linux.sh` runs the checks in a Docker container, and `packaging/linux.sh <command>` runs anything else there.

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
