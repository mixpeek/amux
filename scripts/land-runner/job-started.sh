#!/usr/bin/env bash
# Runs before every job on an amux-land runner (ACTIONS_RUNNER_HOOK_JOB_STARTED).
# A non-zero exit ends the job before its first step.
#
# The repository is public. scripts/ci-self-hosted-guard.py checks the workflows on main, but a
# fork's pull request runs the FORK's workflow files, and one of those can name this runner's
# label. The runner sets the three variables below itself, so a workflow cannot forge them.
# A workflow_dispatch takes write access to the repository.
set -u
want_repo="mixpeek/amux"
event="${GITHUB_EVENT_NAME:-}" repo="${GITHUB_REPOSITORY:-}" ref="${GITHUB_WORKFLOW_REF:-}"
if [ "$repo" = "$want_repo" ] && [ "$event" = workflow_dispatch ]; then
  case "$ref" in
    "$want_repo/.github/workflows/land.yml@refs/heads/land-ci/"*|"$want_repo/.github/workflows/land.yml@refs/heads/main")
      echo "verdict=land_runner_job_accepted event=$event workflow=$ref"
      exit 0 ;;
  esac
fi
echo "::error::verdict=land_runner_job_refused event=${event:-none} repo=${repo:-none} workflow=${ref:-none}: this runner takes only land.yml, started by workflow_dispatch"
exit 1
