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

# A machine with everything setup adds, and an owner's data.
full() {
  installed_service 1.0.0
  mkdir -p "$KARTA_TEST_ROOT/etc/karta" "$KARTA_TEST_ROOT/etc/apparmor.d" "$HOME/.karta/state" "$HOME/.karta/projects"
  cred=$KARTA_TEST_ROOT/etc/karta/vault-key.cred
  armor=$KARTA_TEST_ROOT/etc/apparmor.d/karta-bwrap
  : >"$cred"; : >"$armor"
  printf 'workspace = "~/.karta"\n\n[gateway]\nlisten = "127.0.0.1:19090"\npublic_port = 8443\n' >"$HOME/.karta/config.toml"
  echo '{"ports":[8100, 8101]}' >"$HOME/.karta/state/previews.json"
  echo secrets >"$HOME/.karta/vault.enc"
  echo the-key >"$HOME/.karta/vault.key"
  printf 'https://box.tail.ts.net:8443 (tailnet only)\n|-- / proxy http://127.0.0.1:19090\n' >"$T/tailscale.out"
}

gone() { for p in "$@"; do [ ! -e "$p" ] && [ ! -L "$p" ] || fails "still there: $p"; done; }
there() { for p in "$@"; do [ -e "$p" ] || fails "gone: $p"; done; }
untouched() { there "$unit" "$program" "$KARTA_BIN/karta" "$HOME/.karta/vault.enc"; didnt "systemctl disable"; }
in_order() {
  at=0
  for want in "$@"; do
    next=$(grep -nF -- "$want" "$log" | head -n 1 | cut -d: -f1)
    [ -n "$next" ] && [ "$next" -gt "$at" ] || fails "not in order: $want"
    at=$next
  done
}
uninstall_all() { run_tty 'delete\n' uninstall; }

uninstall_removes_everything() {
  full; uninstall_all; ok
  in_order "systemctl disable --now karta" "tailscale serve --https=8443 off" "tailscale serve --https=8100 off" \
    "tailscale serve --https=8101 off" "ufw delete allow in on tailscale0 to any port 8443 proto tcp" \
    "apparmor_parser -R" "systemctl daemon-reload"
  gone "$unit" "$cred" "$armor" "$program" "$KARTA_BIN/karta" "$HOME/.karta"
  says BotFather
}

wrong_word_deletes_nothing() {
  full; run_tty 'yes\n' uninstall; refused; untouched
}

no_terminal_refuses_to_delete() {
  full; run uninstall; refused; says "terminal"; untouched
}

others_route_stays() {
  full; printf 'https://box.tail.ts.net:8443 (tailnet only)\n|-- / proxy http://127.0.0.1:3000\n' >"$T/tailscale.out"
  rm "$HOME/.karta/state/previews.json"; uninstall_all; ok
  didnt "--https=8443 off"
}

outside_workspace_keeps_own_files() {
  full; w="$HOME/my work"; mkdir -p "$w/agents" "$w/projects" "$HOME/karta-workspace/memory"
  echo mine >"$w/notes.txt"
  printf "workspace = '~/my work'\n" >"$HOME/.karta/config.toml"
  uninstall_all; ok
  there "$w/notes.txt"
  gone "$w/agents" "$w/projects" "$HOME/karta-workspace" "$HOME/.karta"
}

workspace_written_in_full() {
  full; w="$T/srv/agents dir"; mkdir -p "$w/skills"
  printf 'workspace = "%s"\n' "$w" >"$HOME/.karta/config.toml"
  uninstall_all; ok
  gone "$w"
}

workspace_that_is_home_is_left_alone() {
  full; mkdir -p "$HOME/projects/mine"
  printf 'workspace = "~"\n' >"$HOME/.karta/config.toml"
  uninstall_all; ok
  there "$HOME/projects/mine"; gone "$HOME/.karta"
  says "left alone"
}

karta_home_that_is_home_is_refused() {
  full; sed -i "s|^Environment=.*|Environment=KARTA_HOME=$HOME|" "$unit"
  uninstall_all; refused; untouched
}

a_folder_that_isnt_kartas_is_left_alone() {
  installed_service 1.0.0; rm "$unit"; export KARTA_HOME="$T/photos"; mkdir -p "$KARTA_HOME"; echo x >"$KARTA_HOME/a.jpg"
  run uninstall; ok
  there "$KARTA_HOME/a.jpg"
}

other_users_service_refused() {
  full; sed -i 's/^User=.*/User=someoneelse/' "$unit"; uninstall_all; refused; says someoneelse; untouched
}

root_refused() {
  full; stub id <<'X'
[ "$1" = -u ] && echo 0 || /usr/bin/id "$@"
X
  uninstall_all; refused; says root; untouched
}

hand_run_refused() {
  full; echo 4242 >"$T/pids"; echo 17 >"$T/mainpid"; uninstall_all; refused; says "karta run"; untouched
}

services_own_process_is_not_a_hand_run() {
  full; echo 17 >"$T/pids"; echo 17 >"$T/mainpid"; uninstall_all; ok
}

failed_sudo_keeps_data_and_rerun_finishes() {
  full; echo "rm -rf $KARTA_TEST_ROOT/etc/karta" >"$T/sudo.fail"; uninstall_all; refused
  there "$HOME/.karta/vault.enc" "$unit"
  rm "$T/sudo.fail"; uninstall_all; ok
  gone "$HOME/.karta" "$unit" "$cred"
}

nothing_installed() {
  run uninstall; ok; says "isn't installed"
}

# The key only in systemd's credential, as `karta onboard seal` leaves it.
sealed() {
  full; rm "$HOME/.karta/vault.key"; echo "${1-the-key}" >"$T/sealed-key"
}

keep_data_leaves_home() {
  full; cp -R "$HOME/.karta" "$T/before"; run uninstall --keep-data; ok
  diff -r "$T/before" "$HOME/.karta" || fails "the data changed"
  gone "$unit" "$cred" "$armor" "$program" "$KARTA_BIN/karta"
}

keep_data_unseals() {
  sealed; run uninstall --keep-data; ok
  [ "$(cat "$HOME/.karta/vault.key")" = the-key ] || fails "no key"
  [ "$(stat -c %a "$HOME/.karta/vault.key")" = 600 ] || fails "others can read the key"
  gone "$cred" "$program"
}

unseal_failure_changes_nothing() {
  sealed; echo "systemd-creds decrypt" >"$T/sudo.fail"; run uninstall --keep-data; refused
  gone "$HOME/.karta/vault.key"; untouched; there "$cred"
}

empty_unsealed_key_changes_nothing() {
  sealed; : >"$T/sealed-key"; run uninstall --keep-data; refused
  gone "$HOME/.karta/vault.key"; untouched; there "$cred"
}

key_of_another_vault_changes_nothing() {
  sealed another-key; run uninstall --keep-data; refused
  gone "$HOME/.karta/vault.key"; untouched; there "$cred"
}

reinstall_same_version_rewrites_service() {
  full; release 1.0.0; run_tty '' reinstall; ok
  did "karta onboard service"
  there "$HOME/.karta/vault.enc" "$cred"
}

reinstall_without_terminal_only_restarts() {
  full; release 1.0.0; run reinstall; ok
  did "systemctl restart karta"; didnt "onboard"
}

fresh_wipes_then_onboards() {
  full; release 1.1.0; run_tty 'delete\n' reinstall --fresh; ok
  gone "$HOME/.karta" "$unit" "$cred" "$program"
  version_is "$KARTA_BIN/karta" 1.1.0
  in_order "systemctl daemon-reload" "karta onboard"
}

fresh_failed_download_changes_nothing() {
  full; export KARTA_URL="file://$T/nowhere"; run_tty 'delete\n' reinstall --fresh; refused; untouched
}

fresh_without_terminal_changes_nothing() {
  full; release 1.1.0; run reinstall --fresh; refused; untouched
}

# A machine with Karta, and the plain command.
menu() { full; release 1.1.0; run_tty "$1"; }

menu_enter_upgrades() { menu '\n'; ok; says "Reinstall from scratch"; version_is "$program" 1.1.0; }
menu_q_changes_nothing() { menu 'q\n'; ok; version_is "$KARTA_BIN/karta" 1.0.0; untouched; }
menu_2_reinstalls() { menu '2\n'; ok; did "karta onboard service"; }
menu_3_starts_from_scratch() { menu '3\ndelete\n'; ok; gone "$HOME/.karta"; did "karta onboard"; }
menu_4_keeps_data_unless_told() { menu '4\n\n'; ok; gone "$program"; there "$HOME/.karta/vault.enc"; }
menu_4_n_then_delete_removes_data() { menu '4\nn\ndelete\n'; ok; gone "$program" "$HOME/.karta"; }
menu_bad_choice_asks_again() { menu '9\nq\n'; ok; says "1 to 4"; untouched; }

sudo_failing_keeps_the_sealed_key() {
  sealed; echo "test" >"$T/sudo.fail"; run uninstall --keep-data; refused
  there "$cred"; untouched
}

interrupted_unseal_is_done_again() {
  sealed; : >"$HOME/.karta/vault.key"; run uninstall --keep-data; ok
  [ "$(cat "$HOME/.karta/vault.key")" = the-key ] || fails "no key"
}

wrong_plain_key_is_replaced_from_the_sealed_one() {
  sealed; echo stale >"$HOME/.karta/vault.key"; run uninstall --keep-data; ok
  [ "$(cat "$HOME/.karta/vault.key")" = the-key ] || fails "no key"
}

wrong_plain_key_without_a_sealed_one_changes_nothing() {
  full; rm "$cred"; echo stale >"$HOME/.karta/vault.key"; run uninstall --keep-data; refused; untouched
}

a_variable_called_dir_is_not_ours() {
  full; mkdir -p "$HOME/photos"; export dir="$HOME/photos"; run_tty 'no\n' uninstall; refused
  there "$HOME/photos"
}

upgrade_puts_back_a_missing_service_program() {
  installed_service 1.0.0; rm "$program"; release 1.1.0; run upgrade; ok
  version_is "$program" 1.1.0
}

upgrade_repairs_a_broken_service_program() {
  installed_service 1.0.0; echo 'exit 1' >"$program"; release 1.1.0; run upgrade; ok
  version_is "$program" 1.1.0; did "systemctl restart karta"
}

reinstall_goes_on_to_the_service_file_when_it_does_not_stay_up() {
  full; : >"$T/inactive"; release 1.0.0; run_tty '' reinstall; ok
  did "karta onboard service"
}

read_only_folders_are_deleted_too() {
  full; mkdir -p "$HOME/.karta/projects/mod/pkg"; : >"$HOME/.karta/projects/mod/pkg/f"
  chmod 500 "$HOME/.karta/projects/mod/pkg"; uninstall_all; ok
  gone "$HOME/.karta"
}

data_that_stays_can_be_deleted_by_a_second_run() {
  full; w="$T/srv/ws"; mkdir -p "$w/projects"
  printf 'workspace = "%s"\n' "$w" >"$HOME/.karta/config.toml"
  stub rm <<'X'
case "$*" in *"$T/srv/ws/projects"*) [ -f "$T/rm.works" ] || exit 1 ;; esac
exec /bin/rm "$@"
X
  uninstall_all; refused; there "$HOME/.karta/config.toml"
  : >"$T/rm.works"; uninstall_all; ok
  gone "$w" "$HOME/.karta"
}

root_service_gets_one_clear_answer() {
  full; sed -i 's/^User=.*/User=root/' "$unit"; run upgrade; refused
  says "runs as root"
  case $out in *"run this as root"*) fails "sends you in a circle" ;; esac
}

root_service_gets_no_menu() {
  full; sed -i 's/^User=.*/User=root/' "$unit"; release 1.1.0; run_tty ''; ok
  version_is "$KARTA_BIN/karta" 1.1.0
}

kartas_files_in_a_workspace_go_and_yours_are_named() {
  full; w="$HOME/ws"; mkdir -p "$w/agents" "$w/retired-agents"
  : >"$w/team.toml"; : >"$w/mcp.toml"; : >"$w/notes.txt"
  printf 'workspace = "%s"\n' "$w" >"$HOME/.karta/config.toml"
  uninstall_all; ok
  gone "$w/team.toml" "$w/mcp.toml" "$w/retired-agents"; there "$w/notes.txt"
  says "notes.txt"
}

settings_written_by_hand() {
  full; w="$T/srv/w"; mkdir -p "$w/agents"
  printf 'workspace="%s"  # mine\n[gateway] # web\nlisten="127.0.0.1:19090"\npublic_port=8443 # tailnet\n' "$w" >"$HOME/.karta/config.toml"
  uninstall_all; ok
  gone "$w"; did "tailscale serve --https=8443 off"; did "port 8443 proto"
}

kept_key_is_on_disk_before_anything_goes() {
  sealed; stub sync <<'X'
echo "sync $*" >>"$T/log"
X
  run uninstall --keep-data; ok
  in_order "sync $HOME/.karta/vault.key" "systemctl disable --now karta"
}

failing_sync_changes_nothing() {
  full; stub sync <<'X'
exit 1
X
  run uninstall --keep-data; refused; untouched; there "$cred"
}

root_without_a_service_just_installs() {
  mkdir -p "$KARTA_BIN"; karta_stub "$KARTA_BIN/karta" 1.0.0; release 1.1.0
  stub id <<'X'
[ "$1" = -u ] && echo 0 || /usr/bin/id "$@"
X
  run_tty ''; ok
  version_is "$KARTA_BIN/karta" 1.1.0
}

# ---------------------------------------------------------------------------

all=$(sed -n 's/^\([a-z0-9_]*\)() {.*/\1/p' "packaging/test-install.sh" |
  sed -n '/^no_karta_installs$/,$p' | grep -vxE 'full|gone|there|untouched|in_order|uninstall_all|sealed|menu')
failed=0 ran=0
for t in ${1:-$all}; do
  (setup; trap 'rm -rf "$T"' EXIT; $t)
  result=$?
  ran=$((ran + 1))
  [ $result = 0 ] && echo "ok    $t" || { echo "FAIL  $t"; failed=$((failed + 1)); }
done
echo "$ran tests, $failed failed"
[ $failed = 0 ]
