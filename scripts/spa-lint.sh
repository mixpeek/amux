#!/usr/bin/env bash
# Static gate for the dashboard SPA (crates/amux-dashboard/static/*.js).
#
# Exists because two silent-dead-handler bugs shipped in one week (schedule
# delete, worker delete 2026-08-09): an undefined name inside an async handler
# makes the click do NOTHING — no dialog, no request, no error. no-undef kills
# that class statically; the runtime rejection-toast in app.js is only the floor.
#
# Usage: scripts/spa-lint.sh [step...]   (from anywhere; every step when none is named)
#
# EVERY STEP RUNS, whatever failed before it, and each problem is one line,
# "spa-lint finding: <step>: <problem>". It used to stop at its first red step, and
# the push gate then compared one line with main's: on 2026-12-26 a land that broke a
# later step passed as "already failing", and nobody was told what it broke. The hook
# (_spa_failures in scripts/git-hooks/pre-push) reads these lines and the step names.
# Warnings (no-unused-vars) do not fail it; errors (no-undef etc.) do.
set -uo pipefail
cd "$(dirname "$0")/.."
want=" $* "; bad=0; ran=0

# What a red step said, one problem a line: the error of a script that threw, else
# every line but its summary and its notes.
findings() {
  awk -v step="$1" -v rc="$2" '
    /^[A-Za-z]*Error( \[[A-Z_]+\])?: / { sub(/^[A-Za-z]*Error( \[[A-Z_]+\])?: /, ""); threw[++t] = $0; next }
    /^[[:space:]]*$/ || /^note: / || /^([a-z -]+: )?\{/ { next }
    { line[++n] = $0 }
    END {
      if (t) { for (i = 1; i <= t; i++) print "spa-lint finding: " step ": " threw[i] }
      else if (n) { for (i = 1; i <= n; i++) print "spa-lint finding: " step ": " line[i] }
      else print "spa-lint finding: " step ": exit " rc " and said nothing"
    }'
}
step() { # NAME COMMAND...
  local name="$1" out rc=0; shift
  case "$want" in "  "|*" $name "*) ;; *) return 0 ;; esac
  ran=$((ran + 1))
  out="$("$@" 2>&1)" || rc=$?
  [ -z "$out" ] || printf '%s\n' "$out"
  [ "$rc" = 0 ] && return 0
  bad=$((bad + 1))
  printf '%s\n' "$out" | findings "$name" "$rc"
}
eslint_errors() {
  ./node_modules/.bin/eslint --format json 'crates/amux-dashboard/static/*.js' | node -e '
    let s = ""; process.stdin.on("data", d => s += d).on("end", () => {
      let files; try { files = JSON.parse(s); } catch (e) { console.log("eslint gave no report: " + (s.slice(0, 300) || "nothing printed")); process.exit(2); }
      let errors = 0, warnings = 0;
      for (const f of files) { warnings += f.warningCount; for (const m of f.messages) if (m.severity === 2) { errors++;
        console.log(require("path").relative(process.cwd(), f.filePath) + ":" + (m.line || 0) + " " + (m.ruleId || "parse") + ": " + m.message.replace(/\s+/g, " ")); } }
      if (errors) process.exit(1);
      console.log("eslint: " + files.length + " files, 0 errors, " + warnings + " warnings");
    });'
}

# Regenerate the globals allowlist from the actual code every run, so the
# lint can never pass against a stale picture of the SPA's global surface.
step globals node scripts/gen-spa-globals.mjs
step generated node scripts/build-state.mjs --check
# Every async button press goes through the shared press-feedback layer, and
# docs/ux/button-feedback-audit.md is current (AMUX-5417). Fails on a new
# write started by pointerdown/touch, or an async control the layer cannot see.
step button-audit node scripts/button-audit.mjs --check
step async-audit node scripts/async-audit.mjs --check
# Buttons, fields and popups come from the shared components (docs/design/page-system.md).
step components node scripts/lint-components.mjs
step eslint eslint_errors

[ "$ran" -gt 0 ] || { echo "spa-lint: no step is named$want" >&2; exit 2; }
echo "spa-lint: $ran step(s) run, $bad red"
[ "$bad" = 0 ]
