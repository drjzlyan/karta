#!/bin/sh
# Installs and upgrades karta. The command is in the README: https://github.com/drjzlyan/karta#install
#
#   sh install.sh             install
#   sh install.sh upgrade     a newer version everywhere it is installed, then restart
#
# KARTA_VERSION=v<version> picks a version (without it, the newest full release),
# KARTA_BIN=/some/dir a folder.
set -eu

main() {
  repo=https://github.com/drjzlyan/karta/releases
  # Empty, except in packaging/test-install.sh.
  root=${KARTA_TEST_ROOT:-}
  unit=$root/etc/systemd/system/karta.service
  program=$root/usr/local/bin/karta
  bin=${KARTA_BIN:-$HOME/.local/bin}
  cargo_copy=$HOME/.cargo/bin/karta

  case "$*" in
    "") install_only ;;
    upgrade) upgrade ;;
    *) usage ;;
  esac
}

usage() { echo "usage: install.sh [upgrade]" >&2; exit 2; }

fail() { echo "karta: $1" >&2; exit 1; }

# ---- what is here ---------------------------------------------------------

not_from_homebrew() {
  found=$(command -v karta 2>/dev/null) || return 0
  case $(readlink -f "$found") in
    */Cellar/*) fail "Karta here came from Homebrew; use brew to upgrade or remove it" ;;
  esac
}

version_of() { "$1" --version 2>/dev/null | sed -n 's/^karta //p'; }

# The version the service runs, else the one you run; empty without Karta.
installed() {
  for copy in "$program" "$bin/karta" "$cargo_copy"; do
    if [ -x "$copy" ]; then version_of "$copy"; return; fi
  done
}

has_service() { [ -f "$unit" ]; }

# Is version $1 older than $2? 1.0.0-rc.2 is older than 1.0.0.
older() {
  [ "$1" != "$2" ] &&
    [ "$(printf '%s\n%s\n' "$1" "$2" | tr - '~' | sort -V | head -n 1)" = "$(echo "$1" | tr - '~')" ]
}

# ---- asking ---------------------------------------------------------------

tty_ok() { (: </dev/tty) 2>/dev/null; }

ask() {
  printf '%s ' "$1" >/dev/tty
  IFS= read -r answer </dev/tty || answer=
}

# ---- getting and placing the program --------------------------------------

# Downloads into $dir and checks it; changes nothing else.
download() {
  if [ -n "${KARTA_URL:-}" ]; then base=$KARTA_URL
  elif [ -n "${KARTA_VERSION:-}" ]; then base=$repo/download/$KARTA_VERSION
  else base=$repo/latest/download; fi

  case "$(uname -m)" in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) fail "no build for $(uname -m)" ;;
  esac
  case "$(uname -s)" in
    Linux) file=karta-$arch-unknown-linux-gnu.tar.gz ;;
    Darwin) fail "Karta doesn't support macOS yet. It needs Linux; Ubuntu is what we test." ;;
    *) fail "no build for $(uname -s)" ;;
  esac

  dir=$(mktemp -d)
  trap 'rm -rf "$dir"' EXIT
  echo "Downloading $file"
  if ! curl -fsSL "$base/$file" -o "$dir/$file"; then
    [ "$base" != "$repo/latest/download" ] ||
      fail "could not download the newest full release (there may be none yet); copy the command from https://github.com/drjzlyan/karta#install"
    fail "download failed: $base/$file"
  fi
  curl -fsSL "$base/$file.sha256" -o "$dir/$file.sha256" || fail "no checksum for $file"
  (
    cd "$dir"
    if command -v sha256sum >/dev/null; then sha256sum -c "$file.sha256" >/dev/null
    else shasum -a 256 -c "$file.sha256" >/dev/null; fi
  ) || fail "checksum does not match"
  tar xzf "$dir/$file" -C "$dir"
}

place() {
  mkdir -p "$bin"
  install -m 755 "$dir/karta" "$bin/karta"
  echo "Installed $("$bin/karta" --version) in $bin"
}

# Every other copy, so that an old one can't be the one that runs.
place_others() {
  if [ -x "$cargo_copy" ] && [ "$cargo_copy" != "$bin/karta" ]; then
    install -m 755 "$dir/karta" "$cargo_copy"
  fi
  if [ -x "$program" ]; then sudo install -m 755 "$dir/karta" "$program"; fi
}

next_step() {
  case ":$PATH:" in *":$bin:"*) echo "Next: karta onboard" ;; *) echo "Next: $bin/karta onboard   (add $bin to your PATH)" ;; esac
}

# ---- the service ----------------------------------------------------------

stays_up() {
  for _ in 1 2; do
    sleep "${KARTA_TEST_WAIT:-5}"
    systemctl is-active --quiet karta || return 1
  done
}

restart_service() {
  has_service || return 0
  echo "Restarting Karta and checking that it stays up"
  if ! sudo systemctl restart karta || ! stays_up; then
    sudo journalctl -u karta -n 15 --no-pager -o cat || true
    fail "Karta didn't stay up; see the lines above. The new version stays installed"
  fi
  echo "Karta is running"
}

# ---- the actions ----------------------------------------------------------

install_only() {
  not_from_homebrew
  download
  place
  next_step
}

upgrade() {
  not_from_homebrew
  old=$(installed)
  download
  new=$(version_of "$dir/karta")
  [ -n "$new" ] || fail "the downloaded program doesn't run here"
  if [ -z "$old" ]; then place; next_step; return; fi
  if [ "$old" = "$new" ]; then echo "Karta $new is installed already"; return; fi
  if older "$new" "$old"; then
    tty_ok || fail "this would go back from $old to $new; name the version with KARTA_VERSION"
    ask "This goes back from $old to $new. Continue? [y/N]"
    case $answer in y | Y | yes) ;; *) fail "nothing was changed" ;; esac
  fi
  echo "Upgrading $old → $new"
  place
  place_others
  restart_service
}

# Everything is in a function, so a cut-off download runs nothing.
main "$@"
