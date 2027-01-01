#!/bin/sh
# Works on Karta from a machine that isn't Linux, in a container (needs Docker).
#
#   packaging/linux.sh                                   format check, clippy, tests
#   packaging/linux.sh cargo test -p karta-core          any other command
#
# It has no Chrome, so the tests that need one are skipped here. CI runs them.
set -eu
cd "$(dirname "$0")/.."

# What the tests find on CI's Ubuntu.
docker build -q -t karta-dev - >/dev/null <<'DOCKERFILE'
FROM rust:latest
RUN apt-get update && apt-get install -y bubblewrap nodejs npm python3-pip python3-venv systemd \
    && rustup component add clippy rustfmt \
    && mkdir -p /run/systemd/system /target \
    && useradd -m dev && chown dev /target && chmod -R a+rwX /usr/local/cargo
DOCKERFILE

[ $# -gt 0 ] || set -- sh -c 'cargo fmt --all --check && cargo clippy --locked --workspace --all-targets -- -D warnings && cargo test --locked --workspace'

# --init: tests wait for stopped programs to be gone. --privileged: for the sandbox.
exec docker run --rm --init --privileged --user dev \
  -v "$PWD":/karta -w /karta -v karta-target:/target \
  -e CARGO_TARGET_DIR=/target -e CARGO_PROFILE_DEV_DEBUG=0 -e KARTA_REQUIRE_SANDBOX=1 \
  karta-dev "$@"
