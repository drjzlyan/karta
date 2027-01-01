#!/bin/sh
# Installs karta. The command is in the README: https://github.com/drjzlyan/karta#install
# KARTA_VERSION=v<version> picks a version (without it, the newest full release),
# KARTA_BIN=/some/dir a folder.
set -eu

main() {
  repo=https://github.com/drjzlyan/karta/releases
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
  cd "$dir"
  if command -v sha256sum >/dev/null; then sha256sum -c "$file.sha256" >/dev/null || fail "checksum does not match"
  else shasum -a 256 -c "$file.sha256" >/dev/null || fail "checksum does not match"; fi
  tar xzf "$file"

  bin=${KARTA_BIN:-$HOME/.local/bin}
  mkdir -p "$bin"
  install -m 755 karta "$bin/karta"
  echo "Installed $("$bin/karta" --version) in $bin"
  case ":$PATH:" in *":$bin:"*) echo "Next: karta onboard" ;; *) echo "Next: $bin/karta onboard   (add $bin to your PATH)" ;; esac
}

fail() { echo "karta: $1" >&2; exit 1; }

# Everything is in a function, so a cut-off download runs nothing.
main
