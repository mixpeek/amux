#!/usr/bin/env bash
# Is the platform built? The goal checker for docs/design/platform-plan.md (AMUX_GOAL_CHECK).
# Exit 0: every row is met on the commit this server runs. 1: not yet. 2: it could not tell.
exec python3 -I "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/platform.py" "$@"
