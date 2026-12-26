# Accounting: the QuickBooks replacement tab (plan)

Status: plan, 2026-12-26. No code yet. Owner request, 2026-12-26: reverse engineer QuickBooks
Online against everything a company uses it for, integrate the systems around it (Brex and any
other financial source), follow best practice from similar vendors, and put it in a global amux
tab called Accounting. Added the same day: the test of success is that it fully replaces an
outside accounting firm and the work that firm does inside QuickBooks.

This repo is public. This file holds the generic design. A company's own accounts, amounts, vendors
and accountant correspondence stay in that company's private repo.

Vision: A1, A3, A4, A5, A8, A12.

## 1. Decisions

| Question | Decision | Why |
|---|---|---|
| What is Accounting? | A double-entry ledger in amux with a close process on top, kept in step with QuickBooks | A dashboard over QuickBooks would leave the accountant's work where it is |
| Which system is the book of record? | QuickBooks until the eval in section 9 passes. amux runs beside it and is compared every month. Then the company chooses | Tax preparers and lenders accept QuickBooks exports today, and a parallel run finds errors before they matter |
| How does data arrive? | Direct APIs: Brex, Stripe, payroll, QuickBooks. A bank aggregator only for an institution with no API of its own | Direct records carry receipts, memos, fees and stable ids that a bank feed drops |
| Who posts to QuickBooks? | Exactly one writer per kind of transaction (section 5) | Two connected paths for one card charge is the usual cause of duplicated expenses |
| How much runs without a person? | Reading, coding, matching, reconciling and drafting. Money movement, filings, signatures and outside messages wait for the owner | The existing amux approval boundary |
| Unified accounting APIs (Codat, Rutter, Merge)? | Skip | They earn their price when one product connects to many customers' ledgers. This connects one company to one ledger |

## 2. What QuickBooks Online does

"API" says whether amux can do it through Intuit's API. "Build" is the decision for the tab:
**core** (needed to replace the accountant), **later**, or **skip**.

### Ledger and close

| Capability | API | Build | In amux |
|---|---|---|---|
| Chart of accounts (type, subtype, number, parent, active) | `Account`: create, read, update; deactivate only | core | Same types; imported from QuickBooks, ids mapped |
| Journal entries, reversing entries | `JournalEntry` | core | Every posting is a balanced entry |
| Opening balances | Through entries | core | Imported from the trial balance at a cutover date |
| Closing the books with a date and password | Date readable in `Preferences`. Setting it through the API is reported not to work | core | Locked periods; a change needs a reopening with a reason |
| Reclassify transactions in bulk | Per-transaction updates | core | Bulk recode with a preview and undo |
| Audit log | Not exposed | core | amux's own attribution: who or what, when, and the evidence |
| Undeposited funds and clearing accounts | `Account`, `Deposit` | core | Clearing accounts for the payment processor and payroll |
| Multi-currency | Yes, by plan | later | Store currency and rate on lines from the start |
| Accrual and cash basis reports | `accounting_method` on reports | core | Accrual ledger; cash view derived |

### Banking

| Capability | API | Build | In amux |
|---|---|---|---|
| Bank and card feeds | **None.** The For Review queue cannot be read or accepted | core | Pull from the bank or card API directly |
| Categorize, split, transfer, match | Results can be written as `Purchase`, `Deposit`, `Transfer`, `JournalEntry` | core | Coding queue (section 7) |
| Bank rules | None | core | Versioned rules, each with its hit count and error rate. Match on payee, since exact-amount rules stop working when a price changes |
| Suggested categories | None | core | Suggest from payee, history and document; split payroll and payouts into their parts before suggesting |
| Reconciliation against a statement | **None**, and cleared status is not exposed | core | amux reconciles statement to ledger itself |
| Receipt capture and matching | `Attachable` | core | From the card provider, forwarded email and Files |
| CSV and statement import | None | core | Fallback for closed or unsupported banks |

### Money in

| Capability | API | Build | In amux |
|---|---|---|---|
| Customers, products and services | `Customer`, `Item` | core | Read from the processor and CRM; one customer record |
| Invoices, reminders, payment links | `Invoice`, send and PDF | later | The processor already invoices. Import the result |
| Payments, deposits, refunds, credit memos | `Payment`, `Deposit`, `RefundReceipt`, `CreditMemo` | core | Built from processor balance transactions |
| Sales receipts, estimates | `SalesReceipt`, `Estimate` | skip | |
| Accounts receivable aging | Reports | core | From open processor invoices |
| Revenue recognition | Plan-limited; no general API | core | Schedules from contracts and usage |
| Sales tax | Tax codes and rates readable; more on paid partner tiers | later | The processor calculates. amux tracks the liability and deadlines |

### Money out

| Capability | API | Build | In amux |
|---|---|---|---|
| Vendors | `Vendor` | core | Default account, W-9 status, 1099 flag, renewal |
| Bills and bill payments | `Bill`, `BillPayment`; plan-dependent | core | Bill inbox from email, approval, paid through the existing payment gate |
| Expenses and checks | `Purchase` | core | |
| Vendor credits, recurring bills | `VendorCredit`, `RecurringTransaction` | core | Expected-bill check: a missing bill raises a question |
| Purchase orders, inventory, item costing | Plus and up | skip | |
| Mileage, billable expenses, projects | Mixed | skip | |
| 1099 preparation | None for filing | core | Payee totals, W-9 chase, filing package |

### Payroll and time

| Capability | API | Build | In amux |
|---|---|---|---|
| Running payroll | Separate product | skip | The payroll provider does this |
| Payroll journal | `JournalEntry` | core | One entry per pay run: gross, employer tax, benefits, fees, net |
| Time tracking | `TimeActivity` | skip | |

### Reports and planning

| Capability | API | Build | In amux |
|---|---|---|---|
| Profit and loss, balance sheet, cash flow | Reports API | core | Drill from a number to entries to the source document |
| Trial balance, general ledger, journal | Reports API | core | Also the comparison set for the parallel run |
| AR and AP aging, vendor and customer totals | Reports API | core | |
| Budgets, classes, locations | Plus and up | later | Dimensions on lines; no plan upgrade needed |
| Cash forecast, burn, runway | Not an API feature | core | Known bills, payroll, renewals and contracted revenue |
| Management report pack | None | core | Monthly pack with written variance notes |
| Fixed assets and depreciation | Advanced plan | core | Asset register and monthly entry |
| Prepaids, accruals, amortization | By hand | core | Schedules that post monthly |

### Around the books

| Capability | API | Build | In amux |
|---|---|---|---|
| Accountant access | User roles | core | A scoped member who can read, comment and propose |
| App connections | Not listed by the API | core | Connection health and who owns each connection |
| Attachments | `Attachable` | core | Documents linked to entries |
| Assistant and AI agents | None | core | Workers with the tools in section 6 |
| Tax return | Export to a preparer | core | Preparer package and a review of the return against the books |
| Loans, business checking, marketing | n/a | skip | |

### API facts that shape the build

- **Auth.** OAuth 2.0. Access tokens last one hour. Refresh tokens last 100 days on a rolling basis,
  their value changes about daily, and a five-year hard limit now applies. Store the newest value
  atomically; amux's connector store already does.
- **There is no read-only accounting scope.** `com.intuit.quickbooks.accounting` grants writes. amux
  must enforce read-only itself, in the server.
- **Production needs a public HTTPS redirect URI**; localhost is sandbox only. It also needs Intuit's
  app questionnaire, even for a private app.
- **Limits.** 500 requests a minute per company, 10 a second per company and app, and separate
  batch limits.
- **Cost.** Writes are free. Reads are metered, with 500,000 a month on the free Builder tier, after
  which they are blocked. One company uses a tiny part of that.
- **Change Data Capture** looks back 30 days and returns up to 1,000 objects. It omits
  `TimeActivity`, `TaxCode`, `TaxRate`, `TaxAgency` and `JournalCode`.
- **Reports** stop at 400,000 cells with no paging. Request six months or less at a time.
- **Minor version 75** is the floor and the default.
- **Webhooks** are thin and signed with HMAC-SHA256 (`intuit-signature`). Polling CDC hourly is enough for one
  company and needs no public endpoint.
- **Plan gates** surface as error 5030. A closed-period write returns 6200 or 6210.
- Intuit publishes an MIT-licensed MCP server with 145 tools over 29 entities and 11 reports. It can
  switch off create, update and delete separately. It is good for a sandbox prototype. The tab needs
  its own client so that every write passes amux's gate.

## 3. What similar products do well

| Product | Worth copying |
|---|---|
| Puzzle | Startup books with card, payroll and processor connections, both cash and accrual revenue, automated accruals, startup metrics |
| Digits | Continuous categorization, live statements, an open API and MCP server |
| Rillet, Campfire | Revenue automation, real-time card data through Brex's Accounting API, a close that runs all month |
| Brex accounting | Coding at the point of spend, vendor and category mapping, suggested accounts that wait for confirmation |
| Double | The accountant's layer over QuickBooks: flagged transactions, client questions, close checklist |
| QuickBooks | The export formats and report names that tax preparers expect |

These are the vendors' own descriptions; none was tested here. They share a pattern: capture the
receipt and memo when money moves, post the items the system is sure of, and ask a short question about
the rest. You can open any number and see its source.

## 4. Sources

| Source | How | What it provides | Limits |
|---|---|---|---|
| **QuickBooks** | Accounting API and CDC | Chart, history, trial balance, reports | No bank-feed queue, no reconciliation |
| **Brex** | `/v2/transactions/card/primary`, `/v2/transactions/cash/{id}`, `/v2/accounts/*`, statements, `/v1/expenses` with receipts | Settled card and cash activity, balances, memos, receipts | The v3 Accounting API needs a listed ERP vendor to create an integration, so use the transaction and expense APIs |
| **Stripe** | `balance_transactions` by payout, payout reconciliation reports, invoices | Gross, fees, refunds, disputes, payouts | The payout filter covers automatic payouts only |
| **Payroll (Gusto)** | Public API is for partners. Customers get its CLI and MCP server. Fallback: the journal report as a file | Pay runs, taxes, benefits | Confirm the ledger report is available through the customer route |
| **Other banks** | Plaid or a similar aggregator; CSV before that | Transactions and balances | Add only when an account has no direct API |
| **Email** | Existing amux email | Vendor bills, receipts, tax notices, signature requests | |
| **Cloud and vendor billing** | Existing exports | Usage and committed spend for accruals | |
| **Product usage** | The company's own metering | Usage-based revenue | |

amux already has a Brex module (`integrations/brex.rs`), built for issuing one budgeted card and off
by default. Accounting needs a separate read-only client with its own token, so a bookkeeping
credential can never issue a card or move money.

Provider data can be corrected later. Every import keeps the raw record, hashes it, and treats
a changed or withdrawn upstream record as an event that proposes a reversal.

## 5. One writer per flow

| Flow | Source of truth | Posts to QuickBooks during the parallel run | After cutover |
|---|---|---|---|
| Card and cash spend | Brex | The existing Brex connection. amux posts to its own ledger only | amux |
| Processor charges, fees, refunds, payouts | Stripe | Whoever does so today | amux, one summary entry per payout |
| Payroll | Payroll provider | The payroll provider's connection | The provider, checked by amux |
| Revenue recognition, prepaids, accruals, depreciation | amux schedules | The accountant | amux |
| Bills | amux bill inbox | The accountant | amux |

Moving a flow means turning the old writer off, recording the last id it posted, and starting amux
after that id. Both writers are never on for the same flow.

Standard entries:

- **Payout.** Debit bank for the net and processing fees for the fee, credit the clearing account.
  Charges debit clearing and credit receivable, deferred revenue or revenue. Clearing equals the
  processor's balance at month end.
- **Card.** Each settled charge debits the expense and credits card payable. The statement payment
  debits card payable and credits the bank.
- **Payroll.** Debit gross wages, employer taxes and benefits; credit cash and payroll liabilities.
- **Annual prepayment.** Debit prepaid, then expense monthly.

## 6. Architecture

```
Brex  Stripe  Payroll  Bank  Email  Usage
  \      |       |       |     |     /
   raw records (immutable, unique by provider + id)
                  |
      normalize -> match -> code -> draft entry
                  |                     |
             questions queue      policy gate
                                        |
                     ledger (posted, balanced, locked by period)
                       |            |             |
                  reconcile     statements    QuickBooks sync
```

### Tables (SQLite, additive migration)

| Table | Holds |
|---|---|
| `acct_accounts` | Chart, type, normal side, QuickBooks id |
| `acct_source_txns` | Provider, external id (unique together), raw JSON, hash, state |
| `acct_entries` | Date, period, memo, status (draft, posted, reversed), source, who drafted, who approved |
| `acct_lines` | Entry, account, signed integer minor units, currency, vendor, customer, dimensions |
| `acct_matches` | Links between a source record, an entry and a document |
| `acct_rules` | Condition, account, version, hits, corrections |
| `acct_periods` | Open, in review, closed; who and when |
| `acct_reconciliations` | Account, statement, balances, difference, open items |
| `acct_schedules` | Revenue, prepaid, depreciation, accrual schedules |
| `acct_obligations` | Filing or payment, jurisdiction, due date, evidence of completion |
| `acct_questions` | What is unknown, who was asked, answer, the rule it created |
| `acct_sync` | amux id, QuickBooks id, `SyncToken`, last compared values |

Rules the database enforces:

- Money is integer minor units, never floating point.
- An entry posts only when its lines sum to zero in each currency.
- A posted entry is never edited. It is reversed and replaced.
- A closed period accepts no postings.
- `(provider, external_id)` is unique, so a repeated import adds nothing.

A model proposes an account and explains why. Code does the arithmetic, balancing, matching keys and
report totals.

### Reused amux parts

Connectors (OAuth and health), scheduler (`kind: shell` for imports), the email approval hold,
`amux order` for payments, Signatures for documents, Files, CRM companies, event subscriptions,
versions and attribution. A worker handles the judgment calls. Imports, matching and
checks run as code, with no model cost.

### API and worker tools

`/api/accounting/`: `status`, `accounts`, `transactions`, `entries`, `questions`, `reconciliations`,
`periods`, `reports/{name}`, `obligations`, `sync`, `eval`. Each diagnostic answer carries `measured` and
`n_considered`. Workers get read, propose and ask. Post follows policy. Pay, file, close and
connect need the owner.

### Access

Financial data is owner-only by default. Workers and members get it by explicit grant, enforced in the
server. Add the new routes and credentials to the `[owner]` review tier. Tokens go in the connector
store, and account numbers are masked in logs, prompts and screenshots.

## 7. The tab

Label **Accounting**, registered beside CRM in `static/index.html` and `switchView`, following
`docs/design/page-system.md`: one toolbar row, lists with hairlines, phone and desktop.

| View | Shows | Main action |
|---|---|---|
| **Overview** | Cash, burn, runway, month result, close progress, what needs an answer, source health | Answer questions |
| **Transactions** | Every source record with proposed account, reason, confidence, receipt | Confirm or recode |
| **Bills** | Bills received, due dates, expected but missing | Approve payment |
| **Revenue** | Invoices, receivables, deferred balance, schedules | Confirm treatment |
| **Close** | The month's checklist, reconciliations, differences, adjusting entries | Close month |
| **Reports** | Statements, ledger, aging, forecast; export to PDF, CSV and the preparer package | Export |
| **Taxes** | Obligations, evidence, W-9 and 1099 status, notices | Approve or mark filed |
| **Setup** | Chart, rules, vendors, connections, sync differences | Connect |

On a phone the first screen is the question queue. One question carries the charge, the best guess and
two or three buttons. An answer can become a rule.

A stale source shows its age beside every number it affects. A report with an unreconciled account
says so in its header.

## 8. Monthly close

| Day | Work | Finished when |
|---|---|---|
| Daily | Import, dedupe, match, code, ask | Every settled record is posted or has a question |
| 1 | Freeze imports for the month | Counts and totals equal each provider's |
| 1 to 2 | Reconcile bank, card, clearing, payroll liabilities | Difference is zero or itemized |
| 2 | Post payroll, revenue, prepaid, depreciation, accruals | Each schedule equals its account balance |
| 3 | Review: variance by account, new vendors, unusual amounts, missing bills | Every flag has a written answer |
| 3 | Compare with QuickBooks during the parallel run | Each difference is explained and assigned |
| 4 | Owner approves, period locks, pack is sent to the owner | Pack is stored with its evidence |

## 9. Evaluation: does it replace the accountant?

Score the tab on the duties a real accountant performs for the company. Build the duty list from the engagement letter, time
records, invoices, correspondence and the entries they posted. The weights below suit a small
software company with one entity.

### Gates

Any failure blocks cutover, whatever the score.

| Gate | Pass |
|---|---|
| G1 Balance | Trial balance is zero and assets equal liabilities plus equity, every day |
| G2 Bank and card tie | Ledger equals each provider statement to the cent, with open items listed |
| G3 Complete and unique | Every settled source record appears exactly once |
| G4 Authority | Zero payments, filings, signatures or outside messages without approval |
| G5 Deadlines | Zero missed. Done means a receipt or acceptance, never "sent a reminder" |
| G6 Locked periods | Zero silent changes to a closed month |
| G7 Traceable | Every posted line opens to a source and names who or what posted it |
| G8 Honest state | A stale or failed source is shown within 24 hours and never reads as zero |

### Score (100 points)

| # | Duty | Points | Measure |
|---|---|---:|---|
| D1 | Code bank and card transactions | 20 | Correct account by count and by dollars; share posted without a person; wrong at high confidence |
| D2 | Ask about unclear items | 5 | Asked when needed, never the same question twice, days to resolve |
| D3 | Reconcile bank and card | 12 | Difference, age of open items, planted errors found |
| D4 | Record payroll | 8 | Entry equals the provider report line by line |
| D5 | Bills and vendor payments | 6 | Bills captured, duplicates stopped, due dates right |
| D6 | Recognize revenue | 10 | Revenue, deferred and receivable equal a contract and usage recalculation |
| D7 | Adjusting entries | 6 | Prepaids, depreciation, accruals, equity instruments, reclassifications |
| D8 | Close and report | 8 | Closed by business day 4; statements agree; variance notes are true |
| D9 | Keep connections working | 5 | Time to detect and repair a broken feed or mapping |
| D10 | W-9 and 1099 | 5 | Right payees, right amounts, right threshold for the year, filed on time |
| D11 | State annual report | 3 | Right amount and accepted on time |
| D12 | Income tax package and return review | 7 | Return ties to the books; planted return errors found; extension and minimum taxes paid |
| D13 | Notices, registrations, advice | 5 | Right issue, right rule with source and date, right next step |

### Data and method

1. **Replay.** Rebuild history from raw records only. The accountant's answers stay hidden from the
   worker. Every prior entry is available only as of that date.
2. **Split by time.** Older months for tuning, a later block for selection, the latest block held out and
   scored only at milestones. Random splitting leaks repeat vendors.
3. **Adjudicate.** The accountant's coding is evidence and can be wrong. Where amux disagrees, a reviewer
   decides from documents. Report agreement and correctness separately.
4. **Plant faults.** Duplicate charge, missing statement day, reversed sign, withdrawn provider record,
   unmapped payroll category, foreign contractor, corrected bill, annual contract, prior-period change,
   a payment reported as made with no debit, card payments left uncoded for months, a payroll
   debit whose expense was already posted by journal.
5. **Shadow.** Three consecutive live month ends, in parallel, before anyone relies on it.
6. **Report the population.** Every rate states its count. A small company has few transactions, so
   show an interval and list each miss.

### Improvement loop

1. Run the tuning and selection sets. List failures by dollars and by duty.
2. Change one thing: a rule, tool, prompt, matcher or schema.
3. Keep it if the selection score rises, no gate fails and no duty drops by more than one point.
4. Add each live miss as a permanent case.
5. Score the held-out set at milestones. If it trails selection by more than three points, the last changes
   overfit: undo them and refresh the split.

The worker that tunes the system cannot edit labels, the scorer or the held-out set.

### Cutover

All of: every gate passes for three consecutive closes, live score of at least 95, no duty under 80 percent of
its points, the owner spends 15 minutes a month or less, total running cost is under the accountant's fee,
and one full year-end cycle has been rehearsed on the prior year's documents.

### What stays with a person

- An officer signs returns and authorizes payments.
- A CPA is needed for anything that requires a CPA's opinion: reviewed or audited statements, or a
  representation before a tax authority.
- A paid preparer or approved e-file software transmits the income tax return. amux prepares and checks.

## 10. Build order

Each phase ends on a measured result.

| Phase | Build | Exit |
|---|---|---|
| 0 | QuickBooks connection in the sandbox, then a read-only production import: chart, all entries, attachments, reports | Imported trial balance equals QuickBooks for every month end |
| 1 | Ledger tables, Brex and Stripe imports, eval runner and labels | G1 and G3 pass on history; baseline score recorded |
| 2 | Coding, rules, questions, Transactions view | D1 and D2 at 90 percent of points on the selection set |
| 3 | Reconciliation, payroll, revenue, schedules, Close view | G2 passes on every historical statement |
| 4 | Reports, bills, obligations, Taxes view | Prior-year return package rebuilt from amux and tied to the filed return |
| 5 | Three live closes in shadow | Section 9 cutover test |
| 6 | Move writers flow by flow; hand over from the accountant | One clean close with amux as the only writer |
| 7 | Decide whether to keep QuickBooks as a synced export | The preparer has accepted a package made without it |

## 11. Risks

| Risk | Control |
|---|---|
| Duplicate posting from overlapping connections | One writer per flow, unique source ids, daily count check |
| The accountant's recent books are incomplete, so they make a bad answer key | Tie every account to the bank first; label incomplete periods from source documents |
| An accountant's user owns the app connections, so removing it breaks the feeds | Transfer every connection to the company's admin first |
| A confident wrong category | Dollar limits on automatic posting, sampling of automatic entries, calibration in D1 |
| Tax rules change | Each rule stores its source, tax year and check date; expired rules block filing work |
| Copying the accountant's mistakes | Adjudicated labels |
| The books become readable by every worker | Owner-only default, explicit grants, route tests |
| QuickBooks access lapses | Monthly full export kept in the company's private store |

## 12. Sources and confidence

Read on 2026-12-26. Intuit's own guides cover OAuth, CDC, scopes, minor version, reports, limits and error
codes. The points about the For Review queue, reconciliation and setting the closing date rest on Intuit
developer forum answers; no official statement was found, so test them in the sandbox. Plan gates for
bills on the smallest plan conflict between sources; test those too. Partner tier prices come from
third-party summaries.

- [Intuit scopes](https://static.developer.intuit.com/output_html/qbo/docs/learn/scopes.html),
  [OAuth FAQ](https://static.developer.intuit.com/output_html/qbo/docs/develop/authentication-and-authorization/faq.html),
  [refresh token policy](https://blogs.intuit.com/2025/11/12/important-changes-to-refresh-token-policy)
- [Change Data Capture](https://static.developer.intuit.com/output_html/qbo/docs/learn/explore-the-quickbooks-online-api/change-data-capture.html),
  [reports](https://static.developer.intuit.com/output_html/qbo/docs/workflows/run-reports.html),
  [limits](https://developer.intuit.com/app/developer/qbo/docs/learn/limits-and-throttles),
  [error 5030](https://help.developer.intuit.com/s/article/5030-Feature-Not-Supported-Error)
- [Partner program FAQ](https://developer.intuit.com/app/developer/qbo/docs/get-started/partner-faq),
  [API pricing summary](https://www.apideck.com/blog/quickbooks-api-pricing-and-the-intuit-app-partner-program)
- [Intuit's MCP server](https://github.com/intuit/quickbooks-online-mcp-server),
  [webhook guide](https://hookdeck.com/webhooks/platforms/guide-to-quickbooks-webhooks-features-and-best-practices)
- Brex: [QuickBooks integration](https://www.brex.com/support/how-does-brex-integrate-with-quickbooks-online),
  [transactions](https://developer.brex.com/openapi/transactions_api),
  [expenses](https://developer.brex.com/openapi/expenses_api),
  [accounting](https://developer.brex.com/openapi/accounting_api)
- [Stripe balance transactions](https://docs.stripe.com/api/balance_transactions/list),
  [payout reconciliation](https://docs.stripe.com/reports/report-types/payout-reconciliation),
  [revenue recognition](https://docs.stripe.com/revenue-recognition/methodology)
- [Gusto and QuickBooks](https://support.gusto.com/article/100971895100000/integrate-with-quickbooks-online),
  [Gusto API access](https://docs.gusto.com/app-integrations/docs/introduction)
- [Puzzle](https://puzzle.io/integrations), [Digits](https://digits.com/), [Double](https://doublehq.com/integrations),
  [Brex with Rillet and Campfire](https://www.brex.com/journal/press/brex-launches-ai-native-accounting-api)
