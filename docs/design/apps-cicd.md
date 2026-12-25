# Apps linked to a git repository

Owner, 2026-12-25 (MSG-166824): "apps in amux should have the ability to connect to git/github
and leverage this so that workers can perform cicd fully enclosed."

An App can be linked to a repository. A worker changes the code, lands it on the linked branch,
and releases that commit to the App. amux fetches it, runs the repository's checks and build in a
sandbox on this server, switches the App, checks its health, and puts the last version back if the
check fails. No outside CI service or host takes part. Vision: A1, A3, A6, A13, A14, A16, A17.

**Built now:** landing, releasing and rolling back HTML apps (`/api/pages`, one `index.html` and a
`page.db`) and apps on a port, with npm packages for their checks. **Not built:** folder links. See
"Left".

## The record

`app_repos`, one row per App (`migrations/20261225170000_app_cicd.sql`):

| Field | Meaning |
|---|---|
| `app` | the App's name in the Apps tab |
| `repo`, `branch` | `https://github.com/owner/name`, another `https://` remote, or a path on this server |
| `checks` | the command that must exit 0. Required |
| `build` | optional command that makes the artifact |
| `artifact` | the file to serve, `index.html` unless named |
| `health` | HTML app: optional command run after the switch, with `AMUX_APP_HTML` naming the served file. On a port: the path that must answer 2xx or 3xx, `/` unless named |
| `kind`, `start` | `page`, or `port` with the command that serves `$PORT` |
| `release_on_land` | release the App after every land. Off unless asked for |
| `install` | `npm` to install `package-lock.json`'s packages first. Off unless asked for |
| `linked_by` | `owner` or `worker:<name>`; decides whether amux's GitHub credential is used |

`app_release_workers` holds which workers the owner allowed for the App. `app_releases` holds one
row per release: who asked, for which request, the commit, the commands that ran, each stage with
its start, seconds and place, the artifact's hash, the log's tail and the outcome.

## From a change to a live App

1. **Land.** `amux app land NAME` in the worker's own checkout ("Landing"), or any push the
   remote accepts.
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

**By hand.** `amux app rollback NAME` returns to the version before the live one. It refuses when the
page was edited since its release, so nobody's edit is lost.

## Apps on a port

amux becomes the one that runs the App. The link in the Apps tab names a port, and a release moves
that name from one version to the next; the App's address, approval and members stay.

1. `build` in a checkout that the version then runs from.
2. `start`: the new version runs on a free loopback port beside the one serving. It has 60 seconds to
   answer `health`. If it stops, or never answers, the App was not touched.
3. `switch`: the row records both ports, then the link is written in one step.
4. `health`: three more requests over two seconds. A failure moves the link back and stops the new version.

The version it replaced keeps running, so a rollback is one write. The one before that is stopped.
Every 10 seconds amux starts the serving version again if it has stopped, on the same port, waiting
longer each time up to five minutes. That covers a crash, an amux update and a restart of the machine.

A version gets `PORT`, `HOST` (127.0.0.1), `AMUX_COMMIT` and `AMUX_APP_DATA`, the one folder that lasts
between versions (`~/.amux/app-data/<app>`).

| Decision | Reason |
|---|---|
| A version runs in the same sandbox as its checks, plus its port and data folder | the repository's code is no more trusted after its checks than during them |
| It has no way out to the network | loopback reaches amux's API; an App that calls amux or the internet cannot be released yet, and linking one with amux access is refused |
| On Linux amux opens the port and hands it to the sandbox; on macOS the App binds it | Linux gives the sandbox its own network, where nothing else can be reached |
| An App that listens on every address is refused | macOS's localhost rule allows that bind, which would put the App on the local network with no approval |
| The process list is the record of what runs | a pid file goes stale; a command line does not |
| Both versions share the data folder, and a rollback does not undo data | amux cannot know what an App's data means; keep changes readable by the version before |
| The first release leaves the worker's own process alone | amux stops only what it started; that process is where the first rollback goes |

## Packages

A lockfile already lists every file it needs with its address and hash. So amux fetches them, and the
repository's code never holds a connection:

1. Before any of the commit's code runs, amux reads `package-lock.json` from the checkout.
2. It downloads each tarball from an allowed registry, checks its sha512, and keeps it in
   `~/.amux/app-packages`, 2 GB at most, the longest unused going first.
3. `npm ci --offline` runs in the sandbox against copies of those files. Install scripts run there too,
   confined like the checks.

This happens for each checkout: checks, build (which a version on a port runs from), the health command,
and a land's checks. The second one reads the cache.

| Decision | Reason |
|---|---|
| amux downloads; the sandbox stays without a network | a proxy into the sandbox would be a way out for the code inside it |
| Off by default, per link | most Apps need nothing, and it is the one step that reaches outside |
| `https://registry.npmjs.org` alone, unless the owner names others in `AMUX_APPS_REGISTRIES` | a lockfile is the repository's text: it must not choose which hosts this server asks |
| No redirects, no logins in an address, no git or file packages, sha512 required | each would let a lockfile reach further than one checked public file |
| The cache is named by content and checked on every use | one App's packages cannot change another's |
| npm first | one lockfile format; the others are refused, not guessed |
| Every version for another system marked optional is skipped | they are most of a lockfile's size and never installed |

## Landing

`amux app land NAME [--request MSG-N]` sends the commits since `origin/<branch>` as a git bundle.
amux then runs these stages, one land or release at a time on the server:

1. `fetch`: the branch as it is now, then the bundle's objects, checked by git's own fsck.
2. `compose`: a change already on top of the branch is landed as it is. Otherwise each commit is
   replayed on top with its author and message kept, without a working tree. A conflict names its
   files and ends the land.
3. `checks`: the link's checks, in the sandbox, on the exact commit that will be pushed.
4. `push`: that commit to that branch, with no force. If the branch moved, the land starts again at
   `fetch`, five times at most, so what lands was always checked on what it lands on.

`app_lands` holds one row per land: who asked, the messages it serves (named, and from its commits'
`Amux-Request` trailers), the commit it was put on, the commit pushed, the attempts, the stages and
the release it started. `GET /api/app-cicd` returns them as `lands`, beside `releases`.

**A crash.** The commit is recorded before it is pushed. At startup a land cut off during its push is
settled by asking the branch: `landed` if the commit is there, `interrupted` if not, `unknown` if the
remote cannot be read. Any earlier stage is `interrupted`, with nothing pushed.

**Then the release.** With `release_on_land`, the branch's newest commit is released. A land waits
for a release already running, so two lands cannot go live in the wrong order.

| Decision | Reason |
|---|---|
| The worker sends its commits | amux never reads a path a worker names, so it cannot be used to read another worker's checkout |
| The same permission covers landing and releasing | either one decides what the App serves; the dialog says both |
| The write token is made after the checks pass, for the push alone | nothing else needs it, and it lasts at most an hour |
| Only a link the owner made can push to GitHub | the credential is the owner's to lend |
| A merge commit is refused | a line of commits can be replayed and read; the worker rebases |
| A change to `.github/workflows` is refused by GitHub | the token has no `workflows` permission, and needs none |
| Ten lands of one App may wait | a stuck App should answer, not fill the disk |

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
| No network in the sandbox, packages included | loopback reaches amux's own API and outside reaches anywhere |
| No sandbox on the host means no land and no release | running unconfined would be a silent downgrade |

## Threat model

**Whose credentials reach which code.** None reach the repository's code. For a GitHub repository
the owner linked, amux signs a GitHub App request and gets a token limited to that one repository
and its contents: read to fetch, write to push a land. It lives in memory and in the environment of
that one `git fetch` or `git push` process, which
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
- The sandbox shares the kernel. Memory and total disk are not capped, only time and file size. An App
  on a port has no time limit, and its log is emptied past 20 MB.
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
  key file) in `server.env`, and install that GitHub App on the repository with Contents set to read
  and write. Releasing a public repository needs nothing; landing on GitHub always needs this.
- Linux servers need `bwrap` installed and able to start a namespace, and `python3` for Apps on a port.
- For each App: Apps, the App's menu, Repository and releases. Link it and name the worker allowed.

## Left

1. Folder links: a release folder behind the link. Apps on a port that call out: a named list of
   hosts, and amux's own API with the App's credential.
2. Other lockfiles: pnpm, yarn, `uv.lock`, `Cargo.lock`. Private registries, which need a login.
3. Remotes other than GitHub that need a login: a deploy key per link, to fetch and to land.
