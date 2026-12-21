#!/usr/bin/env bash
# amux installer — one command from a fresh checkout to a running dashboard.
#
#   ./install.sh
#
# What it does, in order:
#   1. checks prerequisites (rust toolchain, tmux; herdr is optional) —
#      prompts before installing anything, never silently
#   2. compile Rust binaries from a pinned commit into private verified artifacts
#   3. installs the server, Rust CLI and validated Bash CLI into ~/.local/bin
#   4. writes + loads the launchd agents (macOS): com.amux.server-rs on
#      port 8824, and com.amux.server-rs-builder (auto-rebuild on new
#      commits). On other platforms it installs the binaries and prints an
#      honest "run it like this" instead of pretending to manage a service.
#   5. creates ~/.amux (the server mints its DB, TLS material and auth token
#      there on first boot), waits for /health, prints the dashboard URL.
#
# IDEMPOTENT: re-running rebuilds and upgrades the binaries + agents in
# place. It NEVER writes into existing ~/.amux data (DB, sessions, tokens).
# The one setting it adds is AMUX_REPO_DIR in ~/.amux/server.env, and only
# when server.env does not already set it.
# It also merges amux's five Claude lifecycle hooks into ~/.claude/settings.json,
# preserving unrelated settings and hooks, so status reporting is actually
# connected rather than merely copied to disk.
#
# Overridable (used by the e2e self-test to install against a throwaway
# prefix without touching the live service — and handy for parallel installs):
#   AMUX_HOME           data dir                  (default: ~/.amux)
#   AMUX_INSTALL_BIN    binary dir                (default: ~/.local/bin)
#   AMUX_RS_PORT        https port                (default: 8824)
#   AMUX_LAUNCHD_LABEL  launchd label             (default: com.amux.server-rs)
#   AMUX_LAUNCHD_DIR    plist dir                 (default: ~/Library/LaunchAgents)
#   AMUX_NO_BUILDER=1   skip the auto-rebuild agent
#   AMUX_ALLOW_NO_TMUX=1  install anyway without tmux (dashboard-only)
set -euo pipefail

BOLD=$'\033[1m' DIM=$'\033[2m' GREEN=$'\033[32m' YELLOW=$'\033[33m' RED=$'\033[31m' RESET=$'\033[0m'
say()  { echo "${GREEN}✓${RESET} $*"; }
warn() { echo "${YELLOW}!${RESET} $*"; }
die()  { echo "${RED}✗${RESET} $*" >&2; exit 1; }

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
AMUX_HOME="${AMUX_HOME:-$HOME/.amux}"
BIN_DIR="${AMUX_INSTALL_BIN:-$HOME/.local/bin}"
PORT="${AMUX_RS_PORT:-8824}"
LABEL="${AMUX_LAUNCHD_LABEL:-com.amux.server-rs}"
PLIST_DIR="${AMUX_LAUNCHD_DIR:-$HOME/Library/LaunchAgents}"
# ONE SHARED BUILD DIR, ENFORCED RATHER THAN CONVENED (AMUX-3667).
#
# CLAUDE.md mandates a single `~/.amux/rust-build-target` for every lane, with
# measured reasoning: per-session target trees put ~37 copies at 10-15 GB each
# on this volume and it hit 741 MB free. But the mandate was a CONVENTION — set
# an env var — and nothing enforced it. Measured 2026-08-24: 23 GB of debug
# artifacts in the checkout's own `target/`, gitignored so `git status` could
# not show it, and cargo silent because writing there is its default and
# correct behaviour.
#
# The installer writes `.cargo/config.toml` below so an ad-hoc `cargo test` with
# no env prefix lands in the shared dir anyway. `TARGET_DIR` must then agree
# with what cargo will actually do, or the existence checks after the build look
# in the wrong place: env beats config in cargo's precedence (verified
# empirically, not read off a doc), so this mirrors that order exactly.
SHARED_TARGET_DIR="$AMUX_HOME/rust-build-target"
TARGET_DIR="${CARGO_TARGET_DIR:-$SHARED_TARGET_DIR}"
# Resolve a relative target against the checkout before the build changes cwd.
case "$TARGET_DIR" in /*) ;; *) TARGET_DIR="$SCRIPT_DIR/$TARGET_DIR" ;; esac
OS="$(uname -s)"

echo "${BOLD}amux installer${RESET} (Rust server, port $PORT)"
echo ""

# ── 1. Prerequisites ────────────────────────────────────────────────────────
# rustup puts cargo in ~/.cargo/bin, which a fresh shell may not have yet.
export PATH="$HOME/.cargo/bin:$PATH"

if ! command -v cargo >/dev/null 2>&1; then
  warn "rust toolchain not found (cargo)."
  echo "  amux's server and CLI are Rust; the standard toolchain installer is rustup:"
  echo "      curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh"
  if [[ -t 0 ]]; then
    read -r -p "  Install rustup now? [y/N] " reply
    if [[ "$reply" == "y" || "$reply" == "Y" ]]; then
      curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
      export PATH="$HOME/.cargo/bin:$PATH"
      command -v cargo >/dev/null 2>&1 || die "rustup finished but cargo still not found — open a new shell and re-run ./install.sh"
    else
      die "cargo is required. Install rust, then re-run ./install.sh"
    fi
  else
    die "cargo is required and this shell is non-interactive — install rust (rustup), then re-run ./install.sh"
  fi
fi
say "rust toolchain: $(cargo --version)"

if command -v tmux >/dev/null 2>&1; then
  say "tmux: $(tmux -V)"
elif [[ "${AMUX_ALLOW_NO_TMUX:-}" == "1" ]]; then
  warn "tmux not found — continuing (AMUX_ALLOW_NO_TMUX=1). The dashboard will run, but worker sessions need tmux."
else
  warn "tmux not found — amux hosts worker sessions in tmux."
  if [[ "$OS" == "Darwin" ]]; then
    echo "  install it with:  brew install tmux"
  else
    echo "  install it with your package manager, e.g.:  sudo apt install tmux"
  fi
  die "install tmux and re-run ./install.sh (or AMUX_ALLOW_NO_TMUX=1 ./install.sh for a dashboard-only install)"
fi

if command -v herdr >/dev/null 2>&1; then
  say "herdr: found (optional backend for headless workers)"
else
  echo "  herdr: not found — optional. tmux is the default session backend;"
  echo "         install herdr later and set AMUX_HERDR_SESSION=1 per worker to use it."
fi

# ── 2. Build ────────────────────────────────────────────────────────────────
# Pin the build dir for EVERY cargo invocation in this checkout, not just this
# script's (AMUX-3667). Written rather than committed because cargo does not
# expand `~` in a config value, so the path has to be absolute and therefore
# machine-specific; `.gitignore` carries it so a stray copy can never bake one
# machine's home directory into the repo.
#
# `[build] target-dir` is the LOWEST precedence of the three, which is what
# makes it safe: `--target-dir` and `CARGO_TARGET_DIR` both still win, so the
# e2e HEAD-worktree build keeps its own dir (serve-head.sh exports it
# explicitly, AMUX-2961 — sharing the fleet's dir let worktree dep-info poison
# repo builds into silent no-ops) and CI keeps `$GITHUB_WORKSPACE/target`. What
# changes is only the case that had no answer before: a bare `cargo test` in
# the checkout with nothing set.
if [[ -n "${AMUX_NO_CARGO_CONFIG:-}" ]]; then
  say "cargo config: skipped (AMUX_NO_CARGO_CONFIG set)"
else
  mkdir -p "$SCRIPT_DIR/.cargo"
  cat > "$SCRIPT_DIR/.cargo/config.toml" <<EOF
# GENERATED by install.sh (AMUX-3667). Gitignored on purpose — the path is
# absolute and machine-specific. Re-run ./install.sh to regenerate.
#
# Lowest precedence of cargo's three: CARGO_TARGET_DIR and --target-dir still
# override it, which is what keeps the e2e worktree build and CI unaffected.
#
# incremental=false (FRONT-2, 2026-08-28): cargo's default parallelism (=
# nproc) correlated with repeated session crashes on one memory-constrained
# box in this fleet — every tmux session in a shared checkout lives in the
# same container, so a kill under memory pressure is not necessarily the
# build's own process; it can reap an unrelated session's Claude Code
# process as collateral. Measured the actual culprit rather than guessing:
# with incremental compilation on, a bare \`cargo check -p amux-server\`
# drove available memory to ~48MiB and crashed the session; with
# CARGO_INCREMENTAL=0, the identical check completed clean at ~195MiB
# available. Incremental trades memory for faster rebuilds by keeping extra
# state between runs — on a box this size that trade isn't affordable.
# Costs slower rebuilds everywhere, but that cost doesn't scale with fleet
# size the way serializing every lane's build would, so it applies
# unconditionally rather than behind a knob.
[build]
target-dir = "$SHARED_TARGET_DIR"
incremental = false
EOF
  # jobs cap: opt-in, NOT unconditional like incremental above. Cargo's
  # default (jobs = nproc) is correct almost everywhere in this fleet — one
  # constrained box needing jobs=1 does not mean every box should serialize.
  # The pre-commit hook runs `cargo check --workspace --all-targets` on
  # every commit across ~50 shared-checkout lanes; hardcoding jobs=1 here
  # would take that gate from N-way to 1-way parallelism for all of them on
  # boxes with no memory pressure at all — a permanent, fleet-wide cost to
  # fix a condition that exists on one box. Same shape this repo already
  # uses for other machine-specific policy constants (AMUX_HELPER_MODEL,
  # AMUX_OLLAMA_DEFAULT_MODEL, deviation D4): env-overridable, so a
  # constrained box sets it once (`AMUX_CARGO_JOBS=1 ./install.sh`) and
  # nobody else pays for it.
  if [[ -n "${AMUX_CARGO_JOBS:-}" ]]; then
    printf 'jobs = %s\n' "$AMUX_CARGO_JOBS" >> "$SCRIPT_DIR/.cargo/config.toml"
    say "cargo config: jobs capped at $AMUX_CARGO_JOBS (AMUX_CARGO_JOBS set)"
  fi
  # Test threads: a test binary runs one thread per core unless
  # RUST_TEST_THREADS says otherwise, and `-j` caps compile jobs only. On a Mac
  # shared by every worker, one plain `cargo test` took all 28 cores (cpu RCA
  # 2026-10-28: the amux lane at 1088% from a single test binary). Default 4,
  # AMUX_TEST_THREADS overrides, 0 keeps cargo's one per core. Not forced, so a
  # caller or CI that sets RUST_TEST_THREADS keeps its value. Written to the
  # checkout and to the amux home, whose config every worktree under it (land
  # gate, e2e, lane worktrees) reads; neither touches ~/.cargo.
  shared_block=""
  test_threads="${AMUX_TEST_THREADS:-4}"
  if [[ "$test_threads" != 0 ]]; then
    shared_block+=$'\n[env]\n'"RUST_TEST_THREADS = \"$test_threads\""$'\n'
    say "cargo config: tests run at most $test_threads threads (AMUX_TEST_THREADS=0 to lift)"
  fi
  # Dev-profile debug info: on macOS the dev profile's split-debuginfo is
  # "unpacked", so rustc keeps every codegen unit's .rcgu.o beside each test
  # binary for the debugger to read. The fleet's test builds left ~60,000 of them
  # an hour in the shared target (self RCA 20261028-143032), and the cleanup
  # tick's prune of them took 186-376s of its 450s budget and pushed other arms
  # out. debug = 0 keeps none (measured: a probe crate keeps 1 .rcgu.o by
  # default, 0 with debug = 0); a panic still names its file and line.
  # AMUX_CARGO_DEBUG sets another value (1, 2, "line-tables-only"); keep leaves
  # cargo's default. The deploy profile inherits release and is untouched.
  cargo_debug="${AMUX_CARGO_DEBUG:-0}"
  if [[ "$cargo_debug" != keep ]]; then
    case "$cargo_debug" in 0|1|2|true|false) ;; *) cargo_debug="\"$cargo_debug\"" ;; esac
    shared_block+=$'\n[profile.dev]\n'"debug = $cargo_debug"$'\n'
    say "cargo config: dev builds use debug = $cargo_debug (AMUX_CARGO_DEBUG=keep for cargo's default)"
  fi
  home_cargo="$AMUX_HOME/.cargo/config.toml"
  if [[ -n "$shared_block" ]]; then
    printf '%s' "$shared_block" >> "$SCRIPT_DIR/.cargo/config.toml"
    mkdir -p "$AMUX_HOME/.cargo"
    printf '# GENERATED by amux install.sh: read by cargo in every worktree under %s.\n%s' "$AMUX_HOME" "$shared_block" > "$home_cargo"
  elif [[ -f "$home_cargo" ]] && head -1 "$home_cargo" | grep -q '^# GENERATED by amux install.sh'; then
    # Nothing left to set: an earlier install's file would keep its settings.
    rm -f -- "$home_cargo"
    say "cargo config: removed the generated $home_cargo"
  fi
  say "cargo config: builds in this checkout target $SHARED_TARGET_DIR"
fi

echo ""
echo "Building committed Rust server + CLI with private publication artifacts …"
# The dependencies still share TARGET_DIR. Final compiler outputs and the
# publication candidates belong only to this invocation, never release/.
mkdir -p "$BIN_DIR"
INSTALL_ARTIFACT_DIR="$(mktemp -d "$BIN_DIR/.amux-rust-install.XXXXXX")"
cleanup_install_artifacts() { rm -rf -- "$INSTALL_ARTIFACT_DIR"; }
trap cleanup_install_artifacts EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
"$SCRIPT_DIR/scripts/build-install-from-head.sh" "$SCRIPT_DIR" "$TARGET_DIR" "$INSTALL_ARTIFACT_DIR"
python3 "$SCRIPT_DIR/scripts/install-artifact-manifest.py" verify "$INSTALL_ARTIFACT_DIR" "$INSTALL_ARTIFACT_DIR/manifest.json"
say "built server + CLI from pinned source"

# ── 3. Install binaries ─────────────────────────────────────────────────────
# Prepare and verify BOTH replacements before changing either live path. The
# second verification detects a source mutation during either copy as well.
mkdir "$INSTALL_ARTIFACT_DIR/publish"
install -m 0755 "$INSTALL_ARTIFACT_DIR/amux-server" "$INSTALL_ARTIFACT_DIR/publish/amux-server"
install -m 0755 "$INSTALL_ARTIFACT_DIR/amux-rs" "$INSTALL_ARTIFACT_DIR/publish/amux-rs"
python3 "$SCRIPT_DIR/scripts/install-artifact-manifest.py" publish "$INSTALL_ARTIFACT_DIR/publish" "$INSTALL_ARTIFACT_DIR/manifest.json" "$BIN_DIR"
say "installed $BIN_DIR/amux-server-rs"
say "installed $BIN_DIR/amux-rs"
"$SCRIPT_DIR/scripts/install-cli.sh" "$BIN_DIR"
case ":$PATH:" in
  *":$BIN_DIR:"*) ;;
  *) warn "$BIN_DIR is not on your PATH — add it to use amux-rs directly" ;;
esac

# ── 4. Data dir — created, never clobbered ──────────────────────────────────
# The server mints everything else itself on first boot: SQLite DB
# (amux.db), TLS material (tls/), and the shared bearer token (auth_token).
# Existing files are DATA and are never touched by an upgrade.
mkdir -p "$AMUX_HOME/logs"
say "data dir: $AMUX_HOME (existing data untouched)"

# THE SERVER MUST KNOW WHICH CHECKOUT IT CAME FROM. The binary lives in
# ~/.local/bin, outside the checkout, and launchd gives it no useful working
# directory, so without AMUX_REPO_DIR the Pull button, the deploy status in
# Settings and the "is the server current" invariant all found no checkout
# (cloud/desktop/bootstrap.sh already set it; this installer did not). The
# server loads server.env at startup. An existing value is the owner's and is
# left alone, even when it names a different checkout.
record_repo_dir() { # <server.env> <checkout>
  local f="$1" dir="$2"
  if [[ -f "$f" ]] && grep -qE '^[[:space:]]*(export[[:space:]]+)?AMUX_REPO_DIR=' "$f"; then
    say "AMUX_REPO_DIR already set in $f (left as is)"
    return 0
  fi
  mkdir -p "$(dirname "$f")"
  # server.env holds credentials: a new file is private to this user.
  [[ -e "$f" ]] || ( umask 077; : > "$f" )
  if [[ -s "$f" && -n "$(tail -c 1 "$f")" ]]; then printf '\n' >> "$f"; fi
  printf 'AMUX_REPO_DIR=%s\n' "$dir" >> "$f"
  say "recorded AMUX_REPO_DIR=$dir in $f (the checkout Pull from remote and the deploy status read)"
}
record_repo_dir "$AMUX_HOME/server.env" "$SCRIPT_DIR"

# Worker templates are CODE, not data: they ship with the checkout and an
# upgrade should carry new ones. They used to be found beside the installed
# amux-server.py, which was deleted with the Python server — after which
# templates_dir() resolved to nothing and `apply-template` answered "template
# not found" for every real id. Syncing them here is what makes that rung exist.
# Override with AMUX_TEMPLATES_DIR if you keep your own set.
if [[ -d "$SCRIPT_DIR/templates" ]]; then
  mkdir -p "$AMUX_HOME/templates"
  cp -R "$SCRIPT_DIR/templates/." "$AMUX_HOME/templates/"
  say "templates: $AMUX_HOME/templates ($(find "$AMUX_HOME/templates" -name template.json | wc -l | tr -d ' ') available)"
fi

# INSTALL A HOOK FROM THE COMMITTED BLOB, NOT THE WORKING TREE (AMUX-3682).
#
# Both hooks below said "installed from the repo, so the committed copy is
# authoritative" and then copied `$SCRIPT_DIR/...` — the WORKTREE. On a shared
# checkout somebody is nearly always mid-edit, so `./install.sh` shipped
# whatever uncommitted bytes happened to be on disk to the whole fleet.
#
# Measured 2026-08-24, two incidents on the same arc:
#   hooks.report_hook_matches_committed   08-20 06:18 -> 08-24 16:25  4d10h
#   hooks.shared_guard_matches_committed  08-20 06:51 -> 08-24 12:36  4d05h
# Both began within 32 minutes of each other, both ran uncommitted for four
# days, and both were resolved only when a DIFFERENT lane happened to commit
# that file for an unrelated reason. Nobody acted on the detector; it was
# reporting correctly the whole time.
#
# Reading HEAD makes the drift impossible rather than detected: there is no
# state in which the runtime hook is bytes nobody can review.
#
# NOT A SILENT SUBSTITUTION. If the worktree differs, say so — a lane that just
# edited a hook and ran install.sh must not be left believing their edit is
# live. And outside a git checkout (tarball, container image) fall back to the
# file, loudly, because there refusing would be worse than installing.
install_hook_from_head() {
  local rel="$1" dest="$2"
  local head_bytes="" src_ref=""
  # ORIGIN/MAIN FIRST, NOT HEAD. Installing committed bytes is right; taking
  # them from HEAD is not. graft-push never advances local HEAD, so on a shared
  # checkout HEAD lags origin by an unbounded amount and LOOKS authoritative
  # while doing it (~/.claude/CLAUDE.md says this outright: "HEAD: IS THE SAME
  # HAZARD AS THE WORKTREE AND HIDES IT BETTER").
  #
  # Measured 2026-09-08: ~/.amux/hooks/git-shared-guard.py had an mtime of
  # 12:01 THAT DAY and was 145 lines behind the repo, missing two shipped
  # fixes — 09c26abb (`\b` after a literal verb matches a hyphen, so
  # `commit-tree` read as `commit`) and a391c1c6 (AF-577, refuse a `git config`
  # write from a linked worktree). The first blocked the out-of-tree graft that
  # mixpeek's own CLAUDE.md prescribes as THE safe pattern on a shared
  # checkout, for every lane on this box; the second exists because
  # `core.bare=true` took the mixpeek fleet down for ~30 minutes. Both were
  # committed, both were installed-from-HEAD while HEAD lagged, and nothing
  # anywhere said the running hook was old.
  for src_ref in "origin/main" "HEAD"; do
    if head_bytes="$(git -C "$SCRIPT_DIR" show "$src_ref:$rel" 2>/dev/null)" && [[ -n "$head_bytes" ]]; then
      break
    fi
    head_bytes=""
  done
  if [[ -n "$head_bytes" ]]; then
    # ATOMIC, because $dest is a hook every lane on this box executes on every
    # Bash call, and this runs while they are running. A plain `> "$dest"` opens
    # the destination with O_TRUNC and REUSES the inode, so a hook that fires
    # mid-write reads a truncated file. `scripts/atomic-replace.sh` is rename(2):
    # a new inode and an atomic directory-entry swap, so anything already reading
    # finishes on the bytes it started with (AF-597; the rule is in the fleet
    # CLAUDE.md and this call site was the counter-example to it).
    local _stage
    # Stage in the DESTINATION's own directory. rename(2) is only atomic within
    # one filesystem, and a cross-device `mv` degrades to open(O_TRUNC)+copy,
    # which is the very write this is avoiding.
    mkdir -p "$(dirname "$dest")"
    _stage="$(mktemp "$(dirname "$dest")/.install-hook.XXXXXX")"
    printf '%s\n' "$head_bytes" > "$_stage"
    if [[ -f "$dest" && -x "$SCRIPT_DIR/scripts/atomic-replace.sh" ]]; then
      "$SCRIPT_DIR/scripts/atomic-replace.sh" "$_stage" "$dest" >/dev/null
      rm -f "$_stage"
    else
      # FIRST INSTALL, or a checkout predating the helper. Nothing can be
      # executing a file that does not exist yet, and `mv` within one
      # filesystem is the same rename(2) the helper performs.
      #
      # mktemp gives 0600 where the old `> "$dest"` gave 0644, and every call
      # site chmods +x afterwards, so without this line a first install lands
      # 0700 instead of 0755. Same result as before, stated rather than
      # inherited from a umask.
      chmod 0755 "$_stage"
      mv -f "$_stage" "$dest"
    fi
    echo "  installed $rel from $src_ref"
    if [[ "$src_ref" == "HEAD" ]]; then
      echo "  NOTE: origin/main has no $rel (or no origin) — installed from HEAD,"
      echo "        which on a graft-push checkout can lag origin by any amount."
    elif ! git -C "$SCRIPT_DIR" diff --quiet "origin/main" "HEAD" -- "$rel" 2>/dev/null; then
      echo "  NOTE: your HEAD's $rel differs from origin/main. Installed ORIGIN's"
      echo "        bytes, which is what the rest of the fleet runs. If your local"
      echo "        commit is the newer one, push it and re-run."
    fi
    if ! git -C "$SCRIPT_DIR" diff --quiet HEAD -- "$rel" 2>/dev/null; then
      echo "  NOTE: $rel differs from HEAD in your worktree. Installed the COMMITTED"
      echo "        bytes; your uncommitted edit is NOT live. Commit it and re-run."
    fi
    return 0
  fi
  if [[ -f "$SCRIPT_DIR/$rel" ]]; then
    echo "  NOTE: not a git checkout (or $rel absent from HEAD) — installing the"
    echo "        working-tree copy of $rel, which nothing can review or roll back."
    cp "$SCRIPT_DIR/$rel" "$dest"
    return 0
  fi
  return 1
}

# Installing these tracked bytes must not alter owner/provider hook settings.
mkdir -p "$AMUX_HOME/hooks"
for observed_half in pre post; do
  install_hook_from_head "scripts/claude-hooks/observed-edits-${observed_half}.py" \
    "$AMUX_HOME/hooks/observed-edits-${observed_half}.py"
done

# Shared-checkout git guard (AMUX-3033). The PreToolUse Bash hook runs
# ~/.amux/hooks/git-shared-guard.py on EVERY Bash tool call across the fleet, so
# it gates git in shared checkouts. It used to be an unversioned 32KB runtime
# file: it could not be reviewed, diffed, or rolled back, and "can't reproduce on
# the current file" could not tell already-fixed from changed-under-us. The source
# now lives in the repo (scripts/git-hooks/) and is INSTALLED from there, so the
# committed copy is authoritative. Drift is caught by the server's
# `hooks.shared_guard_matches_committed` invariant, which hashes the RUNNING file
# and compares it against the COMMITTED source read at check time
# (invariants/checks.rs, AF-132 — deliberately not a sha baked into the binary,
# because a script-only commit left that stale and the check fired on a healthy
# state).
#
# NO `.sha256` SIDECAR IS WRITTEN (AMUX-4975). One used to be, and nothing ever
# read it: grep found exactly one reference, the line that wrote it. It was also
# unsound as a tamper check, because it sat in the same directory with the same
# permissions as the file it pinned, so anyone able to edit the guard could edit
# the pin. And it drifted: install-hooks.sh refreshes the guard but never the
# sidecar, so on 2026-09-23 the recorded hash disagreed with a guard that was
# byte-identical to origin/main. A pin that cannot fail, cannot detect the thing
# it names, and reads as a guarantee to anyone who finds it is worse than none.
# Any legacy sidecar is removed below.
if [[ -f "$SCRIPT_DIR/scripts/git-hooks/git-shared-guard.py" ]]; then
  mkdir -p "$AMUX_HOME/hooks"
  install_hook_from_head scripts/git-hooks/git-shared-guard.py "$AMUX_HOME/hooks/git-shared-guard.py"
  chmod +x "$AMUX_HOME/hooks/git-shared-guard.py"
  _guard_sha="$(shasum -a 256 "$AMUX_HOME/hooks/git-shared-guard.py" | cut -d' ' -f1)"
  rm -f "${AMUX_HOME:?}/hooks/git-shared-guard.py.sha256"
  say "git guard: $AMUX_HOME/hooks/git-shared-guard.py (sha ${_guard_sha:0:12})"
fi

# Post-push verify (MC-1203). ~/.claude/settings.json runs
# ~/.amux/hooks/post-push-verify.py after every Bash call, and until 2026-10-18
# that file existed only there, unversioned: it compared the checkout's HEAD
# with origin/main, so every `amux land` and sha push (which never move HEAD)
# raised a false "VERIFY FAILED" telling the lane to pull --rebase a shared
# checkout (59 times for one worker). The source now lives in
# scripts/git-hooks/ and is installed from there.
if [[ -f "$SCRIPT_DIR/scripts/git-hooks/post-push-verify.py" ]]; then
  mkdir -p "$AMUX_HOME/hooks"
  install_hook_from_head scripts/git-hooks/post-push-verify.py "$AMUX_HOME/hooks/post-push-verify.py"
  chmod +x "$AMUX_HOME/hooks/post-push-verify.py"
  say "post-push verify: $AMUX_HOME/hooks/post-push-verify.py"
fi

# Cheap-model read router. Full Read/cat/less/more calls over the configurable
# line threshold are sent to `amux delegate read`; bounded reads stay with the
# primary model for editing and debugging. Like the git guard, the bytes that
# run are installed from HEAD and checked by a health invariant.
if [[ -f "$SCRIPT_DIR/scripts/hooks/large-read-guard.py" ]]; then
  mkdir -p "$AMUX_HOME/hooks"
  install_hook_from_head scripts/hooks/large-read-guard.py "$AMUX_HOME/hooks/large-read-guard.py"
  chmod +x "$AMUX_HOME/hooks/large-read-guard.py"
  _read_guard_sha="$(shasum -a 256 "$AMUX_HOME/hooks/large-read-guard.py" | cut -d' ' -f1)"
  rm -f "${AMUX_HOME:?}/hooks/large-read-guard.py.sha256"
  say "read router: $AMUX_HOME/hooks/large-read-guard.py (sha ${_read_guard_sha:0:12})"
fi

# AskUserQuestion goal guard (AMUX-5234). While a /goal is active the question
# becomes a needsyou card and the worker is told to proceed instead of parking
# on a picker nobody is watching. The server decides; the script only asks.
if [[ -f "$SCRIPT_DIR/scripts/hooks/ask-guard.py" ]]; then
  mkdir -p "$AMUX_HOME/hooks"
  install_hook_from_head scripts/hooks/ask-guard.py "$AMUX_HOME/hooks/ask-guard.py"
  chmod +x "$AMUX_HOME/hooks/ask-guard.py"
  say "ask guard: $AMUX_HOME/hooks/ask-guard.py"
fi

# Worker boundaries (boundaries.toml): one registry, one PreToolUse guard. The
# registry is installed beside the guard so the guard never depends on the
# server being up; owner overrides live in $AMUX_HOME/boundaries.toml and are
# never written here. Replaces the unwired mail-app-guard.py.
if [[ -f "$SCRIPT_DIR/scripts/hooks/boundary-guard.py" && -f "$SCRIPT_DIR/boundaries.toml" ]]; then
  mkdir -p "$AMUX_HOME/hooks"
  install_hook_from_head scripts/hooks/boundary-guard.py "$AMUX_HOME/hooks/boundary-guard.py"
  install_hook_from_head boundaries.toml "$AMUX_HOME/hooks/boundaries.toml"
  chmod +x "$AMUX_HOME/hooks/boundary-guard.py"
  # The read-only gate tenant-workload-gate's refusal names, at a path every
  # repo's worker can run.
  if [[ -f "$SCRIPT_DIR/scripts/tenant-gate.sh" ]]; then
    install_hook_from_head scripts/tenant-gate.sh "$AMUX_HOME/hooks/tenant-gate.sh"
    chmod +x "$AMUX_HOME/hooks/tenant-gate.sh"
  fi
  rm -f "${AMUX_HOME:?}/hooks/mail-app-guard.py"
  say "boundary guard: $AMUX_HOME/hooks/boundary-guard.py ($(grep -c '^\[\[boundary\]\]' "$AMUX_HOME/hooks/boundaries.toml") boundaries)"
fi

# State-report hook (AMUX-2936), installed from the repo for the same reason as
# the guard above: it was an unversioned runtime file, and unversioned runtime
# files fork. There were already THREE spellings of "report state to amux" on
# this machine — an inline one-liner in settings.json, ~/.amux/hooks/amux-report.sh,
# and this script — and settings.json pointed at the POOREST of them, so model and
# token reporting silently regressed to nothing and auto-compact lost its only
# input. That is the failure amux-report.sh header already warned about in
# 2026-08-11 ("two implementations of one thing is what produced this bug; do not
# re-fork it"), recurring because nothing made the canonical copy authoritative.
#
# It reports state + model + tokens + the lane conversation id. The last one is
# what lets the staged-commit guard resolve a lane transcript at all; without it
# a lane is BLIND, which is the one class where a commit absorbing another
# session work passes silently.
if [[ -f "$SCRIPT_DIR/scripts/hooks/hook-report.sh" ]]; then
  install_hook_from_head scripts/hooks/hook-report.sh "$AMUX_HOME/hook-report.sh"
  chmod +x "$AMUX_HOME/hook-report.sh"
  _rep_sha="$(shasum -a 256 "$AMUX_HOME/hook-report.sh" | cut -d' ' -f1)"
  rm -f "${AMUX_HOME:?}/hook-report.sh.sha256"
  say "report hook: $AMUX_HOME/hook-report.sh (sha ${_rep_sha:0:12})"

  # Copying a hook that settings.json never invokes is an inert installation.
  # Wire the real lifecycle: prompt -> active, tool -> heartbeat, stop -> idle,
  # and explicit subagent start/stop counts. Do this only for the canonical
  # AMUX_HOME; hermetic/test installs deliberately must not mutate the operator's
  # real Claude settings. AMUX_CLAUDE_SETTINGS is the explicit test/custom escape.
  if [[ "$AMUX_HOME" == "$HOME/.amux" || -n "${AMUX_CLAUDE_SETTINGS:-}" ]]; then
    _claude_settings="${AMUX_CLAUDE_SETTINGS:-$HOME/.claude/settings.json}"
    if /usr/bin/python3 "$SCRIPT_DIR/scripts/hooks/install-claude-status-hooks.py" \
      --settings "$_claude_settings" --hook-path '$HOME/.amux/hook-report.sh' \
      --read-guard-path '$HOME/.amux/hooks/large-read-guard.py' \
      --ask-guard-path '$HOME/.amux/hooks/ask-guard.py' \
      --boundary-guard-path '$HOME/.amux/hooks/boundary-guard.py'; then
      say "Claude status, read-routing and boundary hooks: $_claude_settings"
    else
      warn "could not wire Claude status hooks; the report-hook invariant will remain unhealthy"
    fi
  else
    say "Claude status hooks: skipped for non-default AMUX_HOME"
  fi
fi

# Passive status observation for every hook-capable provider. Codex trust is deliberately
# left to its normal /hooks review; installation never bypasses that review.
install_hook_from_head scripts/hooks/version-never-store.toml "$AMUX_HOME/version-never-store.toml"
install_hook_from_head scripts/hooks/native-status.py "$AMUX_HOME/native-status.py"
if [[ "$AMUX_HOME" == "$HOME/.amux" ]]; then
  for _provider in claude codex gemini; do
    _settings="$HOME/.$_provider/settings.json"
    [[ "$_provider" == codex ]] && _settings="${CODEX_HOME:-$HOME/.codex}/hooks.json"
    /usr/bin/python3 "$SCRIPT_DIR/scripts/hooks/install-native-status-hooks.py" \
      --provider "$_provider" --settings "$_settings" --script "$AMUX_HOME/native-status.py" \
      || warn "could not install $_provider passive status observer"
  done
fi

# GitHub pushes that outlive an App token (2026-09-30, gs12-cicd): with the
# GitHub App configured, github.com credentials come from a helper that mints a
# fresh App token on every request when the caller works under one, so a push
# whose pre-push checks outlast the token retries instead of failing 401.
# Without an App token in GH_TOKEN it hands off to `gh auth git-credential`.
if [[ "$AMUX_HOME" == "$HOME/.amux" && -x "$AMUX_HOME/github-app/get-token.sh" ]] && command -v git >/dev/null; then
  install_hook_from_head scripts/git-credential-amux-github.sh "$AMUX_HOME/github-app/git-credential.sh"
  chmod 755 "$AMUX_HOME/github-app/git-credential.sh" 2>/dev/null || true
  if ! git config --global --get-all credential.https://github.com.helper 2>/dev/null | grep -qF "$AMUX_HOME/github-app/git-credential.sh"; then
    git config --global --unset-all credential.https://github.com.helper 2>/dev/null || true
    git config --global --add credential.https://github.com.helper "" \
      && git config --global --add credential.https://github.com.helper "!$AMUX_HOME/github-app/git-credential.sh" \
      && say "GitHub pushes: fresh App token per request (github-app/git-credential.sh)" \
      || warn "could not set the github.com git credential helper"
  fi
fi

# ── 5. Service ──────────────────────────────────────────────────────────────
if [[ "$OS" == "Linux" ]] && command -v systemctl &>/dev/null; then
  # envsubst ships in gettext-base (Debian/Ubuntu) / gettext (Fedora), not
  # always present on a minimal install — checked explicitly (review
  # @esteininger, PR #166) alongside the other tool checks above (cargo,
  # tmux, herdr) instead of letting it fail inside the `|| die` below with
  # a message that names the template, not the missing package.
  command -v envsubst >/dev/null 2>&1 || die "envsubst required (apt install gettext-base / dnf install gettext)"

  # Create systemd user services from templates.
  SYSTEMD_DIR="$HOME/.config/systemd/user"
  mkdir -p "$SYSTEMD_DIR"

  # Substitute variables in service templates and write to systemd directory.
  # Export variables so envsubst can find them.
  export BIN_DIR PORT AMUX_HOME SCRIPT_DIR

  envsubst < "$SCRIPT_DIR/scripts/amux-server.service.template" \
    > "$SYSTEMD_DIR/amux-server.service" || die "failed to create amux-server.service"

  envsubst < "$SCRIPT_DIR/scripts/amux-builder.service.template" \
    > "$SYSTEMD_DIR/amux-builder.service" || die "failed to create amux-builder.service"

  envsubst < "$SCRIPT_DIR/scripts/amux-builder.timer.template" \
    > "$SYSTEMD_DIR/amux-builder.timer" || die "failed to create amux-builder.timer"

  # Xvfb: the virtual display every playwright-mcp lane launches Chromium
  # against. No variables to fill (fixed ExecStart), but still routed
  # through the template convention for consistency and so a fresh install
  # gets it automatically instead of Xvfb being a silent prerequisite nobody
  # wrote down (FRONT-4, 2026-08-31 — it had NO supervision anywhere before
  # this, not a unit, not a cron, nothing; "something restarts it" turned out
  # to mean nothing did, reliably).
  envsubst < "$SCRIPT_DIR/scripts/amux-xvfb.service.template" \
    > "$SYSTEMD_DIR/amux-xvfb.service" || die "failed to create amux-xvfb.service"

  # playwright-mcp: a template unit (%i = "<lane>-<port>"), one instance per
  # browser-automation lane. envsubst only needs to fill $SCRIPT_DIR here —
  # the wrapper script (amux-playwright-mcp.sh) resolves %i into a port and
  # a per-lane profile dir at run time.
  envsubst '$SCRIPT_DIR' < "$SCRIPT_DIR/scripts/amux-playwright-mcp@.service.template" \
    > "$SYSTEMD_DIR/amux-playwright-mcp@.service" || die "failed to create amux-playwright-mcp@.service"
  chmod +x "$SCRIPT_DIR/scripts/amux-playwright-mcp.sh"

  # worker-start: brings every registered lane back after a reboot, not just
  # one hardcoded lane (AMUX-49, 2026-08-31) -- ExecStart points straight at
  # the repo copy (ships on save, same convention as the playwright wrapper
  # above), no separate ~/.local/bin copy to fall out of sync.
  envsubst '$BIN_DIR $SCRIPT_DIR' < "$SCRIPT_DIR/scripts/amux-worker-start.service.template" \
    > "$SYSTEMD_DIR/amux-worker-start.service" || die "failed to create amux-worker-start.service"
  chmod +x "$SCRIPT_DIR/scripts/amux-start-worker.sh"

  # Reload systemd to recognize the new units.
  systemctl --user daemon-reload || die "systemctl daemon-reload failed"

  # A systemd USER unit does not start at boot, and stops at logout, unless
  # lingering is enabled for the user. Every unit this installer just wrote is
  # a user unit with WantedBy=default.target, so on a headless box the whole
  # set is silently inert until somebody logs in (AF-527).
  #
  # This is issue #92's report, reproduced from the other side: the reporter ran
  # a headless Arch box, found nothing came up, and hand-wrote a SYSTEM unit at
  # /etc/systemd/system/amux.service — which is the exact remedy
  # docs/systemd-setup.md then calls "not recommended". They derived the heavy
  # workaround because the one-command one was written down nowhere in this
  # repo: `loginctl enable-linger` appeared in no script, no doc and no template.
  # Ethos rule 1 — the capability existed in systemd and reached no installer.
  #
  # It WARNS rather than enabling it. Lingering changes state for the user
  # account beyond this repo, and an installer that silently does that is the
  # kind of thing you discover later; naming it costs one line and leaves the
  # decision where it belongs.
  linger_advice() {
    command -v loginctl >/dev/null 2>&1 || return 0
    local state
    state="$(loginctl show-user "$(id -un)" --property=Linger --value 2>/dev/null)" || return 0
    [ "$state" = "yes" ] && return 0
    printf '%s\n' "LINGER IS OFF for $(id -un). The units just written are USER units, so"
    printf '%s\n' "they will NOT start at boot and will stop when you log out. On a headless"
    printf '%s\n' "box that means nothing above comes back after a reboot. Enable it with:"
    printf '%s\n' "    sudo loginctl enable-linger $(id -un)"
    printf '%s\n' "Without this, the usual next step is hand-writing a /etc/systemd/system unit,"
    printf '%s\n' "which needs root and is not what these templates are for (issue #92)."
    return 1
  }
  if ! linger_advice; then LINGER_OFF=1; else LINGER_OFF=0; fi

  say "systemd user services created:"
  say "  $SYSTEMD_DIR/amux-server.service"
  say "  $SYSTEMD_DIR/amux-builder.service"
  say "  $SYSTEMD_DIR/amux-builder.timer"
  say "  $SYSTEMD_DIR/amux-xvfb.service (virtual desktop: Xvfb + VNC + openbox, for headed browser automation and human viewing)"
  say "  $SYSTEMD_DIR/amux-playwright-mcp@.service (template — one instance per lane)"
  say "  $SYSTEMD_DIR/amux-worker-start.service (starts every registered lane on boot)"
  echo ""
  say "Next: enable and start the services"
  echo "  ${DIM}systemctl --user enable amux-server${RESET}"
  echo "  ${DIM}systemctl --user enable amux-builder.timer${RESET}"
  echo "  ${DIM}systemctl --user enable amux-worker-start${RESET}"
  echo "  ${DIM}systemctl --user start amux-server${RESET}"
  echo ""
  say "Playwright MCP lanes (edit ports/lanes to match your fleet):"
  echo "  ${DIM}systemctl --user enable --now amux-xvfb${RESET}"
  echo "  ${DIM}for i in frontstage-8931 synthesia-8932 backstage-8933 amux-8934 infra-8935; do${RESET}"
  echo "  ${DIM}  systemctl --user enable --now amux-playwright-mcp@\$i.service${RESET}"
  echo "  ${DIM}done${RESET}"
  echo ""
  say "View logs: ${DIM}journalctl --user -u amux-server -f${RESET}"
  echo ""
  echo "Then: dashboard at ${BOLD}https://localhost:$PORT${RESET} · token in $AMUX_HOME/auth_token"
  echo ""
  if [ "${LINGER_OFF:-0}" = "1" ]; then
    warn "lingering is OFF — re-read the LINGER note above before rebooting"
  fi
  say "See docs/systemd-setup.md for full documentation"
  echo ""
  # Deliberate, not incidental (review @esteininger, PR #166): this path
  # never starts the server — it prints the enable/start commands above and
  # exits — so there is nothing running yet to wait on. The macOS path
  # below this one DOES start the service and polls /health before
  # declaring success; saying so here keeps the two honest with each other
  # instead of leaving Linux users to notice the asymmetry on their own.
  say "Unlike the macOS path, this installer does not start the service or"
  say "verify /health on Linux — run the two 'systemctl --user' commands"
  say "above, then check https://localhost:$PORT/health yourself."
  exit 0
fi

# Non-systemd Linux or unsupported OS.
if [[ "$OS" != "Darwin" ]]; then
  warn "$OS: systemd not detected. No service manager configured."
  echo ""
  echo "Run the server in the foreground:"
  echo "    AMUX_RS_PORT=$PORT $BIN_DIR/amux-server-rs"
  echo ""
  echo "Or wrap it in a systemd user unit (~/.config/systemd/user/amux.service):"
  echo "    See docs/systemd-setup.md for template"
  echo ""
  echo "Then: dashboard at ${BOLD}https://localhost:$PORT${RESET} · token in $AMUX_HOME/auth_token"
  exit 0
fi

mkdir -p "$PLIST_DIR"
UID_N="$(id -u)"
SERVER_PLIST="$PLIST_DIR/$LABEL.plist"

# `launchctl bootout` can return before launchd has fully released the label.
# On a busy host an immediate bootstrap then fails with opaque error 5 even
# though the same command succeeds a few seconds later.  Installer runs are
# upgrades, so make that teardown race self-healing and bounded rather than
# leaving the freshly installed binary offline until a human retries it.
launchctl_reload_agent() {
  local label="$1" plist="$2" domain="gui/$UID_N" attempt err=""
  launchctl bootout "$domain/$label" 2>/dev/null || true
  for attempt in 1 2 3 4 5 6; do
    if err="$(launchctl bootstrap "$domain" "$plist" 2>&1)"; then
      return 0
    fi
    if (( attempt == 1 )); then
      warn "launchd is still releasing $label; retrying bootstrap"
    fi
    if (( attempt < 6 )); then
      sleep "$attempt"
    fi
  done
  echo "$err" >&2
  return 1
}

# launchd does NOT inherit a shell PATH — a thrice-hit incident class in this
# repo (restic, the rust builder, the server itself): every subprocess the
# server spawns (tmux, claude, herdr, git) must be reachable from the PATH
# written HERE, or it fails only when launchd starts it and works in every
# terminal you debug from.
LAUNCHD_PATH="$HOME/.cargo/bin:$BIN_DIR:/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin"

# NO LimitLoadToSessionType KEY BELOW — worth saying explicitly, because its
# absence is itself a property, not a gap. It defaults the server agent (and
# the builder and fleet-start below) to `Aqua`: launchd loads it at GUI
# LOGIN, same "starts at login, not at boot" property the fleet-start note
# further down names for the WORKERS. AEAB-28/AF-656, real: the machine was
# up and on the network at 15:18 after a hardware fault, but amux did not
# start until the console login at 18:28 — a ~75-minute hardware outage
# became a 4h26m amux one, unbounded on a headless box.
#
# `LimitLoadToSessionType = Background` would start the server at BOOT
# instead. Not set here, and this is deliberately a NAMED trade rather than
# a default (ethos rule 8): Background sessions load before the login
# keychain unlocks, so any lane whose provider credentials live in the
# keychain can fail in a way that reads as a broken lane, not a locked
# keychain. Automatic login (see the fleet-start note below) fixes both
# starts-at-login properties at once but is the bigger posture change —
# incompatible with FileVault, and this machine is Tailscale-reachable.
cat > "$SERVER_PLIST" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$LABEL</string>
  <key>ProgramArguments</key>
  <array><string>$BIN_DIR/amux-server-rs</string></array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>AMUX_RS_PORT</key><string>$PORT</string>
    <key>AMUX_HOME</key><string>$AMUX_HOME</string>
    <key>HOME</key><string>$HOME</string>
    <key>PATH</key><string>$LAUNCHD_PATH</string>
  </dict>
  <key>ProcessType</key><string>Interactive</string>
  <key>KeepAlive</key><true/>
  <key>RunAtLoad</key><true/>
  <key>StandardOutPath</key><string>$AMUX_HOME/logs/server-rs.log</string>
  <key>StandardErrorPath</key><string>$AMUX_HOME/logs/server-rs.log</string>
</dict>
</plist>
PLIST

# (Re)load: bootout is a no-op complaint when the label isn't loaded yet.
launchctl_reload_agent "$LABEL" "$SERVER_PLIST"
say "launchd agent loaded: $LABEL"
say "  NOTE (AEAB-28/AF-656): this agent has no LimitLoadToSessionType, so it"
say "  loads at GUI LOGIN, not at boot — an unattended reboot leaves the"
say "  server itself down, not just the fleet (see the fleet-start note below"
say "  for the same property on the workers). LimitLoadToSessionType=Background"
say "  starts it at boot instead, but the login keychain is still locked at"
say "  that point, so provider-credential lookups can fail in a way that reads"
say "  as a broken lane. Not set here — your call, not this installer's."

if [[ "${AMUX_NO_BUILDER:-}" != "1" ]]; then
  BUILDER_LABEL="$LABEL-builder"
  BUILDER_PLIST="$PLIST_DIR/$BUILDER_LABEL.plist"
  # Keep the launchd activation entrypoint outside the mutable checkout. The
  # wrapper itself selects a clean detached origin/main worktree, so a locally
  # ahead shared checkout cannot turn the 60s timer into an unreviewed deploy.
  AUTHORITY_BUILDER="$AMUX_HOME/bin/amux-build-authority"
  mkdir -p "$(dirname "$AUTHORITY_BUILDER")"
  install -m 0755 "$SCRIPT_DIR/scripts/rust-auto-build-authority.sh" "$AUTHORITY_BUILDER"
  cat > "$BUILDER_PLIST" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$BUILDER_LABEL</string>
  <key>ProgramArguments</key>
  <array><string>$AUTHORITY_BUILDER</string></array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>AMUX_AUTHORITY_REPO</key><string>$SCRIPT_DIR</string>
    <key>AMUX_RS_ACTIVATION_REF</key><string>origin/main</string>
  </dict>
  <key>StartInterval</key><integer>5</integer>
  <key>RunAtLoad</key><true/>
  <key>StandardOutPath</key><string>$AMUX_HOME/logs/rust-auto-build.log</string>
  <key>StandardErrorPath</key><string>$AMUX_HOME/logs/rust-auto-build.log</string>
</dict>
</plist>
PLIST
  launchctl_reload_agent "$BUILDER_LABEL" "$BUILDER_PLIST"
  say "launchd agent loaded: $BUILDER_LABEL (activates only detached origin/main)"
fi

# ── Fleet cold-start ────────────────────────────────────────────────────────
#
# launchd brought back the SERVER after a reboot and nothing brought back the
# WORKERS. On 2026-08-29 a restart left 56 of 58 non-archived workers down,
# holding 69 cards in `doing`, until a human noticed hours later and started
# them by hand. Every service in this installer had an owner at boot except the
# processes the whole system exists to run (AMUX-3887).
#
# ProcessType Interactive, here and on the server: launchd runs a job without it at
# priority 20, below every ordinary program (31), and what the job starts inherits
# that. tmux started so holds every worker at 20, and on a busy Mac each send and
# start waited behind builds (measured 2026-12-22: 734 ms per tmux call, 20 -> 31).
#
# RunAtLoad + no KeepAlive: this is a cold-start, not a supervisor. A worker a
# human deliberately stopped must stay stopped (ethos rule 8), and the watchdog
# deliberately owns liveness for the server alone. Set AMUX_NO_FLEET_START=1 to
# skip installing it.
if [[ "${AMUX_NO_FLEET_START:-}" != "1" ]]; then
  FLEET_LABEL="com.amux.fleet-start"
  FLEET_PLIST="$PLIST_DIR/$FLEET_LABEL.plist"
  cat > "$FLEET_PLIST" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$FLEET_LABEL</string>
  <key>ProgramArguments</key>
  <array><string>$SCRIPT_DIR/scripts/fleet-boot.sh</string></array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>AMUX_BIN</key><string>$SCRIPT_DIR/amux</string>
    <key>AMUX_HOME</key><string>$AMUX_HOME</string>
    <key>HOME</key><string>$HOME</string>
    <key>PATH</key><string>$LAUNCHD_PATH</string>
  </dict>
  <key>ProcessType</key><string>Interactive</string>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><false/>
  <key>StandardOutPath</key><string>$AMUX_HOME/logs/fleet-boot.log</string>
  <key>StandardErrorPath</key><string>$AMUX_HOME/logs/fleet-boot.log</string>
</dict>
</plist>
PLIST
  launchctl_reload_agent "$FLEET_LABEL" "$FLEET_PLIST"
  say "launchd agent loaded: $FLEET_LABEL (starts every non-archived worker at login; log: $AMUX_HOME/logs/fleet-boot.log)"
  # AF-498: say what "at login" EXCLUDES. A LaunchAgent loads when a human logs
  # into the GUI, so an UNATTENDED reboot — an OS auto-update at 2am is the
  # specimen — brings the machine back with the whole fleet down and starts
  # nothing until someone sits down. Reported live: "an iOS update automatically
  # at like 2 a.m. So everything stopped." Nobody reading "starts at login" hears
  # "and not after an overnight update", so it is said here rather than left to
  # be discovered. Automatic login is the fix and it is a MACHINE setting with a
  # real trade-off (an unattended Mac boots to an unlocked desktop), so it is
  # named as the human's choice, not turned on.
  say "  NOTE: launchd agents load at GUI LOGIN, not at boot. After an unattended"
  say "  reboot (an overnight OS update) the fleet stays down until you log in."
  say "  fleet-boot logs the size of that window every time it runs. To close it,"
  say "  enable automatic login in System Settings > Users & Groups — your call:"
  say "  it means this Mac boots to an unlocked desktop."
fi

# ── 6. Wait for /health ─────────────────────────────────────────────────────
echo ""
echo "Waiting for the server on https://localhost:$PORT …"
healthy=""
for _ in $(seq 1 30); do
  if body=$(curl -sk --max-time 2 "https://localhost:$PORT/health" 2>/dev/null) \
     && [[ "$body" == *'"status":"ok"'* ]]; then
    healthy=1
    break
  fi
  sleep 1
done
if [[ -z "$healthy" ]]; then
  die "server did not answer /health within 30s — check $AMUX_HOME/logs/server-rs.log"
fi
say "server is up: $(echo "$body" | tr -d '\n' | cut -c1-120)"

echo ""
echo "${BOLD}Done.${RESET}"
echo "  Dashboard   https://localhost:$PORT   (self-signed cert — your browser will warn once)"
echo "  Auth token  $AMUX_HOME/auth_token    (the dashboard + amux-rs read this automatically on this machine)"
echo "  CLI         amux-rs --url https://localhost:$PORT health"
echo "  Logs        $AMUX_HOME/logs/server-rs.log"
echo "  Uninstall   ./uninstall.sh   (removes binaries + agents; never touches $AMUX_HOME data)"
echo ""
echo "Want it running 24/7 at yourname.amux.io? Get amux Cloud at https://amux.io/start/ and"
echo "move this install with: amux export, then amux import <file> --to https://<you>.amux.io"
