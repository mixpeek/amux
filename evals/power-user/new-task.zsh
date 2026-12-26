# The way a team starts a task today: a zsh function that makes a worktree from
# the shared branch, links per-service config, and starts a worker in it. Kept
# as a team would write it. amux has to fit it, not the other way round.
newtask() {
  local REPO_DIR="$HOME/workspace/shop"
  local WORKSPACE="$HOME/workspace"
  local -a DEFAULT_WORKER_FLAGS=(--model claude-opus-5-6 --permission-mode auto)
  local BRANCH_NAME=""
  if [[ $# -gt 0 && "$1" != -* ]]; then BRANCH_NAME="$1"; shift; fi
  local -a WORKER_FLAGS
  WORKER_FLAGS=("$@")
  [ ${#WORKER_FLAGS[@]} -eq 0 ] && WORKER_FLAGS=("${DEFAULT_WORKER_FLAGS[@]}")
  if [ -z "$BRANCH_NAME" ]; then
    local ADJECTIVES=(red blue green amber) NOUNS=(house river forest tower)
    BRANCH_NAME="${ADJECTIVES[$((RANDOM % 4 + 1))]}-${NOUNS[$((RANDOM % 4 + 1))]}-$(printf "%05d" $((RANDOM)))"
  fi
  BRANCH_NAME=$(echo "$BRANCH_NAME" | tr '[:upper:]' '[:lower:]')
  local FULL_BRANCH="sam/$BRANCH_NAME" WORKTREE_DIR="$WORKSPACE/shop--${BRANCH_NAME}"
  git check-ref-format "refs/heads/$FULL_BRANCH" || return 1
  [ -d "$WORKTREE_DIR" ] && { echo "Error: Directory already exists: $WORKTREE_DIR"; return 1; }

  # The worker is named after the branch. Check it is free before making anything.
  local WORKER_NAME="${BRANCH_NAME//[^a-z0-9_-]/-}"
  if [ -f "${CC_HOME:-$HOME/.amux}/sessions/$WORKER_NAME.env" ]; then
    echo "Error: amux worker '$WORKER_NAME' already exists"; return 1
  fi
  git -C "$REPO_DIR" worktree prune
  git -C "$REPO_DIR" fetch -q origin staging || return 1
  git -C "$REPO_DIR" worktree add -q -b "$FULL_BRANCH" "$WORKTREE_DIR" origin/staging || return 1

  # Per-service secrets config, linked by id (nothing secret in it).
  local svc
  for svc in web api; do
    printf '{\n  "workspaceId": "ws-%s",\n  "defaultEnvironment": "dev"\n}\n' $svc > "$WORKTREE_DIR/$svc/.secrets.json"
  done
  if amux register "$WORKER_NAME" --dir "$WORKTREE_DIR" "${WORKER_FLAGS[@]}" && amux start "$WORKER_NAME" --detach; then
    echo "  Worker:    $WORKER_NAME (running)"
  else
    echo "  Could not create or start amux worker '$WORKER_NAME'"; return 1
  fi
  cd "$WORKTREE_DIR"
}
