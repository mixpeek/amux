# Reviews

The record of every review of every change: who asked, who reviewed, which exact version they saw,
what they decided and why. Owner, 2026-12-25 (MSG-166859, MSG-166853): "I could see worker X
approved, or even a human approved", and "definitively see the status of different reviews".

Server: `crates/amux-server/src/api/reviews.rs` (record, API), `reviews_git.rs` (reads a commit),
`reviews_import.rs` (automatic reviews). CLI: `amux review`. The Pipelines page
(`docs/design/pipelines.md`) reads this record and does not write it.

**It opens no gate.** Nothing that lands, deploys or sends reads this record. The owner's approval
of an owner-gated land is still `POST /api/land/approvals` and nothing else.

## What existed, and what this does with it

| Record | What it holds | Here |
|---|---|---|
| `~/.amux/land-gate/receipts/<patch-id>.json` | the land gate's automatic review of a change | imported as `automatic`, reviewer `land-review`. The receipt stays the source of the findings |
| `~/.amux/vision-review/<repo>/verdicts.jsonl` | the after-land review against VISION.md | imported as `automatic`, reviewer `vision-review` |
| `~/.amux/land-approvals.json` | the owner's approval of one exact owner-gated diff | linked when one change is read (`owner_land_approvals`), never copied. Its patch-id covers only the gated files, so it approves less than the commit |
| `issues.reviewer` and the `review` column | who should look at a card | left alone: a card is not a version of code, so its state cannot say which code was approved |
| `standing_approvals`, `decision_records` | sends, grants and rules | left alone: neither is about code |
| Peer messages asking for or giving a review | free text | never read as a verdict. A request made here is delivered as a message, and `source` links the two |
| GitHub pull request reviews | reviews on github.com | not read yet. `sources.github` says so |

## A change, and a version of it

- A **version** is one commit's `git patch-id --stable`, computed the way `scripts/land_gate.py`
  computes it, so this record and a receipt name the same thing. A clean rebase keeps the patch-id
  and keeps its approval. Any edit makes a new version with no approval.
- **`exact_id` is `git patch-id --verbatim`.** `--stable` ignores whitespace, so re-indenting a
  line of Python makes another program with the same patch-id. This record keeps both, and an
  approval holds only while both match. The land gate's receipts and the owner's land approvals
  use `--stable` alone and have that gap today.
- A **change** (`CHG-<n>`) groups versions. A new version joins an earlier one when the repository,
  the author and the subject match, the earlier one is under 14 days old, and its commit is not an
  ancestor of the new one (two commits in one history are two changes). `replaces` joins them by
  hand after a retitle.
- The **latest** version of a change is the one with the newest commit time. When it moves, every
  review of an older version goes out of date in the same transaction. If the author goes back to
  an earlier version, reviews of that version count again: they are about those exact lines.

**Ask by patch-id.** `current` is only as fresh as the versions this record has seen. A reader that
must be certain asks for the patch-id it is about to use (`GET /api/reviews?patch_ids=`) and
compares `exact_id` with its own commit's, as `amux review status` does.

## A review

`GET /api/reviews` answers `{reviews, next, measured, n_considered, sources}`. Times are epoch
seconds. Null means nobody recorded it.

| Field | Meaning |
|---|---|
| `id` | `REV-<n>` |
| `repo` | `owner/name` on GitHub, else the folder's name |
| `change`, `subject` | `CHG-<n>` and the commit's subject |
| `patch_id`, `exact_id`, `commit` | the version reviewed. `commit` is the sha the reviewer was shown. `exact_id` is null when the version was only claimed |
| `version_proof` | `git`: the server computed both ids itself. `claimed`: the caller sent the patch-id, for a repository this machine does not hold. An approval of a claimed version never counts, and goes out of date if git later reads that version here |
| `current` | whether that is the latest version the record knows |
| `author` | `{kind, name}`, from the commit's `Amux-Session` trailer, else its git email |
| `requester` | `{kind, name}`, or null when nobody asked |
| `reviewer` | `{kind, name}`. Kind is `worker`, `person` or `automatic` |
| `verdict` | `requested`, `approved`, `changes_requested`, `declined` or `withdrawn` |
| `state` | the verdict, or `out_of_date` when `current` is false. A withdrawn review stays `withdrawn`. **Show this one** |
| `counts` | true only when it is an approval that is current and proven by git |
| `why` | what the requester asked for |
| `reason`, `findings` | the reviewer's words (required), and how many findings block it |
| `proof` | how the server knew the decider: `worker_token`, `owner_credential`, `member_session`, `receipt` |
| `source` | `{kind, id}`: the message that asked, or the receipt |
| `delivery` | `sent`, `queued`, `failed`, `pending`, or `listed` for a person, who is not messaged |
| `requested_at`, `first_response_at`, `decided_at` | when it was asked, first answered, and given its present verdict |

`GET /api/reviews/{id}` adds `history` (every step with who, how proven and when),
`owner_land_approvals` and the other `versions` of the change.

For the Pipelines page: `asked_by` is `requester`, `asked_at` is `requested_at`, `at` is
`decided_at`, `version` is `patch_id`. Send up to 500 `patch_ids` in one call.

## API

| Call | Who |
|---|---|
| `POST /api/reviews` `{commit, dir, reviewer, why, replaces?, source?}` | a proven worker or person. Outside this machine: `{repo, commit, patch_id, subject, author?}` in place of `dir` |
| `POST /api/reviews/{id}/decide` `{verdict, reason, findings?}` | the named reviewer |
| `POST /api/reviews/{id}/withdraw` `{reason?}` | whoever asked, or the owner, while it is unanswered |
| `GET /api/reviews` | filters `patch_ids`, `commit`, `repo`, `change`, `reviewer`, `requester`, `author`, `worker` (any role), `group`, `state`, `kind`; `limit` (50, at most 500) and `cursor` |
| `GET /api/reviews/{id}` | anyone who may see it |

`reviewer` is a worker's name, `owner`, or a member's email.

```
amux review request <commit> --from <worker|owner|email> "<why>"
amux review waiting                      what waits on you
amux review approve|changes|decline REV-<n> "<why>"
amux review withdraw REV-<n>
amux review show REV-<n>
amux review status <commit>              every review of exactly that version
amux review list [--state S] [--repo R] [--reviewer W] ...
```

## Who may say what

One function decides (`reviews::caller`), and every write goes through it.

- **A worker** is a request that names one worker and carries that worker's minted token. The
  owner's credential beside a worker's name is that worker, never the owner. A name with no valid
  token is refused, even where the rest of the server only reports it.
- **A person** is a verified member session, or the owner's credential with no worker's name. A
  worker on this machine can read the owner's credential and leave its name off, so a request from
  this machine is also traced to the process that sent it, and refused when that process runs under
  a worker. If the trace cannot run, the answer is 503 and nothing is recorded.
- An app, a policy or an unproven request decides nothing.
- **Only the named reviewer answers**, and the stored name is the proven one. No field in the body
  names the decider.
- **Nobody reviews their own change.** The author and the requester cannot be the reviewer. This is
  checked when it is asked and again when it is answered, through renames and sidecars.
- **An answer binds to the version asked about.** Answering a review that is out of date or
  withdrawn is a 409.
- **An automatic verdict** comes only from the server reading a receipt. No call can record one.
- The history table refuses UPDATE and DELETE.

**What this does not prove.** A worker drives software as the same macOS user as the owner. One
that detaches a process from its own tree, or clicks in a browser signed in as the owner, looks
like the owner here, as it does at every other approval in amux. A forged `Amux-Session` trailer
hides who wrote a commit, which is why the requester is barred as well as the author.

## Who sees what

The owner and members of the whole workspace see everything. A member with a group or worker sees
reviews in which one of their workers, or they, take part. A worker sees every review except those
of isolated workers. An isolated worker sees its own, and may ask a person but no other worker
unless the owner paired them. `n_considered` counts only what the reader may see.

## Automatic reviews

`reviews_import.rs` reads both sources every minute (`AMUX_REVIEWS_IMPORT_SECS=0` stops it) and
keeps a cursor for each, so a restart reads nothing twice.

| Source says | Recorded as |
|---|---|
| gate `review_pass` | `approved` |
| gate `review_blocking` | `changes_requested`, with the count and titles of what blocks |
| gate `review_capped` | `declined`: it had used its rounds and did not read this version |
| gate `review_skipped`, `review_unmeasured` | nothing: no review happened |
| vision, any violation | `changes_requested` |
| vision, passes and no violation | `approved`, naming anything it could not tell |
| vision, unsure on everything | `declined` |

## Speed

At 50,000 reviews a page is chosen from an index on `reviews` alone and joined afterwards. The
test `a_page_of_fifty_thousand_reviews_is_quick` prints each query's time. On a GitHub runner, in a
debug build: the newest page 1.5 ms, one reviewer's waiting list 9 ms, 500 patch-ids 28 ms, a member with
60 workers 44 ms, a worker with 60 isolated ones hidden 178 ms.

## Delivery

A request to a worker goes through `POST /api/sessions/{name}/send` in process, as the requester,
so group rules, isolation, pauses and queues are the ones messages already have. If the requester
may not message the reviewer, the request is refused and nothing is recorded. The message id is the
review's id and there is one review per version and reviewer, so asking twice delivers once. A
failed delivery is kept as `failed`, and asking again retries it. A decision is told to the worker
that asked, by the same path, once per answer. An answer from the owner starts a stopped worker, as
any owner message does; one from another worker waits until it runs.

## Later

- **A review that blocks a land.** A setting per repository and path, such as "changes under
  `cloud/` need `mixpeek-security`". `amux land` would ask for the patch-id it is about to push and
  require a review with `counts` true from a named reviewer. It would add a refusal beside the
  present ones and replace none. It is not built and nothing enables it.
- Telling a person they are asked. Today a request to a person is only listed (`amux review
  waiting`, and `state=requested&reviewer=owner`).
- GitHub pull request reviews, imported with the App token as `person` with proof `github`.
- One review over a range of commits.
- "Said in a message": a message that reads like an approval, shown as text beside a request.
