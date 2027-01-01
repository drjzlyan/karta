#!/bin/sh
# Runs every action of install.sh against a temporary folder, with stand-ins for
# sudo, systemctl and the other system commands, so nothing here is touched.
# Linux only; on a Mac: packaging/linux.sh sh packaging/test-install.sh
#
#   packaging/test-install.sh          all tests
#   packaging/test-install.sh NAME     one
cd "$(dirname "$0")/.." || exit 1
script_under_test=$PWD/install.sh
path_before=$PATH

# ---- the machine ----------------------------------------------------------

stub() { { echo '#!/bin/sh'; echo "T='$T'"; cat; } >"$T/stubs/$1"; chmod +x "$T/stubs/$1"; }

setup() {
  T=$(mktemp -d)
  log=$T/log
  : >"$log"
  export HOME="$T/home" KARTA_BIN="$T/home/.local/bin" KARTA_TEST_ROOT="$T/root" KARTA_TEST_WAIT=0
  unset KARTA_HOME KARTA_VERSION KARTA_URL
  mkdir -p "$HOME" "$T/stubs" "$KARTA_TEST_ROOT/etc/systemd/system" "$KARTA_TEST_ROOT/usr/local/bin"
  unit=$KARTA_TEST_ROOT/etc/systemd/system/karta.service
  program=$KARTA_TEST_ROOT/usr/local/bin/karta
  export PATH="$T/stubs:$path_before"
  for name in ufw tailscale apparmor_parser journalctl; do
    stub $name <<'X'
echo "$(basename "$0") $*" >>"$T/log"
[ ! -f "$T/$(basename "$0").out" ] || cat "$T/$(basename "$0").out"
X
  done
  stub sudo <<'X'
echo "sudo $*" >>"$T/log"
[ ! -f "$T/sudo.fail" ] || ! echo "$*" | grep -qF "$(cat "$T/sudo.fail")" || exit 1
exec "$@"
X
  stub systemctl <<'X'
echo "systemctl $*" >>"$T/log"
case "$1" in
  is-active) [ ! -f "$T/inactive" ] ;;
  show) cat "$T/mainpid" 2>/dev/null || echo 0 ;;
esac
X
  stub pgrep <<'X'
cat "$T/pids" 2>/dev/null
X
  stub systemd-creds <<'X'
echo "systemd-creds $*" >>"$T/log"
cat "$T/sealed-key" 2>/dev/null
X
}

# A program that says it is this version.
karta_stub() {
  cat >"$1" <<X
#!/bin/sh
[ "\${1:-}" != --version ] || { echo "karta $2"; exit 0; }
echo "karta \$*" >>'$log'
[ "\${1:-}" != secret ] || [ "\$(cat "\$KARTA_HOME/vault.key" 2>/dev/null)" = the-key ]
X
  chmod +x "$1"
}

release() {
  mkdir -p "$T/release/$1"
  karta_stub "$T/release/$1/karta" "$1"
  file=karta-$(uname -m)-unknown-linux-gnu.tar.gz
  (cd "$T/release/$1" && tar czf "$file" karta && sha256sum "$file" >"$file.sha256")
  export KARTA_URL="file://$T/release/$1"
}

# Karta as a service, as `karta onboard` leaves it.
installed_service() {
  mkdir -p "$KARTA_BIN"
  karta_stub "$KARTA_BIN/karta" "$1"
  karta_stub "$program" "$1"
  printf '[Service]\nUser=%s\nEnvironment=KARTA_HOME=%s\nExecStart=%s run\n' "$(id -un)" "$HOME/.karta" "$program" >"$unit"
}

# ---- running it -----------------------------------------------------------

# Without a terminal.
run() { out=$(setsid -w sh "$script_under_test" "$@" 2>&1 </dev/null); status=$?; }

# With one: the first argument is what gets typed.
run_tty() {
  typed=$1; shift
  out=$(printf '%b' "$typed" | setsid -w script -qec "sh '$script_under_test' $*" /dev/null 2>&1); status=$?
}

fails() { echo "    $*"; printf '%s\n' "$out" | sed 's/^/    | /'; sed 's/^/    log: /' "$log"; exit 1; }
ok() { [ "$status" = 0 ] || fails "exit status $status"; }
refused() { [ "$status" != 0 ] || fails "should have failed"; }
says() { case $out in *"$1"*) ;; *) fails "does not say: $1" ;; esac; }
did() { grep -qF -- "$1" "$log" || fails "did not run: $1"; }
didnt() { ! grep -qF -- "$1" "$log" || fails "ran: $1"; }
version_is() { [ "$("$1" --version)" = "karta $2" ] || fails "$1 is not $2"; }

# ---- tests ----------------------------------------------------------------

no_karta_installs() {
  release 1.0.0; run; ok
  version_is "$KARTA_BIN/karta" 1.0.0
  didnt sudo
}

plain_without_terminal_replaces_only_own_copy() {
  installed_service 1.0.0; release 1.1.0; run; ok
  version_is "$KARTA_BIN/karta" 1.1.0
  version_is "$program" 1.0.0
  didnt sudo
}

upgrade_replaces_both_and_restarts() {
  installed_service 1.0.0; release 1.1.0; run upgrade; ok
  version_is "$KARTA_BIN/karta" 1.1.0
  version_is "$program" 1.1.0
  says "1.0.0 → 1.1.0"
  did "systemctl restart karta"
}

upgrade_replaces_a_copy_from_cargo() {
  installed_service 1.0.0; mkdir -p "$HOME/.cargo/bin"; karta_stub "$HOME/.cargo/bin/karta" 1.0.0
  release 1.1.0; run upgrade; ok
  version_is "$HOME/.cargo/bin/karta" 1.1.0
}

upgrade_to_a_full_release_from_its_candidate() {
  installed_service 1.0.0-rc.2; release 1.0.0; run upgrade; ok
  version_is "$program" 1.0.0
}

upgrade_same_version_does_nothing() {
  installed_service 1.0.0; release 1.0.0; run upgrade; ok
  says "already"
  didnt restart
}

older_version_refused_without_terminal() {
  installed_service 1.0.0; release 1.0.0-rc.9; run upgrade; refused
  version_is "$program" 1.0.0
  version_is "$KARTA_BIN/karta" 1.0.0
}

older_version_installed_after_yes() {
  installed_service 1.1.0; release 1.0.0; run_tty 'y\n' upgrade; ok
  version_is "$program" 1.0.0
}

upgrade_that_does_not_stay_up_shows_log() {
  installed_service 1.0.0; : >"$T/inactive"; release 1.1.0; run upgrade; refused
  did "journalctl -u karta"
}

failed_download_changes_nothing() {
  installed_service 1.0.0; export KARTA_URL="file://$T/nowhere"; run upgrade; refused
  version_is "$program" 1.0.0
  didnt sudo
}

unknown_word_exits_2() {
  release 1.0.0; run remove-it
  [ "$status" = 2 ] || fails "exit status $status"
  [ ! -e "$KARTA_BIN/karta" ] || fails "installed anyway"
}

homebrew_copy_is_left_alone() {
  mkdir -p "$T/brew/Cellar/karta/bin"; karta_stub "$T/brew/Cellar/karta/bin/karta" 1.0.0
  ln -s "$T/brew/Cellar/karta/bin/karta" "$T/stubs/karta"
  release 1.1.0; run upgrade; refused
  says brew
  version_is "$T/brew/Cellar/karta/bin/karta" 1.0.0
}

# ---------------------------------------------------------------------------

all=$(sed -n 's/^\([a-z0-9_]*\)() {$/\1/p' "packaging/test-install.sh" |
  sed -n '/^no_karta_installs$/,$p')
failed=0 ran=0
for t in ${1:-$all}; do
  (setup; trap 'rm -rf "$T"' EXIT; $t)
  result=$?
  ran=$((ran + 1))
  [ $result = 0 ] && echo "ok    $t" || { echo "FAIL  $t"; failed=$((failed + 1)); }
done
echo "$ran tests, $failed failed"
[ $failed = 0 ]
