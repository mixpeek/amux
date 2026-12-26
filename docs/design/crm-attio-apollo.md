# amux CRM after Attio and Apollo, collecting by itself

Owner, 2026-12-25: "Reverse engineer Attio's CRM and bake it into amux CRM. Do the same with
Apollo for sequencing", then "how do we become the central hub to support every user ... (apps +
posthog, emails, customers, etc) and it should be automatically collecting, enriching", and "we have
their email so we can auto crm". The CRM this builds on is `docs/design/crm.md`.

## 1. What Attio is

Read from its public API reference and help center on 2026-12-25.

- **Objects** (people, companies, deals) hold **records**. An **attribute** is a typed column.
- **A value is never overwritten.** It carries `active_from` and `active_until`, so a status knows
  how long it has stood.
- **Lists** are processes. An **entry** is a record in a list, with the list's own attributes. The
  same record can be in one twice.
- **Views** save a filter, sort and columns as a table or a kanban.
- **Interactions** are worked out: first, last and next, and a connection strength from "No
  connection" to "Very strong". Attio says it reads response frequency and recency, and publishes no
  formula.
- **AI attributes** summarize, classify, research or answer a prompt. They never run by themselves.
- **Assert** creates or updates by a matching attribute, and fails when several match.
- An unknown select option is an error.
- Connecting a mailbox fills the CRM.

## 2. What Apollo sequencing is

Read from its public API reference. Its help center refuses automated reads, so the points marked (s)
come from search summaries of those articles.

- A sequence is ordered steps with a wait and a type, sent from several mailboxes on a schedule.
- **A/B tests** are on email steps. The split is even, and each step draws afresh (s).
- **Rulesets:** a reply or a meeting finishes a contact. A reply from someone else at the account does
  nothing, stops the account's emails or delays them (s); the API's example delay is 30 days.
- **Out of office** pauses a contact, and resumes them when the message names a return date (s).
- **Enrollment** can refuse people active elsewhere or at a company already in the sequence, and gives
  a reason per person.
- **Templates** have if/else blocks (s). A missing variable stops the email (s).
- **Reports** per sequence, step and text, and a flag for one doing poorly.

## 3. What amux had, and what this adds

| | Before | Now |
|---|---|---|
| Fields | Fixed columns | Typed attributes on people, companies, deals and lists, with history and who set each |
| Pipelines | Deal stages only | Lists with stages, target days and their own fields |
| Views | Grade and status filters | Saved filters, sorts, fields and column totals, as a table or board |
| Relationship | Date of last contact | First, last, next, last heard from, and strength |
| AI fields | A worker, asked by hand | `ai_prompt` on a field; `amux crm fill` hands a worker the empty ones |
| Imports | Create, or 409 | `assert` by a matching field |
| Email steps | One text | Up to five, split evenly, compared once each has 30 sends |
| Pausing | A whole sequence | Also one person, until a day |
| Out of office | Ignored | Waits until the day after they are back, when the message says |
| Colleague replies | 7-day company cooldown | Also a rule per sequence: pause or stop the rest |
| Templates | `{field}` | Fallbacks, if/else and your own fields |
| New people | Typed, imported or RB2B | Collected (section 4) |

Kept as they were, and stricter than Apollo: one owner approval per sequence, the voice check, inbox
caps and warm-up, and opt-out handling. A/B texts and rules are part of the approved version, so a
change asks again. A sequence with neither keeps the approval it had.

**Connection strength** is our formula. A meeting or call counts 3, a message from them 2, one from us
0.5, each halving every 90 days. With nothing from them it never passes Weak.

## 4. The hub: the CRM fills itself

Every source goes through one function, `see` in `api/crm_hub.rs`.

| Source | Who becomes a person |
|---|---|
| Email | Someone we wrote to who also wrote to us, from connected work mailboxes, 180 days back |
| Calendar | The other people on meetings of up to 15 |
| Scheduling | Whoever books; it also stops their sequences |
| Signatures | Whoever signs |
| Sites and apps | Whoever signed in, from amux Analytics |
| PostHog | Whoever it knows by email, when the key is set |
| Anything else | `POST /api/crm/hub/seen {source, people}` |

amux Cloud orders and RB2B visitors keep the intakes they had. A company is then read from its own
home page: what it does, its LinkedIn, its place and size.

**Rules.** One person per address. It fills what is empty and never changes what somebody wrote. A
person who was deleted stays deleted. Robots, shared inboxes and our own addresses are nobody.
Personal addresses and mailboxes are left out of mail and calendar until the owner turns them on.
Each source has a switch under CRM > Sources, and only the owner can flip it.

**For someone else running amux** it is the same code: they connect Google in Connectors, and their
CRM fills on their own machine. Nothing here is sent to us.

**What leaves the machine:** a request for each company's home page, and the query to your own
PostHog. No person's details are sent to anyone.

## 5. Not built

- **Paid enrichment** (job titles, phone numbers, funding, Apollo's people database). It costs money
  and sends people's details to a third party, so it is the owner's decision. A field with an
  `ai_prompt` covers part of it with a worker.
- Custom objects, formula fields, record permissions and reports across views.
- Attio's workflow builder: schedules, subscriptions and workers do that job in amux.
- Open and click tracking. The CRM sends no pixel or redirect, on purpose.
- Apollo's dialer, and choosing an A/B winner by itself. It says which is ahead; you turn one off.
- An event when a source adds someone, so a worker could act on each arrival.
- Merging two addresses of one person.
