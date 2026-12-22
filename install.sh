#!/bin/sh
# Installs karta: curl -fsSL https://raw.githubusercontent.com/drjzlyan/karta/main/install.sh | sh
# KARTA_VERSION=v0.1.0 picks a version, KARTA_BIN=/some/dir a folder.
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
    Darwin) file=karta-$arch-apple-darwin.tar.gz ;;
    *) fail "no build for $(uname -s)" ;;
  esac

  dir=$(mktemp -d)
  trap 'rm -rf "$dir"' EXIT
  echo "Downloading $file"
  curl -fsSL "$base/$file" -o "$dir/$file" || fail "download failed: $base/$file"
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
