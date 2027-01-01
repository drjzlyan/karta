#!/bin/sh
# Runs install.sh against real systemd, systemd-creds and AppArmor, and removes
# Karta from this machine again. Only for a CI machine that is thrown away.
#
#   packaging/test-install-real.sh target/debug/karta
set -eu
[ "${CI:-}" = true ] || { echo "error: this changes the machine; it only runs in CI" >&2; exit 1; }
karta=$(readlink -f "$1")
cd "$(dirname "$0")/.."
unset KARTA_HOME KARTA_VERSION
unit=/etc/systemd/system/karta.service
cred=/etc/karta/vault-key.cred
armor=/etc/apparmor.d/karta-bwrap
k=$HOME/.local/bin/karta

fail() { echo "FAIL: $1" >&2; exit 1; }
gone() { for p in "$@"; do [ ! -e "$p" ] || fail "still there: $p"; done; }

dir=$(mktemp -d)
file=karta-$(uname -m)-unknown-linux-gnu.tar.gz
cp "$karta" "$dir/karta"
(cd "$dir" && tar czf "$file" karta && sha256sum "$file" >"$file.sha256")
export KARTA_URL="file://$dir"

# What `karta onboard` leaves, without a model provider.
set_up() {
  sh install.sh </dev/null
  "$k" init
  echo made-up-value | "$k" secret add test
  sudo install -m 755 "$k" /usr/local/bin/karta
  sudo install -m 644 crates/karta-onboard/src/steps/karta-bwrap.apparmor "$armor"
  sudo apparmor_parser -r "$armor"
  sudo install -d -m 755 /etc/karta
  sudo systemd-creds encrypt --name=karta-vault-key "$HOME/.karta/vault.key" "$cred"
  rm "$HOME/.karta/vault.key"
  printf '[Service]\nUser=%s\nEnvironment=KARTA_HOME=%s\nLoadCredentialEncrypted=karta-vault-key:%s\nExecStart=/bin/sleep 600\n\n[Install]\nWantedBy=multi-user.target\n' \
    "$(id -un)" "$HOME/.karta" "$cred" | sudo tee "$unit" >/dev/null
  sudo systemctl daemon-reload
  sudo systemctl enable --now karta
}

removed() {
  gone "$unit" "$cred" "$armor" /usr/local/bin/karta "$k"
  ! systemctl is-active --quiet karta || fail "the service still runs"
}

set_up
setsid -w sh install.sh reinstall </dev/null
systemctl is-active --quiet karta || fail "not running after reinstall"

setsid -w sh install.sh uninstall --keep-data </dev/null
removed
KARTA_HOME=$HOME/.karta "$karta" secret list | grep -q test || fail "the kept data doesn't open"

rm -rf "$HOME/.karta"
set_up
printf 'delete\n' | script -qec 'sh install.sh uninstall' /dev/null
removed
gone "$HOME/.karta"
echo "install.sh works on this machine"
