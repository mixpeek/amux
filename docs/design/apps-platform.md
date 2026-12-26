# Apps: build it, ship it, prove where it came from

Asked by the owner, 2026-12-25: "give users the ability to construct their own applications and then
tie cicd into it (with full lineage, attribution, message -> tasks, etc. presentable in pipelines)."

A person says what they want. A worker builds it. Every version that reaches users can be traced back
to the message that asked for it, the task, the change, the checks and the person who approved it.

## Decisions

| Question | Answer | Why |
|---|---|---|
| Database | One SQLite file per app, copied to object storage every minute | Costs nothing idle, moves with the app, restores to a minute. A managed Postgres that scales to zero saves little while the amux server is running anyway |
| Postgres | When an app has to run on several servers at once, or outgrows one writer | Brought by the customer as a connector first |
| API server | The amux server, in Rust. No second server per app | It already does routes, keys, sign-in, limits and logs |
| Files | The app's `files/` folder now; object storage when a server holds too many | A photo is not a database row |
| App code | Never in the amux process, and never as the amux user (below) | An app that is broken into must not reach amux |

## Everything an app needs, in amux

An app is made of parts, all in amux and all in the app's one folder. Each is added in one press on the
app's Overview, in one call by a worker (`POST /api/page-api/<app>/parts`), or together when the app is
made (`parts` on `POST /api/pages`).

| Part | What it adds |
|---|---|
| Database and API | A table, and routes to list, add, read, change and delete. Each person sees their own rows, everyone signed in sees all, or a key does |
| Sign-in | Accounts for the app's users, or their amux accounts |
| Files | Photos and PDFs |
| AI answers | A route its worker answers, never open to strangers |
| Analytics | On from the start |
| Public link, domain, embed | In Settings |

A part writes ordinary tables and routes, so nothing it makes is locked. Next as parts: code routes,
schedules, email and payments, which amux has but an app cannot yet add.

## Is it safe to share a server with amux?

It depends on what the app is made of.

| Kind | Runs | What a break-in reaches today | Verdict |
|---|---|---|---|
| **Declared app** (HTML, SQL, sign-in, upload routes) | Inside amux, which runs only the app's own SQL with bound values | Its own `page.db`. `ATTACH` is refused, so not `amux.db` or another app | Fine for the public |
| **Worker route** (a model answers) | Text from a stranger goes to a worker that has tools | Whatever that worker can reach | Only behind a key or sign-in, with a worker that can do little |
| **App with its own server** (`amux publish <port>`) | A process started as the same user as amux | Files that user can read, `amux.db` and other apps included, unless its service hides them | **Not for the public until it is isolated** |

A public app also shares the machine's CPU, memory and disk with amux.

### The fix: an app runner

- Each app with code runs as **its own system user in its own container or systemd sandbox**: its own
  folder, a memory and CPU limit, no view of the amux home, no cloud metadata, and only the network
  names it declares.
- It reaches amux only through its app token, which already lists the calls the owner allowed.
- A customer who needs more puts the runner on **a second machine**. amux keeps the source, the
  pipeline and the approvals, and sends requests there.
- **Code routes** (small functions, for what SQL cannot say) run only in the runner.

## The pipeline

Most of the record exists. One trace id already goes from a message to a worker to the commit: of the
last 400 commits on main, 383 carry `Amux-Trace` and 210 name the request. Apps do not have it,
because an app is edited in place and is live at once.

| Stage | Record | Exists for apps |
|---|---|---|
| Asked | the message, who sent it and from where | yes |
| Planned | the task, linked to the message | yes, when the worker uses the board |
| Built | a commit in the app's own git repository, with trace, request, worker and model | **no**: edits are snapshots with no author |
| Checked | the app's tests, a route check, a database change tried on a copy, a screenshot | **no** |
| Preview | the version at its own address, on a copy of the data | **no** |
| Approved | the person, and exactly which version | only for making a link public |
| Live | a release: version, time, who, and one press to go back | **no** |
| Watched | errors and visits since that release, from Logs and Analytics | the numbers yes, by release **no** |

**How it is shown.** An app gets a **Pipeline** tab: one row per change, one column per stage, each cell
opening its record. A row reads from the sentence somebody typed to what visitors did with the
result. The same row exports as evidence for an audit.

**What a release is.** The commit, the hash of what was served, the database changes it ran and the
approval. Live serves a release and never the working folder, so an edit cannot reach users unseen.

**Bring your own.** An app may name a GitHub repository. Then its checks run there and the same rows
fill from its commits and runs.

## What a customer can add in the cloud

One screen, **Settings > Cloud**, one card for each: what it does, on or off, what it costs, and its
last proof. A card is on only when its check passes, so "backups on" means a copy was restored.

| Add-on | amux's own | Bring your own | State |
|---|---|---|---|
| Backup | Each database every minute, the machine every 4 hours | A second copy to the customer's bucket | AWS: built, apps included. Hetzner: `amux.db` every minute, the rest nightly |
| Sign-in | amux accounts, second factor | Okta, Entra or Google by OIDC; SCIM; an AWS load balancer | built |
| Domains | A name under amux | One CNAME | built |
| App database | SQLite | A Postgres address kept as a saved secret | SQLite built |
| Files | The server's disk | An S3 bucket | disk built |
| Isolation | The runner on the same machine | A second machine | not built |
| Analytics | The Analytics tab | A PostHog project | amux's built |
| CI | amux's pipeline | GitHub Actions | not built |
| Email | Gmail or SMTP | The customer's | built |
| Logs and alerts | CloudWatch | Their own collector | AWS built |

## Embedding

An app's Settings gives the code for another website and the list of websites that may show it. Any
website may until a list is set.

## Order

1. Done with this change: app databases in the continuous copy on AWS and restored with it; uploads;
   links held to one record; typed values; a public rate limit; analytics by itself; embedding.
2. The runner. Nothing with its own code goes public before it.
3. Git behind every app, releases, and the Pipeline tab.
4. Checks and previews on a copy of the data.
5. Settings > Cloud.
6. Code routes; app databases every minute on Hetzner; the customer's own Postgres and bucket.
