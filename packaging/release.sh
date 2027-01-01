#!/usr/bin/env bash
# Releases Karta. Owner only: it uses your `gh` login to merge and to tag.
#
#   packaging/release.sh          the next test release (0.2.0-rc.1 → 0.2.0-rc.2)
#   packaging/release.sh 0.2.0    this version; without a dash it's a full
#                                 release, which also updates Homebrew
#
# If it stops half-way, run it again with the same version: it carries on.
set -euo pipefail
cd "$(dirname "$0")/.."
say() { printf '\n> %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }
version_in() { sed -n 's/^version = "\(.*\)"/\1/p' | head -1; }
tagged() { [ -n "$(git ls-remote --tags origin "refs/tags/v$1")" ]; }

[ -z "$(git status --porcelain)" ] || die "commit or stash your changes first"
git fetch -q --prune origin
old=$(git show origin/main:Cargo.toml | version_in)
if [ $# -gt 0 ]; then new=${1#v}
elif ! tagged "$old"; then new=$old # merged last time, but not tagged
elif [[ $old =~ ^(.*-rc\.)([0-9]+)$ ]]; then new=${BASH_REMATCH[1]}$((BASH_REMATCH[2] + 1))
elif [[ $old =~ ^([0-9]+\.[0-9]+\.)([0-9]+)$ ]]; then new=${BASH_REMATCH[1]}$((BASH_REMATCH[2] + 1))-rc.1
else die "can't work out what follows $old; name the version"; fi
[[ $new =~ ^[0-9]+\.[0-9]+\.[0-9]+(-rc\.[0-9]+)?$ ]] || die "not a version: $new"
tag=v$new

if [[ $new != *-* ]]; then
  ! git show origin/main:README.md | grep -q "only test releases" ||
    die "the README still says that there are only test releases; change its install section first"
  read -r -p "Full release $tag, which also updates Homebrew. Type the version to go on: " typed
  [ "${typed#v}" = "$new" ] || die "stopped"
fi

if tagged "$new"; then
  say "$tag is already tagged; watching its build"
else
  if [ "$old" != "$new" ]; then
    branch=chore/release-$new
    if [ -z "$(git ls-remote --heads origin "$branch")" ]; then
      say "$old → $new"
      git switch -q -C "$branch" origin/main
      OLD=$old NEW=$new perl -pi -e 's/^version = "\Q$ENV{OLD}\E"/version = "$ENV{NEW}"/' Cargo.toml
      OLD=$old NEW=$new perl -pi -e 's/KARTA_VERSION=v\Q$ENV{OLD}\E(?![\w.-])/KARTA_VERSION=v$ENV{NEW}/g' README.md
      cargo update --quiet --workspace --offline
      git commit -qam "chore: release $tag"
      git push -q -u origin "$branch"
    fi
    pr=$(gh pr list --head "$branch" --state open --json number -q '.[0].number // ""')
    if [ -z "$pr" ]; then
      gh pr create --base main --head "$branch" --title "chore: release $tag" --body "Sets the version to $new."
      pr=$(gh pr view "$branch" --json number -q .number)
    fi
    # Merging bypasses the review rule, and would bypass failed checks too, so
    # each one is looked at here, for exactly the commit that gets merged.
    say "waiting for the checks of pull request $pr"
    head=$(gh pr view "$pr" --json headRefOid -q .headRefOid)
    for try in $(seq 1 120); do
      checks=$(gh pr checks "$pr" --json name,bucket -q '.[] | .name + "=" + .bucket' 2>/dev/null || true)
      ! grep -qE '=(fail|cancel)$' <<<"$checks" || die "a check failed: gh pr checks $pr"
      passed=0
      for c in lint test standards; do ! grep -qx "$c=pass" <<<"$checks" || passed=$((passed + 1)); done
      [ $passed -lt 3 ] || break
      [ "$try" -lt 120 ] || die "the checks are taking too long; run this again later"
      sleep "${POLL:-10}"
    done
    # GitHub sometimes reports an error although it merged, so ask afterwards.
    gh pr merge "$pr" --squash --admin --match-head-commit "$head" --body "" || true
    [ "$(gh pr view "$pr" --json state -q .state)" = MERGED ] || die "pull request $pr was not merged"
    git fetch -q --prune origin
  fi
  commit=$(git rev-parse origin/main)
  [ "$(git show "$commit:Cargo.toml" | version_in)" = "$new" ] || die "main is not at $new"
  say "tagging $tag"
  git tag -f -a "$tag" -m "Karta $tag" "$commit" >/dev/null
  git push -q origin "refs/tags/$tag"
fi
git switch -q main && git merge -q --ff-only origin/main
git branch -q -D "chore/release-$new" 2>/dev/null || true

say "building (often 10 to 20 minutes)"
run=""
for _ in $(seq 1 30); do
  run=$(gh run list --workflow Release --branch "$tag" --limit 1 --json databaseId -q '.[0].databaseId // ""')
  [ -z "$run" ] || break
  sleep "${POLL:-10}"
done
[ -n "$run" ] || die "the build did not start"
# GitHub adds this note a little after the run has ended.
no_machine() {
  for _ in 1 2 3 4 5 6; do
    [[ $(gh run view "$run") != *"not acquired by Runner"* ]] || return 0
    sleep "${POLL:-10}"
  done
  return 1
}
for try in 1 2 3; do
  # Watching also ends when the network drops, so look again a few times.
  for look in $(seq 1 20); do
    gh run watch "$run" --exit-status --interval 30 >/dev/null 2>&1 || true
    [ "$(gh run view "$run" --json status -q .status || true)" != completed ] || break
    [ "$look" -lt 20 ] || die "lost sight of the build; run this again"
    sleep "${POLL:-10}"
  done
  [ "$(gh run view "$run" --json conclusion -q .conclusion)" != success ] || break
  # Only a missing machine is worth another try; a real failure isn't.
  { [ $try -lt 3 ] && no_machine; } || die "the build failed: gh run view $run"
  say "GitHub had no free machine; trying again"
  gh run rerun "$run" --failed
  sleep "${POLL:-10}"
done

say "checking the published files"
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
gh release download "$tag" -D "$dir"
(cd "$dir" && [ "$(ls karta-*.tar.gz | wc -l)" -eq 2 ] && shasum -a 256 -c karta-*.sha256)
if [ "$(uname -s)" = Linux ]; then
  packaging/check-install.sh --strict
else
  # The installer only runs on Linux, so GitHub checks it.
  say "checking the install command on GitHub"
  url=$(gh workflow run readme.yml --ref main)
  check=${url##*/}
  [ -n "$check" ] || die "$tag is published, but look at its install check yourself: gh run list --workflow readme.yml"
  # As above, watching can end early.
  for look in $(seq 1 20); do
    gh run watch "$check" --exit-status --interval 10 >/dev/null 2>&1 || true
    [ "$(gh run view "$check" --json status -q .status || true)" != completed ] || break
    [ "$look" -lt 20 ] || die "lost sight of the install check: gh run view $check"
    sleep "${POLL:-10}"
  done
  [ "$(gh run view "$check" --json conclusion -q .conclusion)" = success ] || die "the install check failed: gh run view $check"
fi
say "$tag is out"
gh release view "$tag" --json url -q .url
