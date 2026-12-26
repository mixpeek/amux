<!-- rules: parent=../CLAUDE.md owner=amux-vision enforces=A4,A6,A11 -->
# scripts

The land gate, the builder, the git hooks and the Claude Code hooks, plus test harnesses.

## Shared by every lane (A11)

Every lane's push runs `git-hooks/pre-push` and every deploy runs the builder, so a change
here can stop the whole fleet. It ships with a test that can fail (`test-*.sh`, wired into
`.github/workflows/checks.yml`; `test-harness-wired.sh` refuses one that is wired to nothing)
and a way to turn it off.

- **Never write a script in place while something may be running it.** `cp` and a plain write
  truncate the same inode, and bash reads a running script by offset, so it runs a seam that
  exists in no version of the file. Replace with `scripts/atomic-replace.sh`; run committed bytes
  from a `mktemp` copy (`git show origin/main:<path> > "$(mktemp)"`).
- **Scratch files go to `mktemp`,** never a fixed `/tmp` name: every lane shares `/tmp`.

## The builder

`rust-auto-build-authority.sh` (launchd `com.amux.server-rs-builder`, every minute) picks the
newest `origin/main` commit whose required workflows passed and hands it to
`rust-auto-build.sh`, which builds it in `~/.amux/deploy-build-src`, installs it, and puts the
previous binary back if the new one does not report healthy. `rust-prebuild.sh` compiles the
tip while its CI runs. Deploy settings (`AMUX_CI_REQUIRED_WORKFLOWS`, default `checks`, set to
`gate` on this Mac in both the builder plist and server.env;
`AMUX_DEPLOY_CI_GATE`, `AMUX_DEPLOY_PREBUILD`, `AMUX_ACTIVATION_ROLLBACK`,
`AMUX_ACTIVATION_HEALTH_S`) are read from `~/.amux/server.env`. Log:
`~/.amux/logs/rust-auto-build.log`.

The launcher fetches its activation ref itself (`git fetch` of that one remote-tracking ref,
fast-forward only, no HEAD, index or file touched), at most every
`AMUX_AUTHORITY_FETCH_INTERVAL_S` (300) under `AMUX_AUTHORITY_FETCH_TIMEOUT_S` (60), so an
install where nobody lands work still follows main. A failed fetch logs
`verdict=authority_fetch_failed` and the pass decides from the ref it has.
`AMUX_AUTHORITY_FETCH=0` turns it off. `install.sh` records `AMUX_REPO_DIR` in server.env
(never over an existing value); the server accepts only a checkout holding
`crates/amux-server/Cargo.toml` there (`verdict=repo_dir_not_amux` when it passes one over).

## Installing

`site/install.sh` (served as amux.io/install.sh) gets the source without its history's files or
`site/`, then runs `install.sh`. It arrives on stdin, so a question reads `/dev/tty`, never
`[[ -t 0 ]]`. Everything it does is in `~/.amux/logs/install.log`; a stopped install logs
`verdict=install_stopped reason=`. `scripts/test-install-onboarding.py` covers both files.

Compiling amux-server takes 7 to 11 GB of memory, so a new install downloads it:
every three hours `.github/workflows/server-binaries.yml` builds the newest main commit for Mac
and Linux on both chips, runs the one-line install with it on a clean machine of each kind, and
publishes it to the `server-latest` release if all four installed. It does not wait for `checks`,
which is rarely green on main. `amux-prebuilt.sh` fetches and verifies it. Such an install is marked
by `~/.amux/install-prebuilt` and updates the same way: its timer runs `amux-prebuilt update`,
which starts the launcher only when a new build is published, and `AMUX_CI_VERDICT_CMD` lets the
launcher pick only that commit. A source install, or a checkout with commits of its own, compiles
as before (`AMUX_BUILD_FROM_SOURCE=1` asks for that).

## Hooks

Claude Code tool-event hooks need a `matcher` (regex): `"*"` is invalid, use `".*"`. Verify a
hook by what it wrote, not by the settings file. `install-hooks.sh` installs them.

## Rule tree and slop

`check_rules_tree.py` keeps every `CLAUDE.md` in the tree that `VISION.md` roots (header,
parent, invariant ids, `AGENTS.md` beside it); `--map` prints the tree. `check_slop_ratchet.py`
refuses a push that makes a file it touches sloppier than on its base; `--report` prints the
totals. Both run in `git-hooks/pre-push`.
