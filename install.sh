#!/bin/sh
# Install the gqlcli agent skill into one or more AI coding-agent harnesses.
#
#   curl -fsSL https://raw.githubusercontent.com/galachad/gqlcli/main/install.sh | sh
#   curl -fsSL .../install.sh | sh -s -- --agent claude --dry-run
#
# Or from a clone:  ./install.sh --project
#
# POSIX sh. See --help.

set -eu

REPO_URL="https://github.com/galachad/gqlcli"
REPO_TARBALL="https://codeload.github.com/galachad/gqlcli/tar.gz/main"
SKILL_NAME="gqlcli"

usage() {
  cat <<'USAGE'
Install the gqlcli agent skill for AI coding-agent harnesses.

Usage: install.sh [options]

  --agent NAME     Target harness (repeatable): claude, codex, cursor,
                   gemini, opencode, copilot, agents, all.
                   Default: auto-detect installed harnesses; if none are
                   found, install to the shared ~/.agents/skills (or
                   .agents/skills with --project).
  --global         User-level install (default).
  --project        Project-level install (git root if inside a repo, else cwd).
  --dir DIR        Project directory (implies --project).
  --copy           Copy files instead of creating a symlink.
  --with-binary    Also install the gqlcli binary. Prefers a prebuilt
                   GitHub Release asset for this OS/arch (Linux musl,
                   macOS universal, Windows), then falls back to
                   `cargo install --git https://github.com/galachad/gqlcli`.
                   Skipped if gqlcli is already on PATH.
                   Override the install dir with GQLCLI_BIN_DIR
                   (default: ~/.local/bin); pin a version with GQLCLI_VERSION.
  --uninstall      Remove this skill from the selected targets (does not
                   remove other skills). With --with-binary, also removes
                   a binary previously installed into GQLCLI_BIN_DIR
                   and runs `cargo uninstall gqlcli` if cargo is on PATH.
  --dry-run        Print actions without changing anything.
  -h, --help       Show this help.

Examples:
  curl -fsSL https://raw.githubusercontent.com/galachad/gqlcli/main/install.sh | sh
  ./install.sh --agent claude --agent cursor --global
  ./install.sh --project --agent all
  ./install.sh --uninstall --agent claude
USAGE
}

# --- options -----------------------------------------------------------------

opt_scope="global"
opt_copy=0
opt_dry=0
opt_uninstall=0
opt_binary=0
opt_dir=""
# space-separated requested agents (empty = auto)
opt_agents=""

while [ $# -gt 0 ]; do
  case "$1" in
    --agent)
      [ $# -ge 2 ] || { printf 'error: %s requires an argument\n' "$1" >&2; exit 2; }
      opt_agents="$opt_agents $2"
      shift 2
      ;;
    --agent=*)
      opt_agents="$opt_agents ${1#--agent=}"
      shift
      ;;
    --global)
      opt_scope="global"
      shift
      ;;
    --project)
      opt_scope="project"
      shift
      ;;
    --dir)
      [ $# -ge 2 ] || { printf 'error: %s requires an argument\n' "$1" >&2; exit 2; }
      opt_dir="$2"
      opt_scope="project"
      shift 2
      ;;
    --dir=*)
      opt_dir="${1#--dir=}"
      opt_scope="project"
      shift
      ;;
    --copy)
      opt_copy=1
      shift
      ;;
    --with-binary)
      opt_binary=1
      shift
      ;;
    --uninstall)
      opt_uninstall=1
      shift
      ;;
    --dry-run)
      opt_dry=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    --)
      shift
      break
      ;;
    -*)
      printf 'error: unknown option %s (try --help)\n' "$1" >&2
      exit 2
      ;;
    *)
      printf 'error: unexpected argument %s (try --help)\n' "$1" >&2
      exit 2
      ;;
  esac
done

# --- helpers -----------------------------------------------------------------

log() { printf '%s\n' "$*"; }
err() { printf 'error: %s\n' "$*" >&2; }

have_cmd() { command -v "$1" >/dev/null 2>&1; }

# Print a path relative to HOME when possible, for readable logs.
# The leading "~/" is a display prefix only; it is not expanded.
pretty() {
  _rest="${1#"$HOME"/}"
  if [ "$_rest" != "$1" ]; then
    printf '%s/%s\n' "~" "$_rest"
  else
    printf '%s\n' "$1"
  fi
}

run() {
  if [ "$opt_dry" -eq 1 ]; then
    printf 'dry-run: %s\n' "$*"
    return 0
  fi
  "$@"
}

# Canonical absolute path (no requirement that it exists).
abs_path() {
  _ap="$1"
  case "$_ap" in
    /*) ;;
    *) _ap="$(pwd)/$_ap" ;;
  esac
  printf '%s\n' "$_ap"
}

# Directory containing this script when invoked as a file (not when piped to sh).
# Override with GQLCLI_SCRIPT_DIR if $0 is unhelpful (e.g. some `sh -x script` forms).
script_dir() {
  if [ -n "${GQLCLI_SCRIPT_DIR:-}" ] && [ -d "$GQLCLI_SCRIPT_DIR" ]; then
    printf '%s\n' "$GQLCLI_SCRIPT_DIR"
    return 0
  fi
  _s=$0
  case "$_s" in
    sh|-|-sh|dash|bash|/bin/sh|/usr/bin/sh|/bin/bash) return 1 ;;
  esac
  if [ ! -f "$_s" ]; then
    return 1
  fi
  _d=$(dirname -- "$_s")
  CDPATH=''
  cd -- "$_d" && pwd
}

project_root() {
  if [ -n "$opt_dir" ]; then
    abs_path "$opt_dir"
    return
  fi
  if have_cmd git && git rev-parse --show-toplevel >/dev/null 2>&1; then
    git rev-parse --show-toplevel
    return
  fi
  pwd
}

# --- agent paths -------------------------------------------------------------
# Official locations (verified against each vendor's docs, Dec 2026):
#   claude:   ~/.claude/skills  and  .claude/skills
#             https://code.claude.com/docs/en/skills
#   codex:    ~/.agents/skills  and  .agents/skills
#             (legacy ~/.codex/skills is deprecated)
#             https://learn.chatgpt.com/docs/build-skills
#   cursor:   ~/.cursor/skills  and  .cursor/skills
#             (also reads ~/.agents/skills and .agents/skills)
#             https://cursor.com/docs/skills
#   gemini:   ~/.gemini/skills  and  .gemini/skills
#             (alias ~/.agents/skills and .agents/skills)
#             https://geminicli.com/docs/cli/creating-skills/
#   opencode: ~/.config/opencode/skills  and  .opencode/skills
#             https://opencode.ai/docs/skills
#   copilot:  ~/.copilot/skills  and  .github/skills
#             https://docs.github.com/en/copilot/concepts/customizations/agent-skills
#   agents:   ~/.agents/skills  and  .agents/skills  (shared Agent Skills path)

xdg_config() {
  if [ -n "${XDG_CONFIG_HOME:-}" ]; then
    printf '%s\n' "$XDG_CONFIG_HOME"
  else
    printf '%s\n' "$HOME/.config"
  fi
}

# Map a canonical agent id to its skill parent directory (no /gqlcli suffix).
skill_parent() {
  _id="$1"
  if [ "$opt_scope" = "global" ]; then
    case "$_id" in
      claude)   printf '%s\n' "$HOME/.claude/skills" ;;
      codex)    printf '%s\n' "$HOME/.agents/skills" ;;
      cursor)   printf '%s\n' "$HOME/.cursor/skills" ;;
      gemini)   printf '%s\n' "$HOME/.gemini/skills" ;;
      opencode) printf '%s\n' "$(xdg_config)/opencode/skills" ;;
      copilot)  printf '%s\n' "$HOME/.copilot/skills" ;;
      agents)   printf '%s\n' "$HOME/.agents/skills" ;;
      *) return 1 ;;
    esac
  else
    _root=$(project_root)
    case "$_id" in
      claude)   printf '%s\n' "$_root/.claude/skills" ;;
      codex)    printf '%s\n' "$_root/.agents/skills" ;;
      cursor)   printf '%s\n' "$_root/.cursor/skills" ;;
      gemini)   printf '%s\n' "$_root/.gemini/skills" ;;
      opencode) printf '%s\n' "$_root/.opencode/skills" ;;
      copilot)  printf '%s\n' "$_root/.github/skills" ;;
      agents)   printf '%s\n' "$_root/.agents/skills" ;;
      *) return 1 ;;
    esac
  fi
}

normalize_agent() {
  case "$1" in
    claude|claude-code) printf 'claude\n' ;;
    codex) printf 'codex\n' ;;
    cursor) printf 'cursor\n' ;;
    gemini|gemini-cli) printf 'gemini\n' ;;
    opencode) printf 'opencode\n' ;;
    copilot|github-copilot|gh-copilot) printf 'copilot\n' ;;
    agents|agent) printf 'agents\n' ;;
    all) printf 'all\n' ;;
    *) return 1 ;;
  esac
}

detect_agent() {
  case "$1" in
    claude)   have_cmd claude  || [ -d "$HOME/.claude" ] ;;
    codex)    have_cmd codex   || [ -d "$HOME/.codex" ] ;;
    cursor)   have_cmd cursor  || have_cmd cursor-agent || [ -d "$HOME/.cursor" ] ;;
    gemini)   have_cmd gemini  || [ -d "$HOME/.gemini" ] ;;
    opencode) have_cmd opencode || [ -d "$(xdg_config)/opencode" ] ;;
    copilot)  have_cmd copilot || [ -d "$HOME/.copilot" ] ;;
    agents)   [ -d "$HOME/.agents" ] ;;
    *) return 1 ;;
  esac
}

# Append id to $selected if not already present.
add_selected() {
  _id="$1"
  case " $selected " in
    *" $_id "*) ;;
    *) selected="$selected $_id" ;;
  esac
}

# --- resolve agent list ------------------------------------------------------

ALL_AGENTS="claude codex cursor gemini opencode copilot agents"

selected=""
want_all=0
if [ -z "$(printf '%s' "$opt_agents" | tr -d ' ')" ]; then
  for _id in claude codex cursor gemini opencode copilot; do
    if detect_agent "$_id"; then
      add_selected "$_id"
    fi
  done
  if [ -z "$(printf '%s' "$selected" | tr -d ' ')" ]; then
    add_selected agents
    log "No coding-agent harness detected; installing to the shared $( [ "$opt_scope" = global ] && pretty "$HOME/.agents/skills" || printf '.agents/skills' ) path."
    log "Pass --agent claude|codex|cursor|gemini|opencode|copilot|all to target a harness explicitly."
  fi
else
  for _raw in $opt_agents; do
    if ! _id=$(normalize_agent "$_raw"); then
      err "unknown agent '$_raw' (expected claude, codex, cursor, gemini, opencode, copilot, agents, or all)"
      exit 2
    fi
    if [ "$_id" = "all" ]; then
      want_all=1
    else
      add_selected "$_id"
    fi
  done
  if [ "$want_all" -eq 1 ]; then
    selected=""
    for _id in $ALL_AGENTS; do
      add_selected "$_id"
    done
  fi
fi

# Deduplicate destinations (codex and agents share ~/.agents/skills).
# We still report both agent names, but only install once per path.

# --- locate skill source -----------------------------------------------------

cleanup() {
  if [ -n "${TMP_SKILL:-}" ] && [ -d "${TMP_SKILL:-}" ]; then
    rm -rf "$TMP_SKILL"
  fi
  if [ -n "${TMP_BIN:-}" ] && [ -d "${TMP_BIN:-}" ]; then
    rm -rf "$TMP_BIN"
  fi
}
TMP_SKILL=""
TMP_BIN=""
trap cleanup EXIT

SRC=""
if _sd=$(script_dir) 2>/dev/null; then
  if [ -f "$_sd/skills/$SKILL_NAME/SKILL.md" ]; then
    SRC="$_sd/skills/$SKILL_NAME"
  fi
fi

need_download=0
if [ -z "$SRC" ]; then
  need_download=1
fi

if [ "$need_download" -eq 1 ] && [ "$opt_uninstall" -eq 0 ]; then
  if [ "$opt_dry" -eq 1 ]; then
    log "dry-run: would download $SKILL_NAME skill from $REPO_URL"
    SRC="/nonexistent/skills/$SKILL_NAME"
  else
    have_cmd curl || { err "curl is required to download the skill"; exit 2; }
    have_cmd tar  || { err "tar is required to unpack the skill"; exit 2; }
    if ! TMP_SKILL=$(mktemp -d 2>/dev/null); then
      TMP_SKILL="${TMPDIR:-/tmp}/gqlcli-skill.$$"
      mkdir -p "$TMP_SKILL"
    fi
    log "Downloading skill from $REPO_URL ..."
    if ! curl -fsSL "$REPO_TARBALL" | tar -xz -C "$TMP_SKILL"; then
      err "failed to download $REPO_TARBALL"
      exit 2
    fi
    # tarball root is <repo>-<ref>/
    _found=""
    for _f in "$TMP_SKILL"/*/skills/"$SKILL_NAME"/SKILL.md; do
      if [ -f "$_f" ]; then
        _found=$_f
        break
      fi
    done
    if [ -z "$_found" ]; then
      err "downloaded archive did not contain skills/$SKILL_NAME/SKILL.md"
      exit 2
    fi
    SRC=$(dirname -- "$_found")
    # Temp extract is deleted on exit, so we must copy, not symlink.
    opt_copy=1
  fi
fi

is_our_skill() {
  _md="$1/SKILL.md"
  [ -f "$_md" ] || return 1
  # YAML frontmatter name: gqlcli (allow optional quotes/spaces)
  grep -q '^name:[[:space:]]*['\''"]*gqlcli['\''"]*[[:space:]]*$' "$_md"
}

# --- install / uninstall one destination -------------------------------------

install_one() {
  _parent="$1"
  _dest="$_parent/$SKILL_NAME"
  _pretty=$(pretty "$_dest")

  if [ "$opt_uninstall" -eq 1 ]; then
    if [ ! -e "$_dest" ] && [ ! -L "$_dest" ]; then
      log "skip (not installed): $_pretty"
      return 0
    fi
    if [ -e "$_dest" ] && [ ! -L "$_dest" ] && [ -d "$_dest" ]; then
      if ! is_our_skill "$_dest"; then
        err "refusing to remove $_pretty: it is not the gqlcli skill"
        return 1
      fi
    fi
    run rm -rf "$_dest"
    log "removed $_pretty"
    return 0
  fi

  # Already a symlink to the same source.
  if [ -L "$_dest" ] && [ "$opt_copy" -eq 0 ] && [ -n "$SRC" ] && [ "$SRC" != "/nonexistent/skills/$SKILL_NAME" ]; then
    _cur=$(cd -- "$_dest" && pwd -P)
    _want=$(cd -- "$SRC" && pwd -P)
    if [ "$_cur" = "$_want" ]; then
      log "already installed (symlink): $_pretty"
      return 0
    fi
  fi

  if [ -e "$_dest" ] || [ -L "$_dest" ]; then
    if [ -d "$_dest" ] && [ ! -L "$_dest" ] && ! is_our_skill "$_dest"; then
      err "refusing to overwrite $_pretty: existing directory is not the gqlcli skill"
      return 1
    fi
    if [ ! -d "$_dest" ] && [ ! -L "$_dest" ]; then
      err "refusing to overwrite $_pretty: not a directory"
      return 1
    fi
    # Replace our previous install.
    run rm -rf "$_dest"
  fi

  run mkdir -p "$_parent"

  if [ "$opt_copy" -eq 1 ] || [ ! -d "$SRC" ]; then
    if [ "$opt_dry" -eq 1 ]; then
      log "dry-run: copy skill -> $_pretty"
    else
      # Portable recursive copy without cp -a (not POSIX).
      mkdir -p "$_dest"
      # Copy all files from SRC into dest, preserving structure.
      if have_cmd cp && cp -R "$SRC/." "$_dest/" 2>/dev/null; then
        :
      else
        # Fallback: SKILL.md only if cp -R is unavailable.
        cp "$SRC/SKILL.md" "$_dest/SKILL.md"
      fi
      log "installed (copy) $_pretty"
    fi
  else
    if [ "$opt_dry" -eq 1 ]; then
      log "dry-run: ln -s $(pretty "$SRC") -> $_pretty"
    else
      ln -s "$SRC" "$_dest"
      log "installed (symlink) $_pretty"
    fi
  fi
}

# --- binary ------------------------------------------------------------------

bin_dir() {
  if [ -n "${GQLCLI_BIN_DIR:-}" ]; then
    printf '%s\n' "$GQLCLI_BIN_DIR"
  else
    printf '%s\n' "$HOME/.local/bin"
  fi
}

# Release target token for this machine (Linux: static musl; macOS: universal).
release_target() {
  _os=$(uname -s)
  _arch=$(uname -m)
  case "$_arch" in
    x86_64|amd64) _arch=x86_64 ;;
    aarch64|arm64) _arch=aarch64 ;;
    *) return 1 ;;
  esac
  case "$_os" in
    Linux)
      printf '%s\n' "${_arch}-unknown-linux-musl"
      ;;
    Darwin)
      printf '%s\n' "universal-apple-darwin"
      ;;
    MINGW*|MSYS*|CYGWIN*)
      printf '%s\n' "${_arch}-pc-windows-msvc"
      ;;
    *)
      return 1
      ;;
  esac
}

latest_release_tag() {
  if [ -n "${GQLCLI_VERSION:-}" ]; then
    _v=$GQLCLI_VERSION
    case "$_v" in
      v*) printf '%s\n' "$_v" ;;
      *) printf 'v%s\n' "$_v" ;;
    esac
    return 0
  fi
  have_cmd curl || return 1
  _url=$(curl -fsSL -o /dev/null -w '%{url_effective}' "$REPO_URL/releases/latest") || return 1
  _tag=${_url##*/}
  case "$_tag" in
    v*) printf '%s\n' "$_tag" ;;
    *) return 1 ;;
  esac
}

verify_sha256() {
  _file=$1
  _dir=$(dirname -- "$_file")
  _base=$(basename -- "$_file")
  if have_cmd sha256sum; then
    (cd "$_dir" && sha256sum -c "${_base}.sha256")
  elif have_cmd shasum; then
    (cd "$_dir" && shasum -a 256 -c "${_base}.sha256")
  else
    log "warning: no sha256sum/shasum; skipping checksum verification of $_base"
    return 0
  fi
}

install_prebuilt() {
  _target=$1
  _dest=$2
  have_cmd curl || return 1
  _tag=$(latest_release_tag) || return 1
  _ver=${_tag#v}
  case "$_target" in
    *windows*) _asset="gqlcli-${_ver}-${_target}.zip" ;;
    *)         _asset="gqlcli-${_ver}-${_target}.tar.gz" ;;
  esac
  _base="$REPO_URL/releases/download/${_tag}"
  if ! TMP_BIN=$(mktemp -d 2>/dev/null); then
    TMP_BIN="${TMPDIR:-/tmp}/gqlcli-bin.$$"
    mkdir -p "$TMP_BIN"
  fi
  log "Downloading $_asset ..."
  if ! curl -fsSL -o "$TMP_BIN/$_asset" "$_base/$_asset"; then
    return 1
  fi
  if curl -fsSL -o "$TMP_BIN/${_asset}.sha256" "$_base/${_asset}.sha256"; then
    if ! verify_sha256 "$TMP_BIN/$_asset"; then
      err "checksum mismatch for $_asset"
      return 1
    fi
  else
    log "warning: no checksum file for $_asset; skipping verification"
  fi
  case "$_asset" in
    *.zip)
      if have_cmd unzip; then
        unzip -q "$TMP_BIN/$_asset" -d "$TMP_BIN"
      else
        PYTHON=python3
        command -v python3 >/dev/null 2>&1 || PYTHON=python
        command -v "$PYTHON" >/dev/null 2>&1 || return 1
        "$PYTHON" - "$TMP_BIN/$_asset" "$TMP_BIN" <<'PY'
import sys, zipfile
zipfile.ZipFile(sys.argv[1]).extractall(sys.argv[2])
PY
      fi
      ;;
    *)
      have_cmd tar || return 1
      tar -xzf "$TMP_BIN/$_asset" -C "$TMP_BIN"
      ;;
  esac
  _bin=""
  for _cand in \
    "$TMP_BIN/gqlcli-${_ver}-${_target}/gqlcli" \
    "$TMP_BIN/gqlcli-${_ver}-${_target}/gqlcli.exe"
  do
    if [ -f "$_cand" ]; then
      _bin=$_cand
      break
    fi
  done
  if [ -z "$_bin" ]; then
    err "archive $_asset did not contain the gqlcli binary"
    return 1
  fi
  case "$_bin" in
    *.exe) _installed="$_dest/gqlcli.exe" ;;
    *)     _installed="$_dest/gqlcli" ;;
  esac
  mkdir -p "$_dest"
  cp "$_bin" "$_installed"
  chmod +x "$_installed" 2>/dev/null || true
  log "installed $(pretty "$_installed") ($_tag, $_target)"
  case ":$PATH:" in
    *":$_dest:"*) ;;
    *)
      log "Tip: add $(pretty "$_dest") to PATH, e.g. export PATH=\"\$HOME/.local/bin:\$PATH\""
      ;;
  esac
  return 0
}

install_binary() {
  _dest=$(bin_dir)
  if [ "$opt_uninstall" -eq 1 ]; then
    _removed=0
    for _f in "$_dest/gqlcli" "$_dest/gqlcli.exe"; do
      if [ -f "$_f" ]; then
        run rm -f "$_f"
        log "removed $(pretty "$_f")"
        _removed=1
      fi
    done
    if have_cmd cargo; then
      run cargo uninstall gqlcli
      log "ran cargo uninstall gqlcli"
    elif [ "$_removed" -eq 0 ]; then
      log "skip binary uninstall: no binary in $(pretty "$_dest") and cargo not on PATH"
    fi
    return 0
  fi
  if have_cmd gqlcli; then
    log "gqlcli already on PATH: $(gqlcli --version 2>/dev/null || printf 'gqlcli')"
    return 0
  fi

  _target=""
  if _target=$(release_target); then
    :
  else
    _target=""
  fi

  if [ "$opt_dry" -eq 1 ]; then
    if [ -n "$_target" ]; then
      log "dry-run: would download prebuilt gqlcli ($_target) from $REPO_URL/releases into $(pretty "$_dest")"
    fi
    log "dry-run: cargo install --git $REPO_URL  (fallback if no prebuilt asset matches)"
    return 0
  fi

  if [ -n "$_target" ]; then
    log "Trying prebuilt binary ($_target) from $REPO_URL/releases ..."
    if install_prebuilt "$_target" "$_dest"; then
      return 0
    fi
    log "No matching prebuilt asset; falling back to cargo install"
  fi

  if ! have_cmd cargo; then
    err "could not download a prebuilt binary and cargo is not on PATH"
    err "install Rust from https://rustup.rs, or download a release from $REPO_URL/releases"
    return 1
  fi
  log "Installing gqlcli with cargo install --git $REPO_URL ..."
  run cargo install --git "$REPO_URL"
}

# --- main --------------------------------------------------------------------

if [ -z "${HOME:-}" ]; then
  err "HOME is not set"
  exit 2
fi

if [ "$opt_scope" = "project" ]; then
  _pr=$(project_root)
  if [ ! -d "$_pr" ]; then
    err "project directory does not exist: $_pr"
    exit 2
  fi
  log "Project root: $(pretty "$_pr")"
fi

ok=0
fail=0
# Track unique destinations.
done_paths=""
for _id in $selected; do
  _parent=$(skill_parent "$_id") || continue
  case " $done_paths " in
    *" $_parent "*)
      log "$_id: already covered by $(pretty "$_parent")"
      continue
      ;;
  esac
  done_paths="$done_paths $_parent"
  log "$_id: $(pretty "$_parent")"
  if install_one "$_parent"; then
    ok=$((ok + 1))
  else
    fail=$((fail + 1))
  fi
done

if [ "$opt_binary" -eq 1 ]; then
  if install_binary; then
    :
  else
    fail=$((fail + 1))
  fi
fi

if [ "$fail" -ne 0 ]; then
  err "finished with $fail error(s), $ok dest(s) ok"
  exit 1
fi

if [ "$opt_uninstall" -eq 1 ]; then
  log "Done. Removed the gqlcli skill from $ok location(s)."
else
  log "Done. Installed the gqlcli skill to $ok location(s)."
  if [ "$opt_binary" -eq 0 ] && ! have_cmd gqlcli; then
    log "Tip: gqlcli is not on PATH. Re-run with --with-binary to fetch a prebuilt binary, or:"
    log "  cargo install --git $REPO_URL"
  fi
fi
