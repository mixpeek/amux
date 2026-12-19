---
description: Work with Google's Gemini Notebook (notebook.google.com, formerly NotebookLM) from amux. Create a notebook, add files, URLs, text and YouTube as sources, ask it grounded questions, generate briefings, audio and video overviews, slides, mind maps, quizzes and flashcards, and download any of it, or a whole notebook, to a local folder. Use when the owner asks for a notebook, NotebookLM or Gemini Notebook, or to turn a set of docs into a briefing, podcast or study material.
allowed-tools: Bash
argument-hint: [what to do, e.g. "notebook from research/x/*.md, briefing + audio, save to research/x/notebook"]
amux-managed: true
---

# /google-notebook: Gemini Notebook from amux

Gemini Notebook has no public API. This skill drives the owner's own account
through `notebooklm-py` (pinned), which speaks the web app's own requests, and
takes its Google sign-in from the owner's Chrome through amux's CDP relay. No
password is typed and nothing is clicked in a browser. Every command below goes
through one helper, `gnb`, which installs the library on first use and renews
the sign-in when it has lapsed.

## 0. The helper

If `~/.amux/google-notebook/gnb` is missing, create it from this copy:

```bash
mkdir -p ~/.amux/google-notebook && cat > ~/.amux/google-notebook/gnb <<'SCRIPT'
#!/bin/bash
# gnb: Gemini Notebook for amux (skills/google-notebook.md).
#   gnb setup                 install notebooklm-py (pinned) in its own venv
#   gnb auth                  take the Google sign-in from the owner's Chrome (amux cdp)
#   gnb pull <notebook> [dir] save a whole notebook locally: sources, notes, chat, every artifact
#                             (dir defaults to ~/.amux/google-notebook/notebooks/<notebook id>)
#   gnb <notebooklm args...>  anything else goes to the notebooklm CLI, signed in
# Every run appends one line to ~/.amux/google-notebook/gnb.log.
V=0.8.7
D="$HOME/.amux/google-notebook"; VENV="$HOME/.amux/venvs/google-notebook"; N="$VENV/bin/notebooklm"
LOG="$D/gnb.log"; mkdir -p "$D"
log() { echo "$(date '+%F %T') $*" >> "$LOG"; }
setup() {
  "$N" --version 2>/dev/null | grep -q "$V" && return 0
  python3 -m venv "$VENV" && "$VENV/bin/pip" install -q --retries 8 --timeout 60 "notebooklm-py==$V" \
    || { log "verdict=setup_failed"; echo "gnb: could not install notebooklm-py $V" >&2; return 2; }
  log "verdict=setup_ok version=$V"
}
auth() {
  local t rc
  t=$(amux cdp open https://notebook.google.com/ 2>/dev/null | awk '/Opened new tab:/{print $4}')
  if [ -z "$t" ]; then
    log "verdict=auth_no_chrome"
    echo "gnb: could not open a tab in the owner's Chrome (amux cdp relay shows why; Chrome must be running and allow debugging)" >&2
    return 3
  fi
  amux cdp evalraw "$t" Network.getAllCookies '{}' 2>/dev/null | python3 -c '
import json, sys
d = json.load(sys.stdin)
c = d.get("cookies") or d.get("result", {}).get("cookies") or []
keep = [x for x in c if x.get("domain", "").lstrip(".").endswith("google.com")]
print(json.dumps({"cookies": [{k: x.get(k) for k in ("name", "value", "domain", "path", "expires", "httpOnly", "secure", "sameSite")} for x in keep]}))' \
    | "$N" auth import-cookies - --quiet >/dev/null 2>&1
  rc=$?
  amux cdp close "$t" >/dev/null 2>&1
  if [ $rc -ne 0 ] || ! "$N" auth check --test --passive >/dev/null 2>&1; then
    log "verdict=auth_failed"
    echo "gnb: Chrome is not signed in to Google for notebook.google.com; the owner signs in once in Chrome, then rerun" >&2
    return 4
  fi
  log "verdict=auth_ok"
}
signed_in() { "$N" auth check --test --passive >/dev/null 2>&1 || auth; }
pull() {
  local nb="$1" dir="${2:-$D/notebooks/$1}" t
  [ -n "$nb" ] || { echo "usage: gnb pull <notebook id> [dir]" >&2; return 2; }
  mkdir -p "$dir/sources" "$dir/artifacts"
  "$N" metadata -n "$nb" --json > "$dir/notebook.json" || return 1
  "$N" source list -n "$nb" --json | python3 -c '
import json, sys
d = json.load(sys.stdin); s = d if isinstance(d, list) else d.get("sources", [])
for x in s:
    t = "".join(c if c.isalnum() or c in " ._-" else "-" for c in (x.get("title") or x["id"])).strip(" .") or x["id"]
    print(x["id"] + "\t" + t)' | while IFS="$(printf '\t')" read -r sid title; do
    "$N" source fulltext -n "$nb" "$sid" -o "$dir/sources/$title.txt" --force >/dev/null
  done
  "$N" note list -n "$nb" --json > "$dir/notes.json"
  "$N" history -n "$nb" --json --show-all > "$dir/chat.json" 2>/dev/null
  for t in report audio video slide-deck mind-map infographic quiz flashcards data-table; do
    "$N" download "$t" -n "$nb" --all "$dir/artifacts/$t/" >/dev/null 2>&1 || rmdir "$dir/artifacts/$t" 2>/dev/null
  done
  log "verdict=pull_ok notebook=$nb dir=$dir files=$(find "$dir" -type f | wc -l | tr -d ' ')"
  find "$dir" -type f | sort
}
case "$1" in
  setup) setup ;;
  auth) setup && auth ;;
  pull) shift; setup && signed_in && pull "$@" ;;
  ""|-h|--help) sed -n 2,7p "$0" ;;
  *) setup && signed_in || exit $?; log "cmd=$1 $2"; exec "$N" "$@" ;;
esac
SCRIPT
chmod +x ~/.amux/google-notebook/gnb
```

`gnb auth` opens one background tab in the owner's Chrome, copies its Google
sign-in to `~/.notebooklm` (owner-only file), and closes the tab. If Chrome is
not signed in to Google, that sign-in is the owner's to do once; say so, and do
not try a password.

## 1. Make a notebook and add sources

```bash
G=~/.amux/google-notebook/gnb
NB=$($G create "Title the owner will recognise" --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["notebook"]["id"])')
$G source add -n "$NB" --type file /abs/path/doc.md --title "doc.md" --timeout 120
$G source add -n "$NB" https://example.com/page          # a URL
$G source add -n "$NB" https://youtube.com/watch?v=...    # a video
$G source add -n "$NB" --type text "pasted notes" --title "Notes"
$G source wait -n "$NB" <source id>                       # or: $G source list -n "$NB" --json (status ready)
```

Upload committed bytes, not a peer's half-written working file: export with
`git show origin/main:<path> > /tmp/...` first. Title each source with its real
path (`--title "server/standalone/README.md"`): the notebook cites by title, and
a made-up title ("minipeek-README.md" for the standalone image's README) is
repeated as fact in every output. Add the newest docs: a strategy doc that
still describes a dropped design produces a briefing that describes it too. Files go to the owner's Google
account, so add only what the owner asked for; customer data needs the owner's
say-so.

## 2. Ask it

```bash
$G ask -n "$NB" "the question" --json        # .answer, with citations to sources
$G ask -n "$NB" "follow-up" -c <conversation id>
$G ask -n "$NB" "..." --save-as-note -t "Note title"
```

Quote the answer with its citations; a claim with no citation is the model's,
not the sources'.

## 3. Studio outputs

Treat every generated output as a draft. Tested on 2026-12-05 against the
minipeek and MVS-format work, a briefing doc got the numbers right and still
stated plans as built (adaptive routing, readers not yet written), sharpened
claims the sources did not make ("byte-for-byte"), and called a public repo
unreleased. Ask for the distinction up front, and have the source material's
owner (the worker or person who wrote it) check the result before it is
shared:

```bash
$G generate report -n "$NB" --format custom "Briefing for <reader>. Mark every claim as BUILT (with the source line that shows it exists) or PLANNED; never state a plan as working; quote numbers exactly as the sources give them." --wait --timeout 600
```

```bash
$G generate report -n "$NB" --format briefing-doc --wait --timeout 600   # or study-guide, blog-post, custom "<prompt>"
$G generate audio -n "$NB" --no-wait        # a podcast-style overview; several minutes
$G generate video -n "$NB" --no-wait
$G generate slide-deck -n "$NB" --no-wait
$G generate mind-map -n "$NB"
$G generate quiz -n "$NB" ; $G generate flashcards -n "$NB"
$G artifact list -n "$NB" --json            # status of each; $G artifact wait <id>
```

## 4. Download locally

```bash
$G download report -n "$NB" ./out/briefing.md
$G download audio -n "$NB" ./out/overview.m4a   # audio comes as .m4a
$G download mind-map -n "$NB" ./out/mind-map.json
$G pull "$NB" [dir]   # everything: notebook.json, sources/<title>.txt, notes.json, chat.json, artifacts/<type>/
                      # dir defaults to ~/.amux/google-notebook/notebooks/<id>
```

Every notebook gets one local file, `notebook.md`, in the folder its outputs go
to. Write it as soon as the sources are in, before any audio or video is done,
and add each output when it arrives:

```markdown
# <notebook title>

Notebook: [<title>](https://notebook.google.com/notebook/<id>), created <date>.

## Sources
- <title>: <path or URL>

## Prompts
- <each prompt, or the file it is in>

## Output
- [<file name>](<file name>): <length or size>, or "generating, started <time>"
```

If the folder the owner keeps these in has its own rules (a README beside the
other notebooks), follow them.

Text outputs (reports, notes, chat) can go in the repo the work belongs to and
be committed there. Audio, video and slide files are large: keep them out of
git (the default folder, or a path the owner names). Give the owner the
absolute path of each file.

## 5. Report

Answer with a link to the local `notebook.md`: its absolute path, alone on its
own line, which amux shows as a link that opens the file.

```
/abs/path/to/<subject>/notebook.md
```

Put each finished output's absolute path on its own line the same way. The
Google address is in `notebook.md`; do not give it as the answer, since it
needs the owner's Google sign-in and is not the local copy. Then say what went
in and what came out.

Audio and video take minutes. If one is still generating, say so, then finish
the job: wait for it (`$G artifact wait <id> -n "$NB"`), download it, add it to
`notebook.md`, and report again with its path.

If a step failed, say which one and the line `~/.amux/google-notebook/gnb.log`
recorded for it.
