#!/usr/bin/env bash
# The steps of .github/workflows/mac-server.yml that are more than an action call.
#
#   mac-server-build.sh needed <sha>   did this push change what the server is built from?
#   mac-server-build.sh fetch <dir> <branch>  the newest saved build on that branch, into <dir>
#   mac-server-build.sh unpack <dir>   reuse the last build in <dir>, if this workflow made it on main
#   mac-server-build.sh build  <dir>   build the Mac server; <dir>/amux-server.zst and facts.json
#   mac-server-build.sh pack   <dir>   this build, for the next run
#
# Runs on a GitHub-hosted arm64 Linux machine (the pins below are its wheels). No Apple SDK is used (scripts/mac-stubs).
set -euo pipefail
VERB="${1:?needed, fetch, unpack, build or pack}"; DIR="${2-}"
[ -n "$DIR" ] || [ "$VERB" = needed ] || { echo "mac-server: $VERB needs a second argument" >&2; exit 2; }
TARGET=aarch64-apple-darwin
KEEP="target/$TARGET/deploy target/release target/deploy target/.rustc_info.json target/built-from"
say() { echo "mac-server: $*"; }

# cargo names a crate's files by a hash of its settings and never removes an old name's. One
# change of names on 2026-12-26 doubled what every later run carried, 5.4 GB to 9.9 GB. Keep,
# for each of our crates, the newest library and the newest program, and as many of its
# incremental folders. Dropping too much costs one rebuild and nothing else.
superseded_generations() {
  python3 - target/*/deploy target/deploy <<'PY'
import os, re, shutil, sys
def size(p):
    if not os.path.isdir(p): return os.lstat(p).st_size
    return sum(os.lstat(os.path.join(d, f)).st_size for d, _, fs in os.walk(p) for f in fs)
def newest(paths):
    return max(os.lstat(q).st_mtime for p in paths for q in ([p] + ([os.path.join(p, x) for x in os.listdir(p)] if os.path.isdir(p) else [])))
ours = {re.search(r'^name = "([^"]+)"', open(os.path.join("crates", d, "Cargo.toml")).read(), re.M).group(1).replace("-", "_")
        for d in os.listdir("crates") if os.path.isfile(os.path.join("crates", d, "Cargo.toml"))}
freed = 0
for root in sys.argv[1:]:
    deps, inc = os.path.join(root, "deps"), os.path.join(root, "incremental")
    groups, kept = {}, {}
    for f in os.listdir(deps) if os.path.isdir(deps) else []:
        m = re.match(r"(?:lib)?(\w+)-([0-9a-f]{16})(?:\.|$)", f)
        if m and m.group(1) in ours: groups.setdefault(m.groups(), []).append(os.path.join(deps, f))
    kinds = {}
    for (crate, h), files in groups.items():
        kinds.setdefault((crate, any(f.endswith(".rlib") for f in files)), []).append((newest(files), files))
    for (crate, _), gens in kinds.items():
        gens.sort(reverse=True); kept[crate] = kept.get(crate, 0) + 1
        for _, files in gens[1:]:
            for f in files: freed += size(f); os.unlink(f)
    folders = {}
    for d in os.listdir(inc) if os.path.isdir(inc) else []:
        c = d.rsplit("-", 1)[0]
        if c in kept: folders.setdefault(c, []).append((newest([os.path.join(inc, d)]), os.path.join(inc, d)))
    for c, ds in folders.items():
        for _, d in sorted(ds, reverse=True)[kept[c]:]: freed += size(d); shutil.rmtree(d)
print("mac-server: dropped %d MB of superseded generations verdict=mac_server_generations_dropped" % (freed >> 20))
PY
}

case "$VERB" in
  needed)
    # Every file the compile reads, as the compile names them, against what the push changed.
    # Anything unread means build: a spare build costs minutes, a missing one the Mac's compile.
    answer=yes; why="the last push is unknown"
    if [[ "$DIR" =~ ^[0-9a-f]{40}$ ]] && { git cat-file -e "$DIR^{commit}" 2>/dev/null || git fetch -q --no-tags --depth=1 origin "$DIR"; }; then
      if includes=$(node scripts/ci-rust-key.mjs --json --rustc none | python3 -c '
import json, sys
d = json.load(sys.stdin)
if d.get("unresolved"): sys.exit("an include that cannot be read")
print("\n".join(sorted({i["path"] for i in d["includes"] if not i["path"].startswith("crates/")})))'); then
        paths=(crates Cargo.toml Cargo.lock rust-toolchain rust-toolchain.toml .cargo scripts/mac-stubs scripts/mac-server-build.sh .github/workflows/mac-server.yml)
        while IFS= read -r p; do if [ -n "$p" ]; then paths+=("$p"); fi; done <<< "$includes"
        changed=$(git diff --name-only --no-renames "$DIR" HEAD -- "${paths[@]}")
        why="$(printf '%s\n' "$changed" | grep -c . || true) of its ${#paths[@]} inputs changed: $(printf '%s\n' "$changed" | head -3 | tr '\n' ' ')"
        [ -n "$changed" ] || answer=no
      else why="the compile's own list could not be read"; fi
    fi
    say "build=$answer: $why verdict=mac_server_needed_$answer"
    echo "build=$answer" >> "${GITHUB_OUTPUT:-/dev/stdout}" ;;
  fetch)
    # The newest saved build on the branch. The branch narrows the search; `unpack` checks who
    # really made it before using it. Eight connections: one took 51 to 95 s for 1.9 GB, eight 16 s.
    # Without it this build is cold, not failed.
    t=$(date +%s); branch="${3:?branch}"; mkdir -p "$DIR"; api="repos/$GITHUB_REPOSITORY/actions/artifacts"
    id=$(gh api "$api?name=mac-server-warm&per_page=30" --jq "[.artifacts[] | select(.workflow_run.head_branch == \"$branch\" and (.expired | not))] | sort_by(.created_at) | last | .id // empty" || true)
    [ -n "$id" ] || { say "no saved build on $branch verdict=mac_server_fetch_none"; exit 0; }
    url=$(curl -s -o /dev/null -w '%{redirect_url}' -H "Authorization: Bearer $GH_TOKEN" "https://api.github.com/$api/$id/zip" || true)
    size=$(curl -s -r 0-0 -D - -o /dev/null "$url" | tr -d '\r' | sed -nE 's/^[Cc]ontent-[Rr]ange:.*\///p' || true)
    if [[ "$size" =~ ^[0-9]+$ ]]; then
      part=$(( size / 8 + 1 ))
      for i in 0 1 2 3 4 5 6 7; do curl -sf --retry 3 --max-time 300 -r "$(( i * part ))-$(( (i + 1) * part - 1 ))" -o "$DIR.part$i" "$url" & done; wait
      cat "$DIR".part? > "$DIR.zip" 2>/dev/null || true; rm -f -- "$DIR".part?
      if [ "$(stat -c %s "$DIR.zip")" = "$size" ] && unzip -q "$DIR.zip" -d "$DIR"; then
        rm -f -- "$DIR.zip"; say "fetched saved build $id, $size bytes in $(( $(date +%s) - t ))s verdict=mac_server_fetched"; exit 0
      fi
    fi
    rm -rf -- "${DIR:?}" "$DIR.zip"; say "WARN saved build $id could not be fetched; building cold verdict=mac_server_fetch_failed" ;;
  unpack)
    if [ ! -s "$DIR/target.tar.zst" ]; then say "nothing to reuse; this build is cold verdict=mac_server_cold"; exit 0; fi
    t=$(date +%s)
    # The same workflow, on main, on a GitHub-hosted machine. Its commit is an older one, so
    # that alone is not pinned; the archive is checked before anything reads it.
    if ! gh attestation verify "$DIR/target.tar.zst" --bundle "$DIR/attestation.jsonl" --repo "$GITHUB_REPOSITORY" \
         --signer-workflow "$GITHUB_REPOSITORY/.github/workflows/mac-server.yml" --source-ref refs/heads/main \
         --deny-self-hosted-runners > /dev/null; then
      rm -rf -- "${DIR:?}"
      say "WARN the cached build is not attested by this workflow on main; deleted, building cold verdict=mac_server_cache_refused"
      exit 0
    fi
    tar -I 'zstd -T0' -xf "$DIR/target.tar.zst"
    rm -rf -- "${DIR:?}"
    # cargo compares file times. A checkout stamps every file now, which would rebuild all of
    # our crates: give every file one old time, then stamp whole crates that changed since the
    # cached commit (whole, because rust-embed cannot see a file that was added).
    from=$(cat target/built-from 2>/dev/null || true)
    if [ -n "$from" ] && git cat-file -e "$from^{commit}" 2>/dev/null; then
      git ls-files -z | xargs -0 touch -h -d 2020-01-01
      changed=$(git diff --name-only --no-renames "$from" HEAD)
      printf '%s\n' "$changed" | sed -n 's|^\(crates/[^/]*\)/.*|\1|p' | sort -u | while read -r c; do
        if [ -d "$c" ]; then git ls-files -z -- "$c" | xargs -0 touch -h; fi
      done
      printf '%s\n' "$changed" | while read -r f; do if [ -e "$f" ]; then touch -h -- "$f"; fi; done
      say "reusing the build of $from ($(printf '%s\n' "$changed" | grep -c .) files changed since) in $(( $(date +%s) - t ))s verdict=mac_server_warm"
    else
      say "the cached build's commit '${from:-unknown}' is not in the last 200; every crate of ours is rebuilt verdict=mac_server_warm_unknown_base"
    fi ;;
  build)
    mkdir -p "$DIR"
    sudo rm -rf /usr/share/dotnet /usr/local/lib/android /opt/ghc &
    cat > "$DIR.pins" <<'PINS'
ziglang==0.17.1 --hash=sha256:b7c5f02fccd40f89b999ee16a1f5ddced56e6182370f8affe494bcf8a28cf07e
cargo-zigbuild==0.25.1 --hash=sha256:1d6647f41e8557538f15504031eb1029ca61b7e6d892dcadb01bb03a15a3abd2
PINS
    python3 -m venv "$DIR.venv"
    "$DIR.venv/bin/pip" install -q --disable-pip-version-check --no-deps --only-binary :all: --require-hashes -r "$DIR.pins"
    export PATH="$DIR.venv/bin:$PATH"
    # The pinned compiler and the target only: rust-toolchain.toml also lists clippy, rustfmt.
    # Once more from nothing when it fails: rustup refused a half-installed toolchain on one
    # of the first two arm64 runs ("detected conflict: bin/cargo-clippy", run 51894761745).
    RUSTUP_TOOLCHAIN=$(sed -n 's/^channel = "\(.*\)"$/\1/p' rust-toolchain.toml); export RUSTUP_TOOLCHAIN
    [ -n "$RUSTUP_TOOLCHAIN" ] || { say "rust-toolchain.toml names no channel"; exit 1; }
    toolchain() { rustup toolchain install "$RUSTUP_TOOLCHAIN" --profile minimal --target "$TARGET" --no-self-update; }
    if ! toolchain; then
      say "WARN rustup failed; installing $RUSTUP_TOOLCHAIN again from nothing verdict=mac_server_rustup_retry"
      rustup toolchain uninstall "$RUSTUP_TOOLCHAIN" || true
      toolchain
    fi
    t=$(date +%s); say "tools ready $(( t - ${T0:-t} ))s after the start"
    # This one compile needs about all of the machine's 16 GB. Without swap the kernel, or
    # GitHub's own watch, ended it: "shutdown signal", exit 143 (runs 52021163712, 52021850527).
    if sudo fallocate -l 16G /swap-build 2>/dev/null && sudo chmod 600 /swap-build && sudo mkswap /swap-build >/dev/null && sudo swapon /swap-build; then
      say "swap added: $(free -m | awk '/^Mem/{m=$2} /^Swap/{print m " MB of memory, " $2 " MB of swap"}') verdict=mac_server_swap"
    else
      say "WARN no swap could be added; the compile has the memory alone verdict=mac_server_swap_failed"
    fi
    # The least memory left while it compiled, so the next step toward the ceiling is seen. A build
    # that dies says it too: as it goes for each 512 MB lost below 2 GB, because a machine that is
    # shut down may never reach the end of this script, and once more when the script ends.
    mem_watch() {
      local m said=2048
      while m=$(awk '/^MemAvailable/{print int($2/1024)}' "${MEMINFO:-/proc/meminfo}") && [ -n "$m" ]; do
        echo "$m" >> "$DIR.mem"
        [ "$m" -gt $(( said - 512 )) ] || { said=$m; say "memory: $m MB left while compiling verdict=mac_server_memory_low"; }
        sleep "${MEM_EVERY_S:-2}"
      done
    }
    mem_report() {
      kill "$watch" 2>/dev/null || true
      [ -z "${mem_said:-}" ] || return 0
      mem_said=1
      if [ -s "$DIR.mem" ]; then
        say "memory: least available $(awk 'NR==1||$1<m{m=$1} END{print m}' "$DIR.mem") MB, swap in use at the end $(free -m 2>/dev/null | awk '/^Swap/{print $3}') MB measured=true n_considered=$(awk 'END{print NR}' "$DIR.mem") verdict=mac_server_memory"
      else
        say "WARN memory: not measured while compiling measured=false n_considered=0 verdict=mac_server_memory"
      fi
      rm -f -- "$DIR.mem"
    }
    rm -f -- "$DIR.mem"; mem_watch & watch=$!
    trap mem_report EXIT
    S="$PWD/scripts/mac-stubs"
    export CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS="-Clink-arg=-F$S -Clink-arg=-L$S"
    unset SDKROOT GH_TOKEN ACTIONS_ID_TOKEN_REQUEST_TOKEN ACTIONS_ID_TOKEN_REQUEST_URL
    cargo zigbuild --locked --target "$TARGET" --profile deploy -p amux-server
    built=$(( $(date +%s) - t ))
    mem_report
    git rev-parse HEAD > target/built-from
    B="target/$TARGET/deploy/amux-server"
    [ "$(head -c 8 "$B" | od -An -tx1 | tr -d ' \n')" = cffaedfe0c000001 ] || { say "$B is not an arm64 Mac program"; exit 1; }
    zstd -q -T0 -6 -f "$B" -o "$DIR/amux-server.zst"
    printf '{"sha":"%s","build_s":%d,"job_s":%d,"bytes":%d}\n' "$(git rev-parse HEAD)" "$built" \
      "$(( $(date +%s) - ${T0:-t} ))" "$(stat -c %s "$B")" | tee "$DIR/facts.json"
    say "built in ${built}s, $(stat -c %s "$DIR/amux-server.zst") bytes to send verdict=mac_server_built" ;;
  pack)
    rm -rf -- "${DIR:?}"; mkdir -p "$DIR"
    superseded_generations
    # Only the newest incremental tree of each crate: cargo keeps the superseded ones.
    for d in target/*/deploy/incremental/* target/deploy/incremental/*; do
      [ -d "$d" ] || continue
      ls -1dt "$d"/s-* 2>/dev/null | grep -v '\.lock$' | tail -n +2 | while read -r old; do rm -rf -- "$old"; done
    done
    have=(); for p in $KEEP; do if [ -e "$p" ]; then have+=("$p"); fi; done
    tar -I 'zstd -T0 -3' -cf "$DIR/target.tar.zst" "${have[@]}"
    say "packed $(du -sm target | cut -f1) MB into $(stat -c %s "$DIR/target.tar.zst") bytes verdict=mac_server_packed" ;;
  *) echo "unknown verb $VERB" >&2; exit 2 ;;
esac
