#!/bin/sh
# Exercise install.sh in a throwaway HOME for each harness.
set -eu

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
INSTALL="$ROOT/install.sh"
# agents we advertise, plus the shared path
AGENTS="claude codex cursor gemini opencode copilot agents"

fail=0
pass=0
assert() {
  # assert MSG CMD...
  _msg=$1
  shift
  if "$@"; then
    pass=$((pass + 1))
  else
    printf 'FAIL: %s\n' "$_msg" >&2
    fail=$((fail + 1))
  fi
}

assert_file() {
  _msg=$1
  _path=$2
  if [ -f "$_path" ] && grep -q '^name: gqlcli$' "$_path"; then
    pass=$((pass + 1))
  else
    printf 'FAIL: %s (%s)\n' "$_msg" "$_path" >&2
    fail=$((fail + 1))
  fi
}

assert_missing() {
  _msg=$1
  _path=$2
  if [ ! -e "$_path" ] && [ ! -L "$_path" ]; then
    pass=$((pass + 1))
  else
    printf 'FAIL: %s still exists: %s\n' "$_msg" "$_path" >&2
    fail=$((fail + 1))
  fi
}

# Map agent -> relative parent under HOME (global) or project root
global_parent() {
  case "$1" in
    claude)   printf '.claude/skills\n' ;;
    codex)    printf '.agents/skills\n' ;;
    cursor)   printf '.cursor/skills\n' ;;
    gemini)   printf '.gemini/skills\n' ;;
    opencode) printf '.config/opencode/skills\n' ;;
    copilot)  printf '.copilot/skills\n' ;;
    agents)   printf '.agents/skills\n' ;;
  esac
}

project_parent() {
  case "$1" in
    claude)   printf '.claude/skills\n' ;;
    codex)    printf '.agents/skills\n' ;;
    cursor)   printf '.cursor/skills\n' ;;
    gemini)   printf '.gemini/skills\n' ;;
    opencode) printf '.opencode/skills\n' ;;
    copilot)  printf '.github/skills\n' ;;
    agents)   printf '.agents/skills\n' ;;
  esac
}

WORK=$(mktemp -d "${TMPDIR:-/tmp}/gqlcli-install-test.XXXXXX")
export HOME="$WORK/home"
# Harness paths derive from HOME; a CI-provided XDG_CONFIG_HOME would point elsewhere.
unset XDG_CONFIG_HOME
mkdir -p "$HOME"
# Isolate from the real user's tools so auto-detect tests are predictable
# when we want them to be. Default PATH keeps system commands (sh, mkdir).
printf 'Using HOME=%s\n' "$HOME"

echo "=== dry-run per agent (global) ==="
for a in $AGENTS; do
  out=$("$INSTALL" --agent "$a" --global --dry-run)
  printf '%s\n' "$out" | grep -q "dry-run:" || { printf 'FAIL: %s dry-run had no dry-run: lines\n' "$a" >&2; fail=$((fail + 1)); continue; }
  # must not create files
  parent="$HOME/$(global_parent "$a")"
  if [ -e "$parent/gqlcli" ]; then
    printf 'FAIL: %s dry-run created %s\n' "$a" "$parent/gqlcli" >&2
    fail=$((fail + 1))
  else
    pass=$((pass + 1))
    printf 'ok dry-run %s\n' "$a"
  fi
done

echo "=== install + idempotent + uninstall per agent (global) ==="
for a in $AGENTS; do
  "$INSTALL" --agent "$a" --global
  dest="$HOME/$(global_parent "$a")/gqlcli/SKILL.md"
  assert_file "install $a" "$dest"
  # leave a sibling file that must survive uninstall
  sibling="$HOME/$(global_parent "$a")/unrelated.txt"
  printf 'keep\n' > "$sibling"
  # idempotent second run
  "$INSTALL" --agent "$a" --global
  assert_file "reinstall $a" "$dest"
  "$INSTALL" --agent "$a" --global --uninstall
  assert_missing "uninstall $a" "$HOME/$(global_parent "$a")/gqlcli"
  if [ -f "$sibling" ]; then
    pass=$((pass + 1))
  else
    printf 'FAIL: uninstall %s removed sibling file\n' "$a" >&2
    fail=$((fail + 1))
  fi
  printf 'ok install/uninstall %s\n' "$a"
done

echo "=== project-level for each agent ==="
PROJ="$WORK/proj"
mkdir -p "$PROJ"
for a in $AGENTS; do
  "$INSTALL" --agent "$a" --project --dir "$PROJ"
  assert_file "project $a" "$PROJ/$(project_parent "$a")/gqlcli/SKILL.md"
  "$INSTALL" --agent "$a" --project --dir "$PROJ" --uninstall
  assert_missing "project uninstall $a" "$PROJ/$(project_parent "$a")/gqlcli"
done

echo "=== --agent all (global) ==="
# fresh home slice
HOME2="$WORK/home-all"
mkdir -p "$HOME2"
HOME="$HOME2" "$INSTALL" --agent all --global
for a in $AGENTS; do
  assert_file "all $a" "$HOME2/$(global_parent "$a")/gqlcli/SKILL.md"
done
# codex and agents share ~/.agents/skills — one directory, two names
# already asserted both paths (they are the same file)
HOME="$HOME2" "$INSTALL" --agent all --global --uninstall
for a in $AGENTS; do
  assert_missing "all uninstall $a" "$HOME2/$(global_parent "$a")/gqlcli"
done

echo "=== auto-detect claude via fake binary ==="
HOME3="$WORK/home-detect"
mkdir -p "$HOME3/bin"
printf '#!/bin/sh\nexit 0\n' > "$HOME3/bin/claude"
chmod +x "$HOME3/bin/claude"
# hide any real harness dirs in this HOME
HOME="$HOME3" PATH="$HOME3/bin:/usr/bin:/bin" "$INSTALL"
assert_file "auto-detect claude" "$HOME3/.claude/skills/gqlcli/SKILL.md"
# should not have installed cursor etc.
assert_missing "auto-detect did not install cursor" "$HOME3/.cursor/skills/gqlcli"

echo "=== refuse to overwrite an unrelated directory ==="
HOME4="$WORK/home-safe"
mkdir -p "$HOME4/.claude/skills/gqlcli"
printf 'not a skill\n' > "$HOME4/.claude/skills/gqlcli/NOTES.txt"
if HOME="$HOME4" "$INSTALL" --agent claude --global >/tmp/gqlcli-safe.out 2>/tmp/gqlcli-safe.err; then
  printf 'FAIL: overwrite of foreign directory succeeded\n' >&2
  fail=$((fail + 1))
else
  pass=$((pass + 1))
  grep -q "refusing to overwrite" /tmp/gqlcli-safe.err || printf '(note: stderr was %s)\n' "$(cat /tmp/gqlcli-safe.err)"
fi
# foreign file still there, no SKILL.md planted
assert "foreign NOTES.txt intact" test -f "$HOME4/.claude/skills/gqlcli/NOTES.txt"
assert_missing "did not plant SKILL.md over foreign dir" "$HOME4/.claude/skills/gqlcli/SKILL.md"

echo "=== --with-binary --dry-run (no cargo install) ==="
# If gqlcli is already on this box PATH, dry-run will say "already on PATH" — also fine.
# Hide any real gqlcli so we exercise the prebuilt + cargo-fallback dry-run path.
out=$(HOME="$HOME" PATH="/usr/bin:/bin" "$INSTALL" --agent agents --global --dry-run --with-binary)
if printf '%s\n' "$out" | grep -Eq 'cargo install --git|already on PATH'; then
  pass=$((pass + 1))
  printf 'ok with-binary dry-run fallback message\n'
else
  printf 'FAIL: --with-binary dry-run output:\n%s\n' "$out" >&2
  fail=$((fail + 1))
fi
if printf '%s\n' "$out" | grep -Eq 'would download prebuilt gqlcli \([^)]+\) from .*releases'; then
  pass=$((pass + 1))
  printf 'ok with-binary dry-run prebuilt target\n'
else
  printf 'FAIL: dry-run did not mention a prebuilt download:\n%s\n' "$out" >&2
  fail=$((fail + 1))
fi
# On this Linux host the prebuilt target should be the static musl archive.
if printf '%s\n' "$out" | grep -q 'x86_64-unknown-linux-musl'; then
  pass=$((pass + 1))
  printf 'ok with-binary dry-run linux musl target\n'
else
  printf 'FAIL: expected x86_64-unknown-linux-musl in:\n%s\n' "$out" >&2
  fail=$((fail + 1))
fi

echo "=== --copy ==="
HOME5="$WORK/home-copy"
mkdir -p "$HOME5"
HOME="$HOME5" "$INSTALL" --agent claude --global --copy
dest="$HOME5/.claude/skills/gqlcli"
assert_file "copy install" "$dest/SKILL.md"
if [ -L "$dest" ]; then
  printf 'FAIL: --copy produced a symlink\n' >&2
  fail=$((fail + 1))
else
  pass=$((pass + 1))
fi

echo
printf 'Passed: %s  Failed: %s\n' "$pass" "$fail"
if [ "$fail" -ne 0 ]; then
  exit 1
fi
# leave WORK for inspection? clean it
rm -rf "$WORK"
