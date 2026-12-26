# rmux: the terminals workers run in

Every worker, Home Work terminal and sidecar runs in a terminal amux keeps itself.
Until December 2026 that was tmux. `crates/rmux` is the part of tmux amux used, in
Rust, one small process per terminal.

## Why

macOS shares CPU by launchd job. Every worker ran under one tmux server, so the
whole fleet had one job's share. Measured 2026-12-24 with 60 workers at load 104 to
124: a process that only burns CPU got 0.13 of a core there and 0.98 in a job of its
own, and the same Claude start took 5.6 to 8.7 s to submit its prompt against 0.6 to
0.7 s. One server was also one crash: on 2026-10-29 and 2026-12-21 every worker went
at once.

## Shape

- **One process per terminal** (`host.rs`): it holds the pty, the screen, the
  history (as text, not cells) and the worker's log, and answers on a socket in
  `~/.amux/run/rmux`. It is a launchd job, or a systemd user scope.
- **tmux's command line** (`front.rs`): the server puts a link named `tmux` first on
  its own PATH and every worker's, so the server, the CLI, hooks and scripts call it
  as before. In the server the same code answers without starting a process
  (`crates/amux-server/src/rmux.rs`).
- **The program is the server's own binary** under another name, because macOS ties a
  worker's access to folders to that binary's signature.
- **The screen** is `vendor/vt100`, changed to follow tmux on wrapping, clearing,
  scroll regions and tabs.

## Asleep

A stopped or paused worker has no process. Its terminal writes its text to a `.nap`
file and ends (`nap.rs`). Peek reads the file; the next start goes on under the old
text. No environment is written, because it can hold keys.

## When one dies

A terminal leaves a `.run` record while it lives. A record whose process is gone is
a crash: the `terminal-recovery` job logs `verdict=terminal_host_lost` and starts
that worker again, at most three times an hour. The others are not touched.

Each terminal writes why it ended to `rmux.log` in the same folder: the program's exit
code or signal, a close that was asked for, or a fault in rmux itself. The log is rolled
at 4 MB.

If something deletes a socket, a record or the whole folder, the terminal puts them back
within about ten seconds and its program runs on. Terminals outside the workers' folder
(tests) end when their folder is deleted, and workers' terminals end when amux's home is.

A program that stops reading its input cannot hold up its terminal. Its screen stays
readable, and keys for it are refused after eight seconds with "the program is not
reading its input", inside the ten seconds a caller waits. Part of a long text may have
reached the program by then.

## When the server goes

A terminal does not need the amux server. On macOS it is a launchd job of its own; on
Linux it has a systemd scope of its own, or runs under a unit with `KillMode=process`.
Its socket, screen, history and log are its own too. While the server is stopped, killed,
frozen or removed, the agent goes on working, and `tmux attach`, `send-keys` and
`capture-pane` still reach it. A viewer that stops reading is let go. Claude's hooks let
the work through when the server does not answer; a frozen server costs each one a few
seconds.

What waits for the server: messages sent through amux, the dashboard, schedules, and
starting a worker again if its own terminal dies in that time. When the server is back it
finds the running terminals by their sockets and starts no second agent.

`e2e/chaos/server-down-workers.mjs` proves this for each way the server can go. CI runs it
on Linux; run it on a Mac for the launchd part.

## Leaving tmux

A worker still in a tmux server is answered through it (`front::old`). A stopped
one comes over with its text when it starts. `AMUX_RMUX_MOVE_IDLE=1` restarts idle
ones, one at a time, by the checks behind "stop idle workers"
(`runtime_jobs/idle_reaper.rs`), and each resumes its conversation. Isolated, pinned and
orchestrator workers move too. One that works, waits on someone, runs a job, holds
unsent text or a wake-up stays until that is over (`verdict=rmux_move_held` says which).
A worker stopped to move and not yet started is started before any other moves, also
after a server restart (`verdict=rmux_move_finished`).

## A new version under running workers

A terminal keeps the program it began with, so a fix used to reach a worker only when it
restarted. After a deploy the server now asks each terminal to go on as the new program
(`update-host`, `rmux::handover`): the host writes its screen, history and settings to a
file with no name and replaces itself by `exec`. It is the same process, so the pty, the
worker, the socket, open connections and the launchd job stay.

- The new program first reads the state in a process of its own. One that cannot is
  never switched to, and the terminal goes on as it was.
- The quietest terminal is tried first. If it does not come back with the same worker, no
  other is touched until the next build (`terminal_update_stopped`).
- A terminal someone is attached to waits (`terminal_update_held`).
- A terminal from before this existed is updated when its worker next starts.
- `amux resources` shows how many are on the installed version, and any that do not
  answer. `AMUX_RMUX_UPDATE=0` turns it off.

`crates/rmux/tests/handover.rs` replaces a program 25 times while its worker prints, is
typed to and is read, and counts every line. `e2e/chaos/server-crash.mjs` does it to a
server's workers.

## After the machine restarts

A restart ends every terminal. The records say which ran, and each worker's last report
whether it was in a turn. Those are written to `run/cut-off` before the server listens;
`amux start-all` starts them first, and each is told once that its turn was cut off
(`worker_after_restart`). One that is not back in 15 minutes is named by `amux resources`.
`fleet-boot.sh` asks again while any start fails. Isolated workers are not written to.

## Going back

There is no switch: with one, half of amux would look in tmux and half in rmux, and a
worker would be started a second time beside itself. To go back, end rmux's terminals first
(`RMUX_CLOSE_FLEET=1 ~/.amux/shims/rmux/tmux kill-server`; conversations are on disk), then
revert the commit. Workers start in tmux again and resume.

## Proof

- `crates/rmux/tests/`: the program end to end, the log byte for byte against the
  Python writer it replaced, and random output at sizes down to one cell.
- amux's own terminal tests and `e2e/chaos` run on it (`scripts/ci-rmux.sh`).
