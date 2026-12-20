#!/usr/bin/env bash
# test-vision-review.sh [amux]: the Vision: trailer check on the land hot path, and
# scripts/vision_review.py, the after-land review (owner, 2026-12-19). Runs the CLI's
# own functions and the shipped reviewer on a small repository, with stand-ins for
# the model and for `amux send`.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"; AM="${1:-$ROOT/amux}"; VR="$ROOT/scripts/vision_review.py"
fail=0; failed=""; ok() { echo "ok   $*"; }; bad() { echo "FAIL $*"; fail=1; failed="$failed; ${*:0:80}"; }
H="$(mktemp -d "${TMPDIR:-/tmp}/vrt.XXXXXX")"; trap 'rm -rf "$H"' EXIT
sed -n '/^_land_vision_trailers() {/,/^}/p;/^_land_vision_review() {/,/^}/p;/^_amux_cli_dir() {/,/^}/p' "$AM" > "$H/fns.sh"
_land_log() { echo "LOG $*" >> "$H/land.log"; }
source "$H/fns.sh"
type _land_vision_trailers >/dev/null 2>&1 || { echo "FAIL the CLI has no _land_vision_trailers"; exit 1; }
export HOME="$H/home"; mkdir -p "$HOME"
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
g() { git -C "$H/w" "$@"; }
commit() { g add -A; g commit -q -F - <<<"$1"; }

# ---- a repository with the contract on main
git init -q --bare "$H/proj.git"; git init -q "$H/w"; g remote add origin "$H/proj.git"
mkdir -p "$H/w/ci/vision-review" "$H/w/a/b"
printf '# v\n\n### A1. First rule\n\n### A2. Second rule\n' > "$H/w/VISION.md"
echo root > "$H/w/CLAUDE.md"; echo "folder rule" > "$H/w/a/CLAUDE.md"; echo x > "$H/w/a/b/f.txt"
cp "$ROOT/ci/vision-review/prompt.md" "$ROOT/ci/vision-review/verdict.json" "$H/w/ci/vision-review/"
printf 'inputs:\n  - VISION.md   # the rules\n  - CLAUDE.md\nnotify: vision-owner\n' > "$H/w/ci/vision-review/inputs.yaml"
commit "start"; g push -q origin HEAD:refs/heads/main; g fetch -q origin

# ---- 1. the trailer check
cd "$H/w" || exit 1
echo 1 >> a/b/f.txt; commit "$(printf 'no trailer here\n\nAmux-Session: lane-a')"
rc=0; out="$(_land_vision_trailers origin main HEAD 2>&1)" || rc=$?
{ [ $rc = 3 ] && grep -q 'land_vision_trailer_missing' <<<"$out" && grep -q 'no trailer here' <<<"$out"; } && ok "a commit with no Vision: trailer is refused and named" || bad "rc=$rc: $out"
{ grep -q '^  A1 First rule' <<<"$out" && grep -q 'A2 Second rule' <<<"$out"; } && ok "the refusal lists the invariants to choose from" || bad "no invariant list: $out"
grep -q "AMUX_AMEND_EXPECT=$(git rev-parse HEAD) git commit --amend --no-edit --trailer 'Vision: <ids>'" <<<"$out" && ok "and says how to add one" || bad "no recipe: $out"
g commit -q --amend --no-edit --trailer 'Vision: A1'
_land_vision_trailers origin main HEAD >/dev/null 2>&1 && ok "the same commit with a trailer passes" || bad "refused with a trailer"
echo 2 >> a/b/f.txt; commit "$(printf 'empty trailer\n\nVision:\nAmux-Session: lane-a')"
_land_vision_trailers origin main HEAD >/dev/null 2>&1 && bad "an empty trailer passed" || ok "an empty Vision: is refused"
g commit -q --amend -F - <<<"$(printf 'typo\n\nVision: none (a typo)\nAmux-Session: lane-a')"
_land_vision_trailers origin main HEAD >/dev/null 2>&1 && ok "Vision: none (<why>) passes" || bad "none refused"
git commit -q --amend -F - <<<"$(printf 'x\n\nVision: A2\n\nAdded-By-A-Hook: y\nAmux-Session: lane-a')"
_land_vision_trailers origin main HEAD >/dev/null 2>&1 && ok "a Vision: line above a hook's own trailer block counts" || bad "a Vision: line outside git's trailers was refused"
git commit -q --amend -F - <<<"$(printf 'x\n\nThe Vision: A2 idea\nAmux-Session: lane-a')"
out="$(_land_vision_trailers origin main HEAD 2>&1)" && bad "a mention inside a sentence passed" || ok "a mention inside a sentence does not count"
echo 2b >> a/b/f.txt; commit "$(printf 'second bad one\n\nAmux-Session: lane-a')"
out="$(_land_vision_trailers origin main HEAD 2>&1)" || true; { grep -q 'commits=2' <<<"$out" && grep -q 'git rebase --exec' <<<"$out"; } && ok "two missing are both named, with the recipe for a range" || bad "two: $out"
git reset -q --hard HEAD~1; git commit -q --amend -F - <<<"$(printf 'typo\n\nVision: none (a typo)\nAmux-Session: lane-a')"
# Its cost on the land's hot path is its process count, which load cannot change: a
# passing range is one git call, whatever the number of commits. Wall time is shown, not
# asserted (a 250 ms limit failed the push hook with twelve tests running at once).
mkdir -p "$H/bin"; printf '#!/usr/bin/env bash\necho x >> "%s/gitcalls"\nexec %s "$@"\n' "$H" "$(command -v git)" > "$H/bin/git"; chmod +x "$H/bin/git"
t0=$(python3 -c 'import time;print(time.time())')
PATH="$H/bin:$PATH" _land_vision_trailers origin main HEAD >/dev/null 2>&1
ms=$(python3 -c "import time;print(int((time.time()-$t0)*1000))"); n=$(wc -l < "$H/gitcalls" | tr -d ' ')
[ "$n" = 1 ] && ok "a passing range costs one git call (${ms} ms here)" || bad "a passing range costs $n git calls"
git init -q "$H/n"; git -C "$H/n" commit -q --allow-empty -m x; git -C "$H/n" update-ref refs/remotes/origin/main HEAD; git -C "$H/n" commit -q --allow-empty -m y
(cd "$H/n" && _land_vision_trailers origin main HEAD >/dev/null 2>&1) && ok "a repository without ci/vision-review/ is not asked" || bad "asked without a contract"
[ "$(grep -n '_land_vision_trailers "$remote"' "$AM" | cut -d: -f1)" -lt "$(grep -n '# LAND GATE (scripts/land_gate.py)' "$AM" | head -1 | cut -d: -f1)" ] && ok "the check runs before the gate" || bad "the check is not before the gate"

# ---- 2. the review
export AMUX_VISION_REVIEW_HOME="$H/state" AMUX_VISION_REVIEW_CLAUDE="$H/claude" AMUX_VISION_REVIEW_AMUX="$H/amux" AMUX_SESSION=lane-z AMUX_VISION_REVIEW_COMPARE_N=1
cat > "$H/claude" <<'PY'
#!/usr/bin/env python3
import json, os, sys, time
h = os.path.dirname(os.path.abspath(__file__)); p = sys.argv[sys.argv.index("-p") + 1]; sp = sys.argv[sys.argv.index("--system-prompt") + 1]
try: os.mkdir(h + "/running")
except FileExistsError: open(h + "/overlap", "w").write("two reviews at once\n")
m = sys.argv[sys.argv.index("--model") + 1]; kind = "screen" if m == "haiku" else "confirm" if "Judge only" in p else "compare"
open(h + "/calls", "a").write(json.dumps({"kind": kind, "tools": sys.argv[sys.argv.index("--tools") + 1], "folder_rule": "folder rule" in p, "vision": "### A1. First rule" in sp and "### A1. First rule" not in p, "diff": "diff --git" in p and "diff --git" not in sp, "session": os.environ.get("AMUX_SESSION", "")}) + "\n")
time.sleep(0.5)
bad = lambda i, why, fix: {"commit": "ffffffff", "invariant": i, "verdict": "violation", "path": "a/b/f.txt", "line": "+1", "reason": why, "fix": fix}
good = lambda i, why: {"commit": "ffffffff", "invariant": i, "verdict": "pass", "reason": why}
v = {"screen": [bad("A1", "cheap says broken", "cheap fix"), bad("A2", "a false alarm", "cheap fix"), good("A4", "kept"),
                {"commit": "ffffffff", "invariant": "A1", "verdict": "violation", "reason": "no line or fix"}, good("V9", "not this repo's id")],
     "confirm": [bad("A1", "strong says broken", "undo line 1"), good("A2", "fine on a second read"), bad("A7", "not asked", "x")],
     "compare": [bad("A1", "broken", "undo line 1"), bad("A3", "the cheap model missed this", "y")]}[kind]
os.rmdir(h + "/running")
print(json.dumps({"structured_output": {"verdicts": v}, "total_cost_usd": 0.02}))
PY
printf '#!/usr/bin/env bash\necho "to=$2 from=$AMUX_SESSION $(tr "\\n" " ")" >> "%s/sends"\n' "$H" > "$H/amux"; chmod +x "$H/claude" "$H/amux"
done_count() { cat "$H/state/proj/review.log" 2>/dev/null | grep -c 'verdict=vision_review_done'; }
wait_done() { for _ in $(seq 1 150); do [ "$(done_count)" -ge "$1" ] && ! kill -0 "${2:-999999}" 2>/dev/null && return 0; sleep 0.2; done; return 1; }
base=$(g rev-parse origin/main)
sleep 4 & land=$!
python3 "$VR" enqueue --repo "$H/w" --tip HEAD --from "$base" --after-pid $land --detach
python3 "$VR" enqueue --repo "$H/w" --tip HEAD --from "$base" --after-pid $land --detach
sleep 1.5; [ ! -e "$H/calls" ] && ok "nothing runs while the land is still going" || bad "the review started before the land ended"
wait_done 2 $land && ok "the review runs once the land ends" || bad "no review: $(cat "$H/state/proj/review.log" 2>/dev/null)"
kinds() { python3 -c "import json,sys,collections;c=collections.Counter(json.loads(l)['kind'] for l in open(sys.argv[1]));print(c['screen'],c['confirm'],c['compare'])" "$H/calls"; }
[ "$(kinds)" = "2 2 1" ] && ok "two lands of the same two commits: one screen and one confirm each, and the comparison stops at its count" || bad "screen confirm compare: $(kinds)"
[ ! -e "$H/overlap" ] && ok "one review of a repository at a time" || bad "two reviews ran at once"
python3 - "$H/calls" <<'PY' && ok "the model gets VISION.md, the folder's CLAUDE.md and the diff, no tools, no lane identity, and the shared part as a cacheable prefix" || bad "wrong prompt: $(cat "$H/calls")"
import json, sys
c = [json.loads(l) for l in open(sys.argv[1])]
sys.exit(0 if all(x["tools"] == "" and x["folder_rule"] and x["vision"] and x["diff"] and x["session"] == "" for x in c) else 1)
PY
python3 - "$H/state/proj/verdicts.jsonl" "$(g rev-parse --short=12 HEAD)" <<'PY' && ok "the log holds the strong model's answer on each flagged invariant, with the real commit, repo and time" || bad "log: $(cat "$H/state/proj/verdicts.jsonl")"
import json, sys
r = [json.loads(l) for l in open(sys.argv[1])]
ok = len(r) == 6 and sorted((x["invariant"], x["verdict"]) for x in r[:3]) == [("A1", "violation"), ("A2", "pass"), ("A4", "pass")] and not any("cheap" in x["reason"] for x in r) and all(x["repo"] == "proj" and x["ts"] and x["commit"] != "ffffffff" for x in r) and any(x["commit"] == sys.argv[2] for x in r)
sys.exit(0 if ok else 1)
PY
[ "$(grep -c 'verdict=vision_review_invalid' "$H/state/proj/review.log")" = 4 ] && ok "a violation with no line or fix, and another repo's id, are dropped and logged" || bad "invalid: $(grep invalid "$H/state/proj/review.log")"
{ [ "$(grep -c '^to=lane-a from=lane-z ' "$H/sends")" = 2 ] && [ "$(grep -c '^to=vision-owner ' "$H/sends")" = 0 ] && grep -q 'undo line 1' "$H/sends"; } && ok "each confirmed fix goes to the authoring lane, and notify gets no copy" || bad "sends: $(cat "$H/sends")"
[ "$(wc -l < "$H/sends" | tr -d ' ')" = 2 ] && ok "a pass and an unconfirmed violation send nothing" || bad "extra sends: $(cat "$H/sends")"
out="$(python3 "$VR" compare)"; { grep -q '^1 of 1 commits compared; haiku flagged 2, sonnet confirmed 1; missed by haiku: 1; spent today \$0.10' <<<"$out" && grep -q 'A3 a/b/f.txt' <<<"$out"; } && ok "the comparison names what the cheap model missed" || bad "compare: $out"
n0=$(wc -l < "$H/calls" | tr -d ' ')
g rm -rq ci && g commit -q -m "drop the contract"; python3 "$VR" enqueue --repo "$H/w" --tip HEAD --from "$(g rev-parse HEAD~1)"
{ [ "$(wc -l < "$H/calls" | tr -d ' ')" = "$n0" ] && grep -q 'verdict=vision_review_no_contract' "$H/state/proj/review.log"; } && ok "a commit without the contract runs no model, and says so" || bad "no contract: $(tail -2 "$H/state/proj/review.log")"
g reset -q --hard HEAD~1; echo r >> "$H/w/a/b/f.txt"; commit "amux land: regenerate 1 derived file(s) on the composed tree"; python3 "$VR" enqueue --repo "$H/w" --tip HEAD --from "$(g rev-parse HEAD~1)"
{ [ "$(wc -l < "$H/calls" | tr -d ' ')" = "$n0" ] && grep -q 'verdict=vision_review_skipped' "$H/state/proj/review.log"; } && ok "the land's own regenerate commit runs no model" || bad "regenerate: $(tail -2 "$H/state/proj/review.log")"
printf '#!/usr/bin/env bash\necho not json\n' > "$H/claude"; echo 3 >> a/b/f.txt; commit "$(printf 'x\n\nVision: A1')"
python3 "$VR" enqueue --repo "$H/w" --tip HEAD --from "$(g rev-parse HEAD~1)"
grep -q "verdict=vision_review_unmeasured sha=$(g rev-parse --short=12 HEAD)" "$H/state/proj/review.log" && ok "a model that answers nothing is logged as unmeasured, not as clean" || bad "unmeasured: $(tail -2 "$H/state/proj/review.log")"

echo 4 >> "$H/w/a/b/f.txt"; commit "$(printf 'over budget\n\nVision: A1')"; v0=$(wc -l < "$H/state/proj/verdicts.jsonl")
python3 -c "import json,sys,time;open(sys.argv[1],'a').write(json.dumps({'day':'2020-01-01','usd':500})+'\n'+json.dumps({'day':time.strftime('%Y-%m-%d'),'usd':9.9})+'\n')" "$H/state/spend.jsonl"
cat > "$H/claude" <<<"$(printf '#!/usr/bin/env bash\necho ran >> "%s/over"; echo no' "$H")"
python3 "$VR" enqueue --repo "$H/w" --tip HEAD --from "$(g rev-parse HEAD~1)"
{ grep -q "skipped: budget sha=$(g rev-parse HEAD)" "$H/state/proj/review.log" && [ ! -e "$H/over" ] && [ "$(wc -l < "$H/state/proj/verdicts.jsonl")" = "$v0" ]; } && ok "past the day's cap no model runs and the skipped sha is logged" || bad "budget: $(tail -2 "$H/state/proj/review.log")"

# ---- 3. the land starts it
(cd "$H/w" && _amux_cli_dir() { printf '%s\n%s\n' x "$H/none"; } && _land_vision_review HEAD "$base"); grep -q 'verdict=vision_review_missing' "$H/land.log" && ok "a CLI installed without the reviewer says it did not review" || bad "missing: $(cat "$H/land.log")"
(cd "$H/w" && _amux_cli_dir() { printf '%s\n%s\n' x "$ROOT"; } && export AMUX_VISION_REVIEW_HOME="$H/s2" && _land_vision_review HEAD "$base"); grep -q 'verdict=vision_review_enqueued' "$H/land.log" && ok "a land queues its commits for review" || bad "enqueue: $(cat "$H/land.log")"
: > "$H/land.log"; (cd "$H/w" && AMUX_VISION_REVIEW=0 _land_vision_review HEAD "$base"); [ ! -s "$H/land.log" ] && ok "AMUX_VISION_REVIEW=0 starts nothing" || bad "ran while off"
L="$(grep -n '_land_vision_review "$stack_tip"' "$AM" | cut -d: -f1)"; [ -n "$L" ] && sed -n "$((L-40)),${L}p" "$AM" | grep -q 'landed \$(git rev-parse' && ok "amux land starts it in the landed branch" || bad "not called after landing"

A="$(python3 -c 'import sys; sys.path.insert(0, sys.argv[1]); import vision_review as v; print(",".join(v.author_of(m) for m in ["x\n\nAmux-Session: lane-a", "x\n\nAmux-Session: (human)", "x"]))' "$ROOT/scripts")"
[ "$A" = "lane-a,," ] && ok "a hand-made commit (Amux-Session: (human)) has no author to send to" || bad "authors: $A"
# The review queued above is detached and waits for this process: stop it before cleanup.
for p in $(pgrep -f 'vision_review.py drain --repo-name proj'); do ps eww -o command= -p "$p" | grep -q "AMUX_VISION_REVIEW_HOME=$H/" && kill "$p"; done
[ "$fail" = 0 ] && echo "PASS: vision review" || echo "FAIL: vision review (${failed#; })"; exit $fail
