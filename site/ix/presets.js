/* Sample runs for the interactive figures on amux.io (site/ix/ix.js). One entry per figure,
   named by data-preset. Every name, number and business here is made up for the example. */
window.IX_PRESETS = (function () {
  var T1 = '#125A61', T2 = '#2F8288', T3 = '#6DA9A8', Y = '#F5DDA7', O = '#F0A779';
  return {
    'home-team': {
      head: 'Worker · api', status: '6 workers · 1 needs you', doneStatus: '6 workers · nothing needs you', caption: 'Six workers, one screen · sample run',
      workers: [
        { name: 'api', agent: 'claude', meta: '~/code/shop · 4 min', lines: [
          { t: "Login returns 500 since this morning's deploy. Find out why and fix it." },
          { t: 'Read logs/api.log   412 lines', k: 'cmd' },
          { t: 'panic at src/auth/session.rs:88, unwrap() on None. The deploy dropped SESSION_KEY.' },
          { t: 'Edit src/auth/session.rs', k: 'cmd' },
          { t: '-  let key = env::var("SESSION_KEY").unwrap();', k: 'del' },
          { t: '+  let key = env::var("SESSION_KEY").context("SESSION_KEY is not set")?;', k: 'add' },
          { t: 'Run cargo test auth', k: 'cmd' },
          { t: '142 passed, 0 failed', k: 'ok' },
          { t: 'Commit  fix(auth): clear error when SESSION_KEY is missing', k: 'cmd' } ] },
        { name: 'web', agent: 'codex', meta: '~/code/shop/web · 22 min', lines: [
          { t: 'Rebuild checkout for phones.' }, { t: 'Edit web/checkout/Summary.tsx', k: 'cmd' },
          { t: 'Stacked the order summary under the form below 640px.' }, { t: 'Run npm test checkout', k: 'cmd' }, { t: '38 passed', k: 'ok' } ] },
        { name: 'docs', agent: 'claude', state: 'ask', meta: '~/code/shop/docs · 9 min', lines: [
          { t: 'Draft the 2.4 release notes from the merged PRs.' }, { t: 'Read 14 merged PRs', k: 'cmd' },
          { t: 'Wrote docs/releases/2.4.md: 6 fixes, 3 features, 1 breaking change called out.' }, { t: 'Waiting on you before it publishes.', k: 'warn' } ] },
        { name: 'review', agent: 'gemini', meta: '~/code/shop · 3 min', lines: [
          { t: 'Review the login fix.' }, { t: 'Read the diff on fix/session-key', k: 'cmd' }, { t: 'Looks right. One test was missing, I added it.', k: 'ok' } ] },
        { name: 'data', agent: 'opencode', meta: '~/code/etl · 41 min', lines: [
          { t: 'Backfill the April export.' }, { t: 'Run ./backfill --month 2026-04', k: 'cmd' }, { t: 'Hit the usage limit at 12:55. Resumed at 3:10.', k: 'warn' }, { t: '1.2M rows written', k: 'ok' } ] },
        { name: 'infra', agent: 'claude', state: 'idle', meta: 'idle', line: 'Idle. Waiting for the next card on the board.' } ],
      ask: { who: 'docs', text: 'ship the release notes for 2.4?', yes: 'Ship it', no: 'Not yet', yesDone: 'Published. docs moved the card to Done and picked up the next one.' }
    },
    'dev-terminal': {
      head: 'Worker · eval-a', status: '5 workers · 1 needs you', doneStatus: '5 workers · nothing needs you', caption: 'An eval run · sample run',
      workers: [
        { name: 'eval-a', agent: 'claude', meta: '~/ml/ranker · 11 min', lines: [
          { t: "Run the ranker eval on the new checkpoint and compare it to last week's." },
          { t: 'Run python eval.py --ckpt ckpt-0412 --suite retrieval', k: 'cmd' },
          { t: '12,400 queries loaded, scored in 41s' }, { t: 'nDCG@10    0.612    last week 0.587' }, { t: 'Recall@50  0.884    last week 0.871' },
          { t: 'Write reports/ckpt-0412.md', k: 'cmd' }, { t: 'Both up. No slice dropped more than 0.5 points.', k: 'ok' } ] },
        { name: 'eval-b', agent: 'codex', meta: '~/ml/ranker · 6 min', lines: [ { t: 'Run the long-tail suite on ckpt-0412.' }, { t: 'Run python eval.py --suite longtail', k: 'cmd' }, { t: '3,100 queries scored', k: 'ok' } ] },
        { name: 'sweep', agent: 'gemini', meta: '~/ml/sweeps · 2 h', lines: [ { t: 'Learning-rate sweep, 8 runs.' }, { t: 'Run sweep.py --grid lr', k: 'cmd' }, { t: '5 of 8 runs finished. Best so far: 3e-4.' } ] },
        { name: 'data', agent: 'claude', state: 'ask', meta: '~/ml/data · 18 min', lines: [ { t: 'Clean the train split.' }, { t: 'Run dedupe.py --split train', k: 'cmd' }, { t: '3,104 exact duplicates found across 2 sources.', k: 'warn' } ] },
        { name: 'report', agent: 'claude', state: 'idle', meta: 'idle', line: 'Idle. Writes the weekly report on Friday.' } ],
      ask: { who: 'data', text: 'drop 3,104 duplicate rows from the train split?', yes: 'Drop them', no: 'Keep them', yesDone: 'Dropped. A copy of the original split is kept for 30 days.' }
    },
    'dev-board': {
      head: 'Board · shop', status: '8 cards · 1 needs you', doneStatus: '8 cards · nothing needs you', caption: "The team's board · sample run",
      cards: [
        { col: 0, t: 'Rate-limit the upload endpoint', tag: 'web', tc: T1, who: 'codex', more: 'Next up for web when checkout is done.' },
        { col: 0, t: 'Backfill the March export', tag: 'data', tc: T2, who: 'opencode', more: 'Waits for the April backfill to finish.' },
        { col: 1, t: 'Fix the flaky checkout e2e', tag: 'tests', tc: T3, who: 'claude', p: 70, rate: 9, more: 'Found a race in the cart fixture. Rerunning 20 times to be sure.' },
        { col: 1, t: 'Move users to UUID keys', tag: 'api', tc: Y, who: 'claude', p: 35, rate: 7, more: 'Migration written. Running it on a copy of staging.' },
        { col: 2, t: 'Merge docs PR #418? CI green, reviewed', tag: 'docs', tc: O, who: '2m ago', yes: 'Merge', no: 'Open', more: 'Review worker: no blocking comments. 3 files changed.' },
        { col: 3, t: 'Login 500 after deploy, fixed', tag: 'api', tc: Y, who: '9:12am', more: 'Root cause: the deploy dropped SESSION_KEY.' },
        { col: 3, t: 'Terraform plan for staging DB', tag: 'infra', tc: O, who: '8:40am', more: 'Plan attached to the card. No destroys.' },
        { col: 3, t: 'Reviewed PR #415, one fix', tag: 'review', tc: T1, who: '8:05am', more: 'Asked for a missing test; api added it.' } ]
    },
    'solutions': {
      head: 'Board · your office', status: '7 cards · 1 needs you', doneStatus: '7 cards · nothing needs you', caption: 'One board, any business · sample run',
      cards: [
        { col: 0, t: 'Chase 9 clients for December statements', tag: 'documents', tc: T1, who: 'tomorrow', more: 'A friendly reminder goes to each, from your template.' },
        { col: 0, t: 'Renewal letters for March', tag: 'renewals', tc: T1, who: 'Mar 1', more: 'Drafted a month ahead, for you to read.' },
        { col: 1, t: "Verify benefits for tomorrow's patients", tag: 'eligibility', tc: T3, who: '18/22', p: 80, rate: 8, more: '4 plans need a phone call; the worker is calling them.' },
        { col: 1, t: 'Read 3 referral fax packets', tag: 'intake', tc: Y, who: 'now', p: 45, rate: 10, more: 'Pulls name, insurance and reason for referral into intake.' },
        { col: 2, t: 'Send 3 invoice reminders?', tag: 'billing', tc: O, who: '2m ago', yes: 'Send', no: 'Review', more: 'Lakeview Dental $1,240 · Ortiz Family $380 · Pine St Cafe $2,115' },
        { col: 3, t: "Next week's visits booked", tag: 'scheduling', tc: O, who: '8:15am' },
        { col: 3, t: 'Engagement letter signed', tag: 'letters', tc: T1, who: 'yesterday' } ]
    },
    'property-management': {
      head: 'Board · 3 buildings', status: '7 cards · 1 needs you', doneStatus: '7 cards · nothing needs you', caption: 'This week · sample run',
      cards: [
        { col: 0, t: 'Renewal offers for 14 leases ending in March', tag: 'renewals', tc: T1, who: 'Mar 1', more: 'Priced from your renewal rules and recent comps.' },
        { col: 0, t: 'Q4 owner statements', tag: 'investors', tc: T2, who: 'Jan 5', more: 'One statement per owner, from the ledger.' },
        { col: 1, t: 'Rent reminders to 23 tenants past due', tag: 'collections', tc: T3, who: 'today', p: 60, rate: 8, more: 'Polite first notice, in your words. Late fees follow your lease terms.' },
        { col: 1, t: 'Book a plumber for 3 open requests', tag: 'requests', tc: Y, who: 'today', p: 40, rate: 9, more: 'Asking your two preferred vendors for the earliest slot.' },
        { col: 2, t: 'Send renewal offers at +3.5% to 12 tenants?', tag: 'renewals', tc: T1, who: '5m ago', yes: 'Send', no: 'Review', more: '12 leases inside your +3% to +4% band. 2 are held back for you to price.' },
        { col: 3, t: 'Paid 31 vendor invoices against POs', tag: 'payables', tc: O, who: '8:12am' },
        { col: 3, t: 'Listed Unit 2B on Zillow', tag: 'leasing', tc: O, who: 'yesterday' } ]
    },
    'dev-overnight': {
      head: 'While you slept · shop', status: '7 done · 1 needs you', doneStatus: '8 done · nothing needs you', caption: '11pm to 7:40am · sample run',
      rows: [
        { time: '11:02pm', tag: 'api', tc: T1, text: 'Picked up: add pagination to /orders', more: 'Cursor-based, 50 per page, behind the same auth.' },
        { time: '11:48pm', tag: 'tests', tc: T2, text: 'Wrote 18 tests for the orders API, all pass' },
        { time: '1:15am', tag: 'api', tc: T1, text: 'Hit the usage limit, resumed on its own at 1:57am', state: 'resumed', more: 'amux waited for the limit to reset and sent the worker back to its card.' },
        { time: '2:30am', tag: 'web', tc: T3, text: 'Orders table scrolls without paging, behind a flag' },
        { time: '3:05am', tag: 'review', tc: Y, text: 'Reviewed both PRs: one comment, fixed by api' },
        { time: '5:40am', tag: 'docs', tc: O, text: 'Changelog for 2.4 drafted from the merged PRs' },
        { time: '7:38am', tag: 'docs', tc: O, text: 'Ship the 2.4 release notes?', state: 'ask', yes: 'Ship them', no: 'Not yet', yesDone: 'Shipped at 7:41am. The docs worker moved on to the next card.' } ]
    },
    'dental-practices': {
      head: 'Front office · last night', status: '6 done · 1 needs you', doneStatus: '7 done · nothing needs you', caption: 'Before the first patient · sample run',
      rows: [
        { time: '6:02pm', tag: 'eligibility', tc: T1, text: "Verified benefits for 18 of tomorrow's 22 patients" },
        { time: '6:40pm', tag: 'eligibility', tc: T1, text: 'Called the 4 plans that would not answer online, verified 3', more: 'One plan was closed. It is first on tomorrow morning.' },
        { time: '7:15pm', tag: 'predeterminations', tc: T2, text: 'Sent 2 crown predeterminations with x-rays and perio charts' },
        { time: '9:30pm', tag: 'denials', tc: T3, text: 'Crown denial for R. Patel: appeal drafted with narrative and x-rays', state: 'ask', yes: 'Send the appeal', no: 'Edit first', yesDone: 'Appeal sent through the clearinghouse. Follow-up set for 14 days.' },
        { time: '11:05pm', tag: 'status', tc: Y, text: 'Checked 9 open claims: 2 paid, 1 wants a narrative' },
        { time: '1:20am', tag: 'eligibility', tc: T1, text: 'Delta portal timed out, tried again at 1:50am', state: 'retried' },
        { time: '7:10am', tag: 'reports', tc: O, text: 'Morning summary sent to the office manager' } ]
    },
    'skilled-nursing-facilities': {
      head: 'The building · today', status: '6 done · 1 needs you', doneStatus: '7 done · nothing needs you', caption: 'The building this morning · sample run',
      rows: [
        { time: '6:00am', tag: 'eligibility', tc: T1, text: 'Medicare and Medicaid verified for 4 new referrals' },
        { time: '6:25am', tag: 'referrals', tc: T2, text: '3 hospital fax packets read into intake' },
        { time: '7:10am', tag: 'triple-check', tc: T3, text: 'December claims matched to MDS and orders: 61 of 63 clean' },
        { time: '7:12am', tag: 'triple-check', tc: T3, text: '2 claims missing a signed order, nurse manager told' },
        { time: '8:30am', tag: 'mds', tc: Y, text: '3 assessment windows close Friday, on the calendar' },
        { time: '9:05am', tag: 'adr', tc: O, text: 'ADR response for resident J.K. assembled, 142 pages', state: 'ask', yes: 'Submit it', no: 'Review first', yesDone: 'Submitted to the contractor. Confirmation saved to the resident file.' },
        { time: '9:40am', tag: 'owner', tc: O, text: 'Census and occupancy summary sent' } ]
    },
    'law-firms': {
      head: 'Intake · conflicts · letters', status: '1 needs an attorney', doneStatus: 'Nothing needs you', caption: 'The Hale inquiry · sample run',
      record: { title: 'Inquiry · Dana Hale', meta: 'web form · 9:14am', rows: [
        ['Matter', 'Residential lease dispute'], ['Opposing party', 'Ridgeline Property Group'], ['Address', '41 Alder St, Unit 3'],
        ['Conflict search', '1 match in Clio', 'flag'], ['Match', 'Former client M. Ortega, same unit, matter closed 2024', 'flag'], ['Engagement letter', 'Drafted from the lease-dispute template'] ],
        note: 'Nothing goes to the client until an attorney clears the conflict.' },
      ask: { tag: 'conflicts needs you', title: 'Possible conflict on the Hale inquiry', checks: [["Same unit as a former client's closed matter", 'clio'], ['Different parties, no shared opposing counsel', 'clio'], ['Letter goes out through DocuSign on clear', 'letters']],
        yes: 'Clear', no: 'Decline', yesDone: 'Cleared. The engagement letter went to Dana Hale through DocuSign.', noDone: 'Declined. A decline letter is drafted for the attorney to send.' }
    },
    'dev-review': {
      head: 'Review · api', status: '1 needs you', doneStatus: 'Nothing needs you', caption: 'PR #412 · sample run',
      record: { title: 'PR #412 fix(auth): SESSION_KEY', meta: 'api · claude', rows: [
        ['Branch', 'fix/session-key'], ['Files', '3 changed, +24 -6'], ['Tests', '142 passed, 0 failed', 'ok'], ['CI', 'green in 4m 12s', 'ok'],
        ['Reviewer', 'review worker: no blocking comments'], ['Risk', 'touches auth; no schema change', 'flag'] ],
        note: 'The review worker read the diff and the failing log before you saw it.' },
      ask: { tag: 'review needs you', title: 'Merge PR #412 into main?', checks: [['Root cause: the deploy dropped SESSION_KEY', 'api'], ['A new test covers the missing-key path', 'tests'], ["CI green on main's latest commit", 'ci']],
        yes: 'Merge', no: 'Request changes', yesDone: 'Merged into main. The api worker closed its card.', noDone: 'Sent back to api with your note. It will ping you when it is ready again.' }
    },
    'home-services': {
      head: 'Price book · 612 items', status: '1 needs you', doneStatus: 'Nothing needs you', caption: 'Prices that follow costs · sample run',
      record: { title: 'Price book update', meta: 'supplier costs · this week', rows: [
        ['Water heater 50 gal', '$1,840 → $1,925', 'flag'], ['Copper 3/4 in, per ft', '$6.10 → $6.85', 'flag'], ['PVC fittings kit', '$42 → $44', 'flag'],
        ['Service call', '$129, no change'], ['Items changed', '41 of 612'], ['Margin on them', '31% now, 38% after'] ],
        note: 'Open quotes keep the prices the customer saw.' },
      ask: { tag: 'price-book needs you', title: 'Update 41 prices in the price book?', checks: [['3 suppliers raised costs this week', 'supplier-costs'], ['Margin on those items fell to 31%', 'job-costing'], ['Open quotes keep their old prices', 'quotes']],
        yes: 'Update', no: 'Review', yesDone: '41 prices updated. Margin on them is back to 38%.', noDone: 'Held. The list of 41 changes is on your approvals.' }
    },
    'merchant-cash-advance': {
      head: 'Deals · Rivera Auto Repair', status: '1 needs you', doneStatus: 'Nothing needs you', caption: 'Same-day decision · sample run',
      record: { title: 'Decision packet · Rivera Auto', meta: '7 statements read', rows: [
        ['Avg monthly deposits', '$84,200'], ['Avg daily balance', '$11,350'], ['NSFs, 6 months', '2'], ['Open positions', '1, $310 a day', 'flag'],
        ['Requested', '$60,000'], ['Terms from your rules', '$60,000 · 1.38 · 140 days'], ['Disclosure', 'State form filled, ready to send'] ],
        note: "Statements, packet and disclosure were built from the broker's email." },
      ask: { tag: 'packets needs you', title: 'Approve terms for Rivera Auto?', checks: [['Deposits steady for 7 months', 'statements'], ['One open position, inside your stacking rule', 'packets'], ['Contract ready for DocuSign', 'contracts']],
        yes: 'Approve', no: 'Decline', yesDone: 'Approved. The contract and disclosure went to the broker for signature.', noDone: 'Declined. The broker gets a short decline note from your template.' }
    },
    'trade-contractors': {
      head: 'Leads · today', status: '1 needs you', doneStatus: 'Nothing needs you', caption: 'A web lead, booked · sample run',
      record: { title: 'New lead: no cooling, two-story home', meta: 'web form · 7:42 pm', rows: [
        ['Customer', 'Found in ServiceTitan, last visit May 2025'], ['Job type', 'AC repair, diagnostic'], ['Open slot', 'Tomorrow, 8 to 10 am', 'flag'],
        ['Technician', 'Certified on this system, already nearby'], ['Membership', 'Expired in August'], ['Reply', 'Drafted, with the arrival window and the visit fee'] ],
        note: 'The booking and the text go out together, once you approve.' },
      ask: { tag: 'booking needs you', title: 'Book tomorrow at 8 and text the customer?', checks: [['Asked for the first morning slot', 'web form'], ['Slot is open on the dispatch board', 'ServiceTitan'], ['Visit fee matches your price book', 'ServiceTitan']],
        yes: 'Book it', no: 'Edit', yesDone: 'Booked in ServiceTitan for 8 to 10 am. The customer has the text.', noDone: 'Held for your edit. The slot stays open for an hour.' }
    },
    'accounting-firms': {
      head: 'Close · 41 clients', status: 'Day 6 of 10', caption: 'November close · sample month', days: 10, day: 6,
      cols: [
        { label: 'Documents', badge: 'Chasing', title: 'Client documents in', of: 240, color: '#2A55D6', series: [48, 96, 139, 170, 194, 212], rows: [['Bayview Dental', 'complete', '18/18'], ['Lee & Sons', 'reminded', '5/9'], ['Harbor Cafe', 'needs you', '2/8']] },
        { label: 'Categorize', badge: 'Posted', title: 'Card lines categorized', color: '#0D7377', series: [520, 1240, 1980, 2700, 3390, 3904], rows: [['Rules matched', 'posted', '3,611'], ['Learned from you', 'posted', '255'], ['Unclear', 'needs you', '38']] },
        { label: 'Close', badge: 'On track', title: 'Clients closed', of: 41, color: '#A93F10', series: [2, 6, 11, 17, 22, 27], rows: [['Reconciled', 'done', '27'], ['Waiting on docs', 'open', '11'], ['Review', 'needs you', '3']] } ]
    },
    'healthcare-recruiting': {
      head: 'Recruiter · phone', status: '1 needs you', doneStatus: 'Nothing needs you', caption: 'A submittal from your phone · sample run',
      threads: [
        { title: 'amux · 6 workers · Northfield desk', msgs: [
          ['you', 'Any travel RNs for the Northfield ICU order?'],
          ['it', '3 match: ICU, 2+ years, licensed, free Feb 3. Top is Maria R., 6 years ICU, compact license.'],
          ['you', 'Send me her submittal'],
          ['it', "Drafted with her profile, skills checklist and both references. It's on your approvals."],
          ['you', 'Bill rate?'], ['it', "$2,480 a week, inside the order's range."] ] },
        { title: 'amux · submittals', card: { title: 'Submit Maria R. to Northfield ICU?', sub: 'Meets all 6 requirements on the job order.',
          rows: [['License', 'RN, compact'], ['ICU', '6 years'], ['Available', 'Feb 3'], ['References', '2 of 2']], yes: 'Submit', no: 'Edit',
          detail: 'Profile, skills checklist and both references are attached. The bill rate is $2,480 a week.',
          yesDone: 'Submitted to Northfield. The worker follows up if there is no answer by Thursday.', doneItem: 'Maria R. submitted to Northfield ICU',
          doneLabel: 'Done this morning', done: [['214 duplicate profiles merged', '6:10am'], ['9 traveler check-ins', '7:30am']] } } ]
    },
    'concierge': {
      head: 'Owner · phone', status: '1 needs you', doneStatus: 'Nothing needs you', caption: 'Your office, from your phone · sample run',
      threads: [
        { title: 'amux · your office · 6 workers', msgs: [
          ['you', 'How did the office do this week?'],
          ['it', '41 visits booked, 27 forms filed, 12 invoice reminders sent. 3 invoices are over 30 days late.'],
          ['you', 'Remind those 3 again, a bit warmer'],
          ['it', "Drafted 3 in your voice, each with the amount and due date. They're on your approvals."] ] },
        { title: 'amux · billing', card: { title: 'Send 3 invoice reminders?', sub: 'Drafted from your template. Nothing goes out until you say so.',
          rows: [['Lakeview Dental', '$1,240'], ['Ortiz Family', '$380'], ['Pine St Cafe', '$2,115']], yes: 'Send all', no: 'Review',
          detail: '"Hi, a friendly note that this invoice is now past due. You can pay at the link below, and reply here with any questions."',
          yesDone: 'Sent. Each reminder went from your own email address.', doneItem: '3 invoice reminders sent',
          done: [["Next week's visits booked", '8:15am'], ['Records filed', '10:02am']] } } ]
    }
  };
})();
