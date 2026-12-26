# Tables as artifacts: one table, any app, by grant

Status, 2026-12-25: steps 2 and part of 3 are built, inside amux only (`amux-core/src/access.rs`,
`api/access.rs`, `api/table_store.rs`, `api/tables.rs`). Nothing here is public, and `mixpeek-security`
has not reviewed this document yet. Owner: `apps-experience-km89`. Follows the platform vision (artifacts, one decision function, row policy in
the store, forks) and `apps-platform.md`.

The owner, 2026-12-25: "a user can use excel but configure it for themselves, like fork it and use the
same db ... every artifact can be used anywhere (with granular permissions, attribution, lineage,
version history, forking, etc.)"

## What is wrong with the first version

`e045dfc47` lets an app add a table with an API. The table is in the app's `page.db`, and "each person
sees their own rows" is `AND user_id = :user_id` inside each route's SQL. Three ways round it:

1. Anyone who edits `routes.json` can drop the condition.
2. The page's own `amux.sql` runs any statement on `page.db`.
3. The worker opens the file with `sqlite3`.

It also cannot be shared: a page connection refuses `ATTACH`, on purpose. That version is right for an
app's private data and must not be the base for shared data.

## Where a shared table lives

`~/.amux/shared-tables/<permanent id>.db`, one file for each table. A rename or a fork moves nothing, and
no name a person types reaches a path or a statement.

- **One module opens these files**, `table_store`. Its connection is private to it.
- `page.db` stays for what only the app needs, and `amux.sql` still reaches only that.
- The files join the one-minute copy to object storage and the restore, like `page.db`.

**What this does not do.** Workers run as the same system user as amux, so a worker outside its sandbox
can still open the file. The worker sandbox has to hide `~/.amux/shared-tables` before "every read and write goes
through one function" is true of workers. Until a server enforces that, its screen says so.

## Names

An artifact has a permanent, opaque id (`a_01j...`), never used again. Grants, history and the ledger use
it. `table:<workspace>/<app>.<table>`, such as `table:acme/repairs.jobs`, is an alias: what people read and
type, which can change. The registry (`_amux_artifacts`, in `amux.db`) joins the two and holds who made it,
for whom, from which request and its parent. It takes `table`, `file`, `app` and `doc` alike; tables are the
first with a store behind it. Neither name is a permission.

## Who is asking

| Principal | Proved by |
|---|---|
| `person:<email>` | an amux sign-in, or the owner's proof |
| `worker:<name>` | its worker token |
| `app:<name>` | set by the server when it runs that app's route or page; never read from the request |
| `key:<app>/<id>` | the app's API key |
| `user:<app>/<id>` | an account made inside one app |

A request can have three: the person, the worker doing it and the app. **Each must be allowed**, and the
answer is the overlap. An app with a grant to everything cannot show a person what that person may not see, and a
person's rights do not leak to an app that was never granted the table.

`user:<app>/<id>` is not a `person`, even with the same email, because an app's sign-up does not prove who
owns an address. Only "Sign in with amux" gives a `person`. So rows owned by an app-only account belong
to that account in that app. In a second app nobody owns them, and `own` shows none.

**Whom a worker says it acts for proves nothing.** It is a file the worker can write, so it could hold
anyone's name, the owner's included. It is carried as a claim: it can narrow, and it never makes anyone the
owner, never marks a row, and is in the history as "said". A worker with nobody *proven* behind it needs a
grant marked `alone`, whatever it says. A person is proven behind a worker only by a token they made for that
worker. (The first version let a claim stand in for a person and let "owner" be
claimed; `mixpeek-security` found it before it landed, 2026-12-25.)

GridCraft and the CRM are screens for a signed-in person. They ask as that person, through their app.

## The decision

```
authorize(request, artifact, verb) -> Allowed | Refused(why)
Allowed { rows: marks each row must carry, columns: All | [names], the grants it rests on }
```

- **Verbs:** `read`, `add`, `change`, `delete`, `shape` (columns), `fork`, `share`.
- **Pure.** It takes the principals, the grants, the policy and the time, and does no IO, so it can be
  modeled and tested against that model (`formal-policy.md`).
- **It cannot be skipped by mistake.** `Allowed` has no public constructor, and every `table_store`
  function takes one. A route that forgets to ask does not compile.
- **Nothing granted means refused.** An unreadable grant is a refusal.
- Each refusal logs `artifact_grant_refused` with the principals, the id, the verb and the reason.
- An id somebody may not read answers 404, the same as one that is not there.

**Two grants to one principal do not add up.** "All rows, two columns" and "my rows, every column" together
would say "all rows, every column", which nobody gave. The widest single one is used.

**Tokens** are made and checked by the server and can only narrow. One with a worker in it works for that
worker alone, by its own proof, for up to an hour. One without is for a page or an app, lasts ten minutes at
most, and is refused from a worker. A worker that hides who it is can still use such a token if it gets hold
of one, so a page's token must never be where a worker can read it. A token made from
a token is held to every one above it and ends with the first of them. Grants are read again on each use, so
taking one away works at once.

**Taking a grant away** takes away every grant given on the strength of it.

**A grant** (`_amux_artifact_grants`) has one principal, one artifact, verbs, `rows` (`all` or `own`), an
optional list of columns, who gave it, why, and an end. Only a principal holding `share` can give one,
never wider than their own. A worker may ask for a grant; a person approves it. Outside the workspace,
the owner approves it.

## Row policy

Each row carries three marks the server sets when it is made: the person, the worker and the app. A grant
says `all` or `own`, and `own` asks for the holder's own mark: a person's rows, a worker's, or an app's.
When a request has several `own` grants a row must carry every one of those marks.

- The store writes the condition. No caller's text becomes SQL: names are checked against the table's
  real columns, and values are bound.
- Marks cannot be sent or changed by a caller.
- Conditions combine with AND.
- A manager sees everyone's repairs by a grant with `rows: all`, given by somebody who has it.
- A grant that does not say is `own`.
- **Counts and sums run on the filtered rows**, so a total does not reveal hidden ones. A unique value
  that clashes with a hidden row answers "not saved" without saying why.

## Rows that change under you

- **A row's key is permanent** and is never given to another row.
- **A row has a version.** A change or a delete names the version it read. If the row moved on it is refused
  with 409 and the row as it is now, cut to what the caller may read. Nothing is overwritten in silence.
- **A feed** (`GET /api/tables/<id>/feed`, SSE) says which key changed, to which version, and by whom. Leave
  to read is asked for again at every change, for each listener, so nobody hears of a row they may not see
  and taking a grant away ends the feed. A shared room would tell everyone about every row, so a room for
  live cell edits has to be limited to listeners who may read all of them.

**Queries:** filter, sort, page, count, sum and group, on one table. Free SQL over shared tables is left
out of the first version: it needs a read-only connection where only the filtered rows exist.

## Every way in

| From | How it gets there |
|---|---|
| A page | `amux.table('jobs').list({...})`. The host adds the app; the page cannot name another |
| The app's API | a route with `handler: "table"`, which names a table and verbs and holds no SQL |
| A worker | `amux table read acme/repairs.jobs`, as itself |
| GridCraft, the CRM | `/api/tables/<id>`, as the signed-in person through that app |
| An outside caller | the app's API key, limited to its routes and record as today |

An app lists what it uses as **mounts**: a local name to an artifact id. Code says `jobs`, never the id,
so a fork can point the same code at other data.

## Forks

- **Fork the app, keep the data.** New app, copied code, same mounts. **The grant does not come along.**
  The new app gets at most what the person forking holds, shown to them for a yes.
- **Fork the data too.** A copy at a version, with the policy and none of the grants, limited to the rows
  that person can read.
- Both record the parent and its version.
- **Changing a shared table's columns:** adding one is allowed with `shape`. Renaming, removing or
  changing the type of one names the apps that mount it and waits until their owners agree.

## History

Each write adds a row to `_history` in the same transaction: before, after, the person, the app, the
worker, the trace. So a table's owner sees "changed by Dana, in GridCraft", and everything one app wrote
can be undone together. History follows the row policy: nobody reads there what they may not read now.

Deleting an app leaves a table other apps mount. Stopping an app ends its grants and keys at once, and
running requests finish within ten seconds.

## Limits

Ten seconds a query, 5,000 rows a page, and a size limit for each file. One writer a file, so a busy app
slows its own tables and no one else's.

## Moving from the first version

No customer uses parts yet. Choosing "Database and API" makes a shared table with a grant to that app
alone, which behaves as it does now. An existing table moves only when somebody shares it: it is copied,
its routes become table routes, and its old copy is kept as a version. An app's hand-written SQL routes
keep working on `page.db`.

## Tests that decide it

1. For every principal, verb and policy, the store returns exactly the rows a separate simple model says.
2. Two people, two apps, one table: neither reads, counts, sorts by, changes or finds the other's rows.
3. An app with a wide grant used by a person with none gets nothing. The reverse gets nothing.
4. A page naming another app, a caller sending `_person`, a column name holding SQL: refused.
5. A fork without a grant reads nothing. A revoked grant stops the next request.
6. A second app changes a row: the owner sees both names, and undo restores it.
7. A sandboxed worker cannot open the file.
8. Removing the check from any one way in fails a test that names it.

## Questions for `mixpeek-security`

Each has the answer I would build unless you disagree.

1. **Capability tokens the holder can narrow, or server-side only?** Server-side: revoking is immediate,
   and nothing holds a token offline.
2. **How do row filters combine with forks?** Conditions only add up, and a fork never inherits a grant.
3. **An origin for each public app, or each workspace?** Each app. Two apps on one origin share storage and
   can act as each other.
4. **Is an app-only account ever joined to a person by email?** Never.
5. **May this be public before the worker sandbox hides the files?** Yes for tables whose app has no
   worker route open to strangers. No otherwise.
6. **Photos and files** in `files/` need the same treatment. I would do them second, as `file:` artifacts.
   Is that order acceptable?

## Order

1. This review.
2. Built: the registry, grants, tokens, `authorize`, `table_store`, versions, history and the feed, reachable
   only inside amux. `tests/access_guard.rs` fails when anything goes round the decision.
3. The table part, the page call and the worker command on it. History and undo.
4. A second app and GridCraft on one table; the CRM after.
5. Fork, keeping the data.
6. Public, after the review of what was built.
