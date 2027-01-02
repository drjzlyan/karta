#!/bin/sh
# Installs, upgrades and removes karta. The command is in the README: https://github.com/drjzlyan/karta#install
#
#   sh install.sh             install; with Karta there already, a menu
#   sh install.sh upgrade     a newer version everywhere it is installed, then restart
#   sh install.sh reinstall   the program and service again, keeping your data
#   sh install.sh reinstall --fresh
#   sh install.sh uninstall   remove Karta and your data; asks before deleting data
#   sh install.sh uninstall --keep-data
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
  cred=$root/etc/karta/vault-key.cred
  armor=$root/etc/apparmor.d/karta-bwrap
  # Ours, whatever the environment has under these names: they get deleted.
  dir='' work=''

  case "$*" in
    "") if { [ -n "$(installed)" ] || has_service; } && (mine) 2>/dev/null && tty_ok; then menu
      else install_only; fi ;;
    upgrade) upgrade ;;
    reinstall) reinstall ;;
    "reinstall --fresh") fresh ;;
    uninstall) uninstall 0 ;;
    "uninstall --keep-data") uninstall 1 ;;
    *) usage ;;
  esac
}

usage() { echo "usage: install.sh [upgrade | reinstall [--fresh] | uninstall [--keep-data]]" >&2; exit 2; }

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

unit_value() { [ ! -f "$unit" ] || sed -n "s|^$1=||p" "$unit" | head -n 1; }

# Only the user whose Karta it is may change it.
mine() {
  user=$(unit_value User)
  [ "$user" != root ] || fail "the Karta service here runs as root, which this script doesn't manage; nothing was changed"
  [ "$(id -u)" != 0 ] || fail "run this as your normal user, not as root; it uses sudo where it needs it"
  [ -z "$user" ] || [ "$user" = "$(id -un)" ] || fail "the Karta service here runs as $user; run this as $user"
}

# Is version $1 older than $2? 1.0.0-rc.2 is older than 1.0.0.
older() {
  [ "$1" != "$2" ] &&
    [ "$(printf '%s\n%s\n' "$1" "$2" | tr - '~' | sort -V | head -n 1)" = "$(echo "$1" | tr - '~')" ]
}

# ---- asking ---------------------------------------------------------------

tty_ok() { (: </dev/tty) 2>/dev/null; }

ask() {
  printf '%s ' "$1" >/dev/tty
  IFS= read -r answer </dev/tty || fail "no answer; nothing was changed"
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
  if [ -x "$program" ] || has_service; then sudo install -m 755 "$dir/karta" "$program"; fi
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

# ---- the owner's data -----------------------------------------------------

real() { (cd "$1" 2>/dev/null && pwd -P); }

# Is this /, your home folder, or a folder around it?
too_wide() {
  case "$(real "$HOME")/" in "${1%/}"/*) return 0 ;; esac
  return 1
}

# A setting of config.toml: setting <table, empty for the top> <name>
setting() {
  [ -f "$home/config.toml" ] || return 0
  awk -v table="$1" -v name="$2" '
    /^[[:space:]]*\[/ { here = $0; sub(/#.*/, "", here); gsub(/[][[:space:]]/, "", here); next }
    here == table && (at = index($0, "=")) {
      key = substr($0, 1, at - 1); gsub(/[[:space:]]/, "", key)
      if (key != name) next
      value = substr($0, at + 1); sub(/^[[:space:]]+/, "", value)
      quote = substr(value, 1, 1)
      if (quote == "\"" || quote == "\047") {
        value = substr(value, 2)
        if (at = index(value, quote)) value = substr(value, 1, at - 1)
      } else sub(/[[:space:]]*(#.*)?$/, "", value)
      print value
      exit
    }
  ' "$home/config.toml"
}

# Adds a folder to what will be deleted: the folder itself, and where it leads.
doomed() {
  if [ -L "$1" ]; then printf '%s\n%s\n' "$(real "$1")" "$1" >>"$list"
  else printf '%s\n' "$1" >>"$list"; fi
}

# Of a workspace outside the Karta folder, only what Karta made: it may hold your own files.
doomed_workspace() {
  w=$(real "$1") || return 0
  case "$w/" in "${home_real:-//}"/*) return 0 ;; esac
  if too_wide "$w"; then
    echo "Your workspace $1 is left alone: it is or holds your home folder. Look in it yourself."
    return 0
  fi
  for sub in agents projects skills memory retired-agents mcp.toml team.toml; do
    [ ! -e "$w/$sub" ] && [ ! -L "$w/$sub" ] || printf '%s\n' "$w/$sub" >>"$list"
  done
  printf '%s\n' "$w" >>"$emptied"
}

# Reads where everything is, before anything is removed.
find_data() {
  home=$(unit_value Environment=KARTA_HOME)
  home=${home:-${KARTA_HOME:-$HOME/.karta}}
  work=$(mktemp -d)
  trap 'rm -rf "$work" ${dir:+"$dir"}' EXIT
  list=$work/delete emptied=$work/emptied
  : >"$list"; : >"$emptied"

  listen=$(setting gateway listen); listen=${listen:-127.0.0.1:18080}
  port=$(setting gateway public_port); port=${port:-8080}
  old_ports=
  if [ -f "$home/state/previews.json" ]; then
    old_ports=$(tr -d '\n' <"$home/state/previews.json" | sed -n 's/.*"ports"[[:space:]]*:[[:space:]]*\[\([0-9, ]*\)\].*/\1/p' | tr , ' ')
  fi

  home_real=$(real "$home") || home_real=
  if [ -n "$home_real" ]; then
    ! too_wide "$home_real" || fail "the Karta folder is $home, which is or holds your home folder; nothing was changed"
    if [ -e "$home/config.toml" ] || [ -e "$home/vault.enc" ] || [ -e "$home/vault.key" ] || [ -d "$home/state" ]; then
      doomed "$home"
    else
      echo "$home doesn't look like Karta's folder, so it is left alone."
    fi
  fi

  workspace=$(setting "" workspace)
  case $workspace in
    "~") workspace=$HOME ;;
    "~/"*) workspace=$HOME/${workspace#??} ;;
  esac
  case $workspace in
    "") ;;
    /*) if [ -d "$workspace" ]; then doomed_workspace "$workspace"
        else echo "The workspace in config.toml, $workspace, isn't a folder here; nothing is deleted there."; fi ;;
    *) echo "Can't tell where the workspace in config.toml is ($workspace); nothing is deleted there." ;;
  esac
  [ "$(real "$HOME/karta-workspace")" = "$(real "${workspace:-/nowhere}")" ] || doomed_workspace "$HOME/karta-workspace"
}

confirm_delete() {
  [ -s "$list" ] || return 0
  tty_ok || fail "deleting your data needs a terminal, to type delete; nothing was changed"
  echo "This deletes, for good:"
  sed 's/^/  /' "$list"
  ask "Type delete to go on:"
  [ "$answer" = delete ] || fail "nothing was changed"
}

# Anything but the Karta folder first: its config.toml says where the rest is,
# so it stays until the rest is gone.
delete_data() {
  left=''
  for turn in workspace karta; do
    while IFS= read -r path; do
      is=workspace
      case $path in "$home" | "$home_real") is=karta ;; esac
      [ "$is" = "$turn" ] || continue
      # Some programs, like Go, leave folders that can't be written to.
      [ -L "$path" ] || chmod -R u+rwX -- "$path" 2>/dev/null || true
      if ! rm -rf -- "$path"; then
        left=1
        # So that a second run still knows it for Karta's folder.
        [ "$is" != karta ] || mkdir -p "$path/state" || true
      fi
    done <"$list"
    [ -z "$left" ] || fail "some of your data couldn't be deleted (see above); fix that, then uninstall again"
  done
  while IFS= read -r path; do
    rmdir -- "$path" 2>/dev/null || [ ! -d "$path" ] ||
      echo "Left in your workspace $path: $(ls -A "$path" | tr '\n' ' ')"
  done <"$emptied"
}

# Until then the key may be only in memory, and the sealed one is about to go:
# a power cut would leave neither.
on_disk() {
  sync "$home/vault.key" "$home" || fail "your vault key may not be on the disk yet; nothing was changed"
}

opens_vault() { KARTA_HOME=$1 "$karta" secret list >/dev/null 2>&1; }

# The sealed key goes with /etc/karta. So before kept data is left behind, the
# plain key must be seen to open it.
unseal() {
  [ -f "$home/vault.enc" ] || return 0
  karta=''
  for copy in "$program" "$bin/karta" "$cargo_copy"; do
    if [ -x "$copy" ] && [ -n "$(version_of "$copy")" ]; then karta=$copy; break; fi
  done
  [ -n "$karta" ] || fail "there is no working karta program to check your vault key with; nothing was changed"
  if [ -s "$home/vault.key" ] && opens_vault "$home"; then on_disk; return; fi
  # Asked first: a sudo that fails must not look like "nothing is sealed".
  sudo true || fail "sudo didn't work; nothing was changed"
  sudo test -e "$cred" || fail "nothing here opens your vault, so it can't be kept usable; nothing was changed"
  echo "Your vault key is sealed. Writing it to $home/vault.key, so that your data stays readable"
  # Tried beside the vault first, so a stop half-way leaves no half a key.
  trial=$(mktemp -d "$home/.unseal.XXXXXX")
  trap 'rm -rf "$work" "$trial" ${dir:+"$dir"}' EXIT
  trap 'exit 1' HUP INT TERM
  cp "$home/vault.enc" "$trial/"
  [ ! -f "$home/config.toml" ] || cp "$home/config.toml" "$trial/"
  if ! (umask 077; sudo systemd-creds decrypt --name=karta-vault-key "$cred" - >"$trial/vault.key") ||
    [ ! -s "$trial/vault.key" ] || ! opens_vault "$trial"; then
    fail "the sealed vault key could not be unsealed, or it doesn't open your vault; nothing was changed"
  fi
  mv -f "$trial/vault.key" "$home/vault.key"
  rm -rf "$trial"
  on_disk
}

# ---- taking Karta off the machine -----------------------------------------

not_run_by_hand() {
  main_pid=$(systemctl show karta --property=MainPID --value 2>/dev/null) || main_pid=0
  for pid in $(pgrep -f 'karta run$' 2>/dev/null); do
    [ "$pid" = "$main_pid" ] || fail "stop the \`karta run\` that is running (process $pid), then run this again"
  done
}

# Does tailnet port $1 lead to Karta?
our_route() {
  sudo tailscale serve status 2>/dev/null | awk -v port="$1" -v to="http://$listen" '
    /^https:\/\// { url = $1; sub(/^https:\/\//, "", url); sub(/\/.*$/, "", url)
      p = 443; if (match(url, /:[0-9]+$/)) p = substr(url, RSTART + 1)
      here = (p == port); next }
    here && $NF == to { found = 1 }
    END { exit !found }'
}

remove_system() {
  if has_service; then sudo systemctl disable --now karta; fi
  if command -v tailscale >/dev/null; then
    if our_route "$port"; then sudo tailscale serve --https="$port" off; fi
    for old_port in $old_ports; do sudo tailscale serve --https="$old_port" off || true; done
  fi
  if command -v ufw >/dev/null; then
    sudo ufw delete allow in on tailscale0 to any port "$port" proto tcp || true
  fi
  if [ -f "$armor" ]; then
    sudo apparmor_parser -R "$armor" || true
    sudo rm -f "$armor"
  fi
  sudo rm -rf "$root/etc/karta"
  if [ -e "$program" ]; then sudo rm -f "$program"; fi
  rm -f "$bin/karta"
  if [ -e "$cargo_copy" ]; then
    "$HOME/.cargo/bin/cargo" uninstall karta-cli >/dev/null 2>&1 || rm -f "$cargo_copy"
  fi
  # Last of these: it says where the data is, should this have to run again.
  if has_service; then
    sudo rm -f "$unit"
    sudo systemctl daemon-reload
  fi
}

# ---- the actions ----------------------------------------------------------

# uninstall <1 to keep the data, else 0>
uninstall() {
  not_from_homebrew
  mine
  find_data
  if [ -z "$(installed)" ] && ! has_service && [ ! -s "$list" ]; then
    echo "Karta isn't installed here"
    return 0
  fi
  not_run_by_hand
  if [ "$1" = 1 ]; then unseal; else confirm_delete; fi
  remove_system
  if [ "$1" = 1 ]; then echo "Your data is still in $home"; else delete_data; fi
  echo "Karta is removed. Still there: your Telegram bots (delete them with @BotFather),"
  echo "Tailscale (where your user may stay its operator), Chrome and bubblewrap."
}

install_only() {
  not_from_homebrew
  download
  place
  next_step
}

# Downloads, and stops if that program can't be what the owner wants.
fetch() {
  old=$(installed)
  download
  new=$(version_of "$dir/karta")
  [ -n "$new" ] || fail "the downloaded program doesn't run here"
}

not_by_mistake_older() {
  [ -n "$old" ] && older "$new" "$old" || return 0
  tty_ok || fail "this would go back from $old to $new; name the version with KARTA_VERSION"
  ask "This goes back from $old to $new. Continue? [y/N]"
  case $answer in y | Y | yes) ;; *) fail "nothing was changed" ;; esac
}

replace() {
  place
  place_others
  restart_service
}

upgrade() {
  not_from_homebrew
  mine
  fetch
  if [ -z "$old" ] && ! has_service; then place; next_step; return; fi
  if [ "$old" = "$new" ]; then echo "Karta $new is installed already"; return; fi
  not_by_mistake_older
  echo "Upgrading ${old:-a program that is missing or broken} → $new"
  replace
}

reinstall() {
  not_from_homebrew
  mine
  fetch
  not_by_mistake_older
  place
  place_others
  if ! has_service; then next_step; return; fi
  # Writes the service file again, as a first setup does, also if it is broken now.
  if ! tty_ok; then restart_service
  else
    (restart_service) || echo "Writing the service file again"
    home=$(unit_value Environment=KARTA_HOME)
    [ -z "$home" ] || export KARTA_HOME="$home"
    "$bin/karta" onboard service </dev/tty
  fi
}

# Everything goes and comes back new. Downloaded first: a failure leaves things as they are.
fresh() {
  not_from_homebrew
  mine
  tty_ok || fail "starting from scratch needs a terminal; nothing was changed"
  fetch
  uninstall 0
  unset KARTA_HOME
  place
  "$bin/karta" onboard </dev/tty
}

menu() {
  not_from_homebrew
  have=$(installed)
  echo "Karta ${have:-(without its program)} is installed."
  [ -z "${KARTA_VERSION:-}" ] || echo "This would install ${KARTA_VERSION#v}."
  echo "  1) Upgrade                    (Enter)"
  echo "  2) Reinstall, keep my data"
  echo "  3) Reinstall from scratch     deletes your data"
  echo "  4) Uninstall                  asks whether to keep your data"
  echo "  q) Quit"
  while :; do
    ask "Choose:"
    case $answer in
      "" | 1) upgrade ;;
      2) reinstall ;;
      3) fresh ;;
      4)
        ask "Keep your agents, keys and memory? [Y/n]"
        case $answer in
          "" | y | Y | yes) uninstall 1 ;;
          n | N | no) uninstall 0 ;;
          *) fail "nothing was changed" ;;
        esac
        ;;
      q) ;;
      *) echo "Type 1 to 4, or q"; continue ;;
    esac
    return 0
  done
}

# Everything is in a function, so a cut-off download runs nothing.
main "$@"
