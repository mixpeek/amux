# Apps linked to a git repository

Owner, 2026-12-25 (MSG-166824): "apps in amux should have the ability to connect to git/github
and leverage this so that workers can perform cicd fully enclosed."

An App can be linked to a repository. A worker changes the code, lands it on the linked branch,
and releases that commit to the App. amux fetches it, runs the repository's checks and build in a
sandbox on this server, switches the App, checks its health, and puts the last version back if the
check fails. No outside CI service or host takes part. Vision: A1, A3, A6, A13, A14, A16, A17.

**Built now:** HTML apps (`/api/pages`, one `index.html` and a `page.db`). **Not built:** apps on a
port, folder links, an amux landing step for the App's repository, releasing on push, and network
access for checks. See "Left".

## The record

`app_repos`, one row per App (`migrations/20261225170000_app_cicd.sql`):

| Field | Meaning |
|---|---|
| `app` | the App's name in the Apps tab |
| `repo`, `branch` | `https://github.com/owner/name`, another `https://` remote, or a path on this server |
| `checks` | the command that must exit 0. Required |
| `build` | optional command that makes the artifact |
| `artifact` | the file to serve, `index.html` unless named |
| `health` | optional command run after the switch, with `AMUX_APP_HTML` naming the served file |
| `linked_by` | `owner` or `worker:<name>`; decides whether amux's GitHub credential is used |

`app_release_workers` holds which workers the owner allowed for the App. `app_releases` holds one
row per release: who asked, for which request, the commit, the commands that ran, each stage with
its start, seconds and place, the artifact's hash, the log's tail and the outcome.

## From a change to a live App

1. **Land.** The worker lands on the linked branch the way it lands anywhere: `amux land`, or a
   push the remote accepts. Who may push is the remote's rule in this slice.
2. **Release.** `amux app release NAME [SHA]`. The commit must be on the linked branch as fetched
   at that moment. One release per App runs at a time; one sandbox runs at a time on the server.
3. **Stages:** `queued`, `fetch`, `checks`, `build`, `switch`, `health`. Checks, build and the
   health command each get a fresh checkout of that exact commit, so none can alter another's.
4. **Switch.** The served file is saved, the release row records both hashes, and the new file
   replaces the old by an atomic rename. `page.db` is never touched.
5. **Health.** The served bytes must be the built ones, then the `health` command must exit 0.
6. **Outcome:** `live`, `failed` (never switched), `rolled_back`, `interrupted` (amux stopped
   before the switch), or `edited` (someone changed the page during the release, so amux left
   their version alone).

**Rollback.** A failed health check renames the saved file back. If amux dies between switch and
the health result, startup finds the unfinished row and puts the saved file back: a version whose
health is unknown does not keep serving. A release row is written before the rename, so there is
no point where the App changed and the record does not say so.

**Pipelines** reads `GET /api/app-cicd`: `apps` (link, current release, whether the page was edited
since) and `releases` with `stages` in the shape the Pipelines rows use (`name`, `state`, `at`,
`secs`, `where`). It keeps no second copy (A10).

## Decisions

| Decision | Reason |
|---|---|
| Commands live in the link, not in a file in the repository | a commit cannot edit its own judge |
| The owner is a signed-in session, never the owner bearer alone | the same rule as approving a public link |
| A worker needs its minted token and the owner's grant for that App | a session header alone is a claim |
| A worker's link never uses amux's GitHub credential, and cannot name a path on this server | otherwise a worker could have amux fetch a private repository it was never given |
| Only the owner replaces or removes a link the owner made | its commands and credential were the owner's choice |
| Only the owner links an App that has a public link, pending or approved | it changes who controls what strangers see |
| A release to an already public App needs no new approval | the approval covers the link; a worker can already edit that page's HTML |
| Releases are asked for, never triggered by a webhook | nothing outside amux can start code here |
| No network in the sandbox | loopback reaches amux's own API and outside reaches anywhere |
| No sandbox on the host means no release | running unconfined would be a silent downgrade |
| The first slice serves HTML apps | it has one file to switch and no process to run; an app on a port needs something to own its process first |

## Threat model

**Whose credentials reach which code.** None reach the repository's code. For a GitHub repository
the owner linked, amux signs a GitHub App request and gets a token limited to that one repository
and `contents: read`. It lives in memory and in the environment of the `git fetch` process, which
runs none of the repository's code (no hooks, submodules or filters). It is not written to a log,
the mirror's config, a release row or a worker's environment. A URL with a login in it is refused.

**How checks run without reaching anything else.** Each command starts with an empty environment
in a sandbox: Seatbelt on macOS with deny by default, bubblewrap on Linux with new namespaces. It
can read system tools and its own checkout, and write only its own checkout and temp folder. It
cannot read the owner's home, `~/.amux`, `/tmp` or another checkout, cannot use the network
(loopback included), and cannot see or signal other processes. A time limit kills the group. The
artifact is read out from inside the sandbox, so a symlink to a secret finds nothing.
`AMUX_APPS_TOOLCHAIN_DIRS` adds read-only tool folders, such as a Node install in the owner's home.

**A public repository's pull request.** It cannot run here. Only `refs/heads/<branch>` is fetched,
a commit must be an ancestor of it, no event starts a release, and no runner is registered with
GitHub. A pull request runs only after someone with write access merges it.

**A public App.** Making one public keeps its approval in the Apps tab. A release changes the page
behind an existing link and creates none.

**What remains.**
- The sandbox shares the kernel. Memory and total disk are not capped, only time and file size.
- On macOS a process that leaves its group can outlive the time limit, still confined.
- Workers run as the owner's user. One without an OS sandbox can edit `~/.amux/pages` directly,
  as today; the App then shows as edited since its release.
- Deleting an App removes its link and its allowed workers, so the next App with its name starts with
  neither.
- The permission follows a worker's name through a rename. Deleting a worker leaves it, so a new
  worker given that name would have it too; remove it in the App's dialog.
- A link's `https://` address is fetched by this server, so an allowed worker can make it ask any
  https host for a git repository. Only git's own short error comes back.
- A worker the owner allowed, with push access, decides what the App serves. That is the grant.

## What the owner must do

- Private GitHub repositories: set `AMUX_GITHUB_APP_ID` and `AMUX_GITHUB_APP_KEY` (the path of the
  key file) in `server.env`, and install that GitHub App on the repository. Public ones need nothing.
- Linux servers need `bwrap` installed and able to start a namespace.
- For each App: Apps, the App's menu, Repository and releases. Link it and name the worker allowed.

## Left

1. `amux app land`: compose on the branch, run the same sandboxed checks, push with a token that
   also has `contents: write`, then release.
2. Apps on a port: amux starts the new version on a second port, checks it over HTTP, then moves
   the link. Folder links: a release folder behind the link.
3. Installing packages: a fetch step through an allowlisted proxy, before a step with no network.
4. Private remotes other than GitHub: a read-only deploy key per link.
