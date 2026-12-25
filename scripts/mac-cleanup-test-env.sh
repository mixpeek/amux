# Sourced by the test-mac-cleanup-*.sh suites that run scripts/mac-cleanup-tick.sh:
# what keeps a test off this machine's live state. One copy: these lines were
# pasted into 16 suites, so a setting added to the tick needed 16 edits and one
# missed would have let a test reach real worktrees (vision review, 2026-12-23).
# A suite that needs its own value sets it after sourcing this.

# Never the live worktrees: each full run spent up to 120 s on them and could remove one.
export AMUX_CLEANUP_WORKTREE_ROOTS=/nonexistent/amux-test@1 AMUX_CLEANUP_WORKTREE_REPOS=/nonexistent/amux-test AMUX_CLEANUP_WORKTREE_TASK_GLOB=""
# Never a detached pass: it would outlive the suite that started it.
export AMUX_CLEANUP_TEMP_PASS_S="${AMUX_CLEANUP_TEMP_PASS_S:-0}" AMUX_CLEANUP_BUILD_PASS_S="${AMUX_CLEANUP_BUILD_PASS_S:-0}"
# Nor the live hand-over flag, which would make the arm under test stand down.
export AMUX_CLEANUP_WORKTREE_HANDOVER=/nonexistent/amux-test
# Under a full disk each run hunted real large files for 2 minutes.
export AMUX_CLEANUP_WRITERS_BUDGET_S="${AMUX_CLEANUP_WRITERS_BUDGET_S:-1}"
