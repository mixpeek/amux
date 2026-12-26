#!/usr/bin/env bash
# The native re-exec at the top of `amux`, `scripts/safe-cargo.sh` and
# `scripts/hooks/hook-report.sh`
# (2378888a4): a Bash started under Rosetta execs itself once as arm64.
#
# Both scripts run in every land and every build, so this checks the block's
# own bytes, cut from each file, in a probe that records each start:
#   - under `arch -x86_64` it starts twice (x86_64, then arm64) and never more,
#     with its arguments and exit status intact;
#   - AMUX_NATIVE_ARCH=0 keeps it translated, started once;
#   - when the native exec fails it still runs, translated, started once;
#   - with no native slice it re-execs once and the marker stops the loop;
#   - on an Intel Mac, whose arch refuses -arm64, it starts once;
#   - on any other host (CI's Linux) it starts once and changes nothing.
# The Rosetta cases need an Apple Silicon Mac; elsewhere they are reported as
# not run, by name.
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
T=$(mktemp -d "${TMPDIR:-/tmp}/native-arch.XXXXXX")
trap 'rm -rf "$T"' EXIT
fail=0
pass=0
ok() { pass=$((pass + 1)); echo "ok   $1"; }
bad() { fail=$((fail + 1)); echo "FAIL $1: $2"; }

# The block: from its `if [ "${OSTYPE` line to the first `fi` after it, or for
# the hook its `case "$OSTYPE` to `esac`.
block() {
  if grep -q '^case "\$OSTYPE:\$HOSTTYPE" in' "$1"; then
    awk '/^case "\$OSTYPE:\$HOSTTYPE" in/{on=1} on{print} on&&/^esac$/{exit}' "$1"
    return
  fi
  awk '/^if \[ "\$\{OSTYPE%%\[0-9\]\*\}:\$HOSTTYPE" = darwin:x86_64 \]/{on=1} on{print} on&&/^fi$/{exit}' "$1"
}

# probe NAME BLOCKFILE: a script that logs "<HOSTTYPE> <args>" per start, then
# runs the block, then logs the args it ended with and exits with $1.
probe() {
  {
    echo '#!/bin/bash'
    echo 'echo "start $HOSTTYPE" >> "$PROBE_LOG"'
    # A loop is cut at six starts so a broken marker fails rather than hangs.
    echo '[ "$(grep -c "^start " "$PROBE_LOG")" -gt 5 ] && exit 99'
    cat "$2"
    echo '{ printf "args"; printf " <%s>" "$@"; echo; } >> "$PROBE_LOG"'
    echo 'exit "$1"'
  } > "$T/$1"
  chmod +x "$T/$1"
}

# check_run LABEL LOG STARTS LAST_ARCH COMMAND...: runs COMMAND with three
# arguments (exit status 7) and checks the probe's log.
check_run() {
  local label=$1 log=$2 want_starts=$3 want_last=$4
  shift 4
  : > "$log"
  PROBE_LOG=$log "$@" 7 "two words" '$HOME' >/dev/null 2>&1
  local rc=$?
  local starts last args
  starts=$(grep -c '^start ' "$log")
  last=$(grep '^start ' "$log" | tail -1 | cut -d' ' -f2)
  args=$(grep '^args' "$log" | tail -1)
  [ "$rc" = 7 ] || { bad "$label" "exit $rc, wanted 7"; return; }
  [ "$starts" = "$want_starts" ] || { bad "$label" "started $starts times, wanted $want_starts: $(tr '\n' '|' < "$log")"; return; }
  [ "$last" = "$want_last" ] || { bad "$label" "ran as $last, wanted $want_last"; return; }
  [ "$args" = 'args <7> <two words> <$HOME>' ] || { bad "$label" "arguments changed: $args"; return; }
  ok "$label"
}

mac_arm=0
if [ "$(uname -s)" = Darwin ] && [ "$(/usr/sbin/sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = 1 ] \
   && [ -x /usr/bin/arch ] && /usr/bin/arch -x86_64 /usr/bin/true 2>/dev/null; then
  mac_arm=1
fi

for src in amux scripts/safe-cargo.sh scripts/hooks/hook-report.sh; do
  name=$(basename "$src")
  block "$ROOT/$src" > "$T/$name.block"
  if ! grep -q 'exec /usr/bin/arch -arm64 -x86_64 "\$BASH" "\$0" "\$@"' "$T/$name.block"; then
    bad "$name: block found" "no native re-exec block at the top of $src"
    continue
  fi
  probe "$name.probe" "$T/$name.block"
  P=$T/$name.probe
  log=$T/$name.log
  # Any host: run natively, the block does nothing.
  native=$(/bin/bash -c 'echo $HOSTTYPE')
  check_run "$name: a native run starts once" "$log" 1 "$native" /bin/bash "$P"
  if [ "$mac_arm" = 1 ]; then
    check_run "$name: under Rosetta it re-execs native exactly once" "$log" 2 arm64 /usr/bin/arch -x86_64 /bin/bash "$P"
    check_run "$name: AMUX_NATIVE_ARCH=0 stays translated" "$log" 1 x86_64 env AMUX_NATIVE_ARCH=0 /usr/bin/arch -x86_64 /bin/bash "$P"
    # The native exec fails: point it at an executable whose interpreter does
    # not exist, so exec returns ENOENT and execfail must carry on.
    printf '#!/nonexistent/interpreter\n' > "$T/noexec"
    chmod +x "$T/noexec"
    sed "s#exec /usr/bin/arch #exec $T/noexec #; s#\[ -x /usr/bin/arch \]#[ -x $T/noexec ]#" "$T/$name.block" > "$T/$name.failblock"
    probe "$name.failprobe" "$T/$name.failblock"
    check_run "$name: a failed native exec still runs translated" "$log" 1 x86_64 /usr/bin/arch -x86_64 /bin/bash "$T/$name.failprobe"
    # No native slice: the re-exec lands on x86_64 again, and the marker must
    # stop it there instead of exec'ing forever.
    sed 's#exec /usr/bin/arch -arm64 -x86_64 #exec /usr/bin/arch -x86_64 #' "$T/$name.block" > "$T/$name.x86block"
    probe "$name.x86probe" "$T/$name.x86block"
    check_run "$name: with no native slice it re-execs once and stops" "$log" 2 x86_64 /usr/bin/arch -x86_64 /bin/bash "$T/$name.x86probe"
    # An Intel Mac: no hw.optional.arm64, and an arch that refuses -arm64 with 1.
    printf '#!/bin/sh\necho "arch: Unknown architecture: arm64" >&2\nexit 1\n' > "$T/intel-arch"
    printf '#!/bin/sh\nexit 1\n' > "$T/intel-sysctl"
    chmod +x "$T/intel-arch" "$T/intel-sysctl"
    sed "s#/usr/bin/arch#$T/intel-arch#g; s#/usr/sbin/sysctl#$T/intel-sysctl#g" "$T/$name.block" > "$T/$name.intelblock"
    probe "$name.intelprobe" "$T/$name.intelblock"
    check_run "$name: an Intel Mac runs it as it is" "$log" 1 x86_64 /usr/bin/arch -x86_64 /bin/bash "$T/$name.intelprobe"
  else
    echo "not run: $name Rosetta cases (needs an Apple Silicon Mac; this is $(uname -s) $(uname -m))"
  fi
done

echo "native-arch re-exec: $pass passed, $fail failed"
[ "$fail" = 0 ]
