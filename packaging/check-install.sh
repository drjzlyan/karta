#!/bin/sh
# Runs the install command from the README, exactly as it is written there, and
# then this folder's install.sh.
#
#   packaging/check-install.sh            a version that is about to be released may be missing
#   packaging/check-install.sh --strict   it must be there
set -eu
cd "$(dirname "$0")/.."
fail() { echo "error: $1" >&2; exit 1; }

command=$(grep -m1 'install\.sh | .*sh$' README.md) || fail "no install command in the README"
version=$(printf '%s\n' "$command" | sed -n 's/.*KARTA_VERSION=v\([^ ]*\).*/\1/p')

[ -z "$version" ] || grep -qxF "version = \"$version\"" Cargo.toml || fail "the README names $version, Cargo.toml doesn't"

# The release's own pull request names a version that doesn't exist yet.
if [ "${1:-}" != --strict ] && [ -n "$version" ]; then
  file=https://github.com/drjzlyan/karta/releases/download/v$version/karta-x86_64-unknown-linux-gnu.tar.gz.sha256
  if [ "$(curl -sL -o /dev/null -w '%{http_code}' "$file")" = 404 ]; then
    echo "::notice::$version isn't published yet"
    exit 0
  fi
fi

dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
check() {
  echo "$1"
  rm -rf "${dir:?}/bin"
  # Without a terminal: on a machine with Karta, the script must ask nothing.
  env -u KARTA_VERSION -u KARTA_URL HOME="$dir" KARTA_BIN="$dir/bin" setsid -w sh -c "$1" || fail "the command failed"
  # A failed download can hide behind the pipe, so look at the result.
  [ -x "$dir/bin/karta" ] || fail "nothing was installed"
  got=$("$dir/bin/karta" --version)
  [ -z "$version" ] || [ "$got" = "karta $version" ] || fail "installed $got, not $version"
}
check "$command"
# That one downloads install.sh from main. This is the one in this folder.
check "${version:+KARTA_VERSION=v$version }sh ./install.sh"
echo "The README installs $got"
