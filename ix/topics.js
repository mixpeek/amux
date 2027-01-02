/* The words in the interactive scenes (site/ix/scenes.js), by topic. A page picks one with data-topic; anything a
   topic leaves out comes from `default`. Every name and number is made up for the example.
   workers: short names. jobs: 2 to 4 words. papers: what comes in. asks: the one thing that needs a person. */
window.IX_TOPICS = {
  'default': {
    // the operating-system set
    systemHead: 'Four layers, one system', systemSub: 'Tap a layer to see what it does.',
    system: [
      ['People and agents', 'Everybody has a name, a role and rights. Agents sit on the team list beside people.'],
      ['Work', 'A request becomes a task with steps, checks and an approval where you want one.'],
      ['Artifacts and the record', 'Files, tables, apps and messages. Each keeps its versions, its source and who changed it.'],
      ['Every app you use', 'Through a connector, in the browser or on a desktop. Or ask a worker to build the app.'] ],
    life: {
      title: 'Close the books for March', start: 'Maya asks for the March close.', yes: 'Approve', no: 'Send back',
      steps: [['Asked', 'Maya, 9:02 pm'], ['Planned', 'finance set six steps'], ['Worked', 'finance matched 412 entries'], ['Checked', 'review ran it again: it adds up'], ['Approved', ''], ['Live', 'Sent to the board, 7:04 am'], ['Verified', 'review opened it and it is right']],
      fail: 'review found two entries off', fixed: 'finance fixed both entries', waits: 'waiting for you', ask: 'Everything adds up. Send the March report to the board?', approved: 'you said yes, 7:03 am', sent: 'you sent it back', going: 'Approved. It goes out.', again: 'Sent back. finance takes another look.', end: 'Done, and checked where the board reads it.' },
    line: { nodes: {
      ask: ['Maya', 'asked', 'Maya asked for the March close', 'Request 118, March 31, 9:02 pm. Everything to the right exists because of it.'],
      agent: ['finance', '', 'finance took the request, for Maya', 'Worker finance, with the rights Maya gave it. Started 9:03 pm.'],
      orders: ['Orders', 'table, v88', 'Orders was read, not changed', 'Version 88, read by finance at 9:05 pm. A later edit does not change this report.'],
      bank: ['Bank feed', 'your bank’s site', 'The bank feed was read at 9:06 pm', '412 entries, in the browser, by finance for Maya.'],
      rule: ['Close policy', 'document, v3', 'The close policy set the rules', 'Version 3, written by Sam. finance followed it, and the link is kept.'],
      book: ['Workbook', 'sheet, v7', 'finance made the workbook, version 7', 'Made from Orders v88, the bank feed and the policy. review checked it.'],
      ok: ['You', 'approved', 'You approved the send', 'April 1, 7:03 am, from your phone. The yes covers version 7 and nothing later.'],
      report: ['Report', 'sent to the board', 'This report traces back to Maya', 'Made from workbook v7 by finance, approved by you, sent at 7:04 am.'] } },
    auth: {
      label: 'How much finance may do alone', own: 'done, and signed', wait: 'asks you first',
      levels: [['Ask first', 'finance reads and drafts. You say yes to everything else.', 'Ask first'], ['Ask for the big ones', 'finance keeps the work moving and brings you what leaves the company.', 'Big ones'], ['Full authority', 'finance does the whole job inside the limits you set. Slide back to take it away.', 'Full authority']],
      acts: [['Read and draft', 0], ['Update the records', 1], ['Message the team', 1], ['Email a customer', 2], ['Pay within a limit', 2], ['Publish the page', 2]] },
    doc: {
      title: 'Spring launch plan', head: 'Every version, signed', cols: ['owner', 'budget', 'date'],
      rows: ['Website', 'Email', 'Ads', 'Events', 'Press', 'Partners'], who: ['Maya', 'design', 'Sam', 'finance'],
      // who, the cells it changed, what the version says, and its color on the night scale
      edits: [['Maya', ['1-1', '2-1', '3-1'], 'Named the owners', .05], ['finance, for Maya', ['1-2', '2-2', '3-2', '4-2'], 'Filled in the budget', .25], ['design, for Sam', ['4-1', '5-1', '6-1'], 'Added three owners', .4], ['Sam', ['1-3', '2-3'], 'Set the first two dates', .55], ['finance, for Maya', ['5-2', '6-2'], 'Moved money to press', .65], ['Maya', ['3-3', '4-3', '5-3', '6-3'], 'Set the rest of the dates', .75]] },
    workers: ['api', 'web', 'docs', 'review', 'data', 'infra'],
    jobs: ['Fix the login 500', 'Run the tests', 'Rate-limit uploads', 'Checkout for phones', 'Answer review notes', 'Open PR 418', 'Draft release notes', 'Publish them', 'Review PR 412', 'Review PR 418', 'Backfill March', 'Backfill April'],
    papers: ['Bug report', 'Pull request', 'Failing test', 'Log file', 'Issue 231', 'Dependency bump'],
    head: 'Work comes in. The routine part gets done.',
    asks: [
      { who: 'docs', q: 'Publish the notes?', yes: 'Publish', no: 'Later', done: 'Published. docs moved on.' },
      { who: 'api', q: 'Merge PR 412? Tests pass.', yes: 'Merge', no: 'Later', done: 'Merged into main.' },
      { who: 'data', q: 'Drop 3,104 duplicate rows?', yes: 'Drop them', no: 'Keep', done: 'Dropped. A copy is kept.' } ]
  },
  review: {
    workers: ['api', 'tests', 'review', 'web', 'docs', 'infra'],
    jobs: ['Read the diff', 'Run the tests', 'Check the auth path', 'Add a missing test', 'Answer the notes', 'Rerun CI', 'Review PR 412', 'Explain the risk', 'Review PR 418', 'Fix the flaky test', 'Update the changelog', 'Tidy the branch'],
    asks: [
      { who: 'review', q: 'Merge PR 412?', yes: 'Merge', no: 'Later', done: 'Merged into main.' },
      { who: 'tests', q: 'Skip the flaky test for now?', yes: 'Skip it', no: 'Fix it', done: 'Skipped, with an issue filed.' },
      { who: 'api', q: 'Change the public error code?', yes: 'Change it', no: 'Keep', done: 'Changed and noted in the docs.' } ]
  },
  data: {
    workers: ['eval', 'sweep', 'data', 'report', 'train', 'review'],
    jobs: ['Score the checkpoint', 'Compare to last week', 'Learning-rate sweep', 'Long-tail suite', 'Clean the train split', 'Plot the results', 'Write the report', 'Share it', 'Check the slices', 'Rerun seed 3', 'Backfill March', 'Backfill April'],
    papers: ['Eval log', 'Dataset shard', 'Failed run', 'Metrics file', 'Config change', 'Paper to read'],
    asks: [
      { who: 'data', q: 'Drop 3,104 duplicates?', yes: 'Drop them', no: 'Keep', done: 'Dropped. The original split is kept.' },
      { who: 'sweep', q: 'Stop the 3 losing runs?', yes: 'Stop them', no: 'Let them run', done: 'Stopped. The best run goes on.' },
      { who: 'report', q: 'Send the weekly report?', yes: 'Send', no: 'Later', done: 'Sent to the team.' } ]
  },
  ops: {
    workers: ['deploy', 'alerts', 'infra', 'logs', 'backup', 'review'],
    jobs: ['Read the error logs', 'Find the bad deploy', 'Rotate old logs', 'Plan the DB change', 'Patch the base image', 'Rerun the pipeline', 'Check the backups', 'Write the runbook', 'Tune the alerts', 'Bump dependencies', 'Clean old volumes', 'Test the restore'],
    papers: ['Alert', 'Error log', 'Deploy record', 'Cost report', 'Failed job', 'Security notice'],
    asks: [
      { who: 'infra', q: 'Apply the staging plan?', yes: 'Apply', no: 'Later', done: 'Applied. Nothing was destroyed.' },
      { who: 'deploy', q: 'Roll back to the last good build?', yes: 'Roll back', no: 'Wait', done: 'Rolled back. Errors stopped.' },
      { who: 'alerts', q: 'Mute the noisy disk alert?', yes: 'Mute', no: 'Keep', done: 'Muted for a week.' } ]
  },
  security: {
    workers: ['auth', 'deps', 'inputs', 'secrets', 'review', 'report'],
    jobs: ['Check the login flow', 'Scan dependencies', 'Test the inputs', 'Look for leaked keys', 'Read the headers', 'Check permissions', 'Write the findings', 'Rank them', 'Patch the upload', 'Test the patch', 'Review the fix', 'Rescan'],
    papers: ['Dependency notice', 'Access log', 'Config file', 'Token found', 'Permission change', 'Scan result'],
    asks: [
      { who: 'secrets', q: 'Rotate the exposed key?', yes: 'Rotate', no: 'Later', done: 'Ready for you to rotate, steps attached.' },
      { who: 'deps', q: 'Upgrade the flagged package?', yes: 'Upgrade', no: 'Later', done: 'Upgraded. Tests pass.' },
      { who: 'auth', q: 'Block old sessions?', yes: 'Block', no: 'Keep', done: 'Blocked. People sign in again.' } ]
  },
  freelance: {
    workers: ['shop', 'clinic', 'studio', 'invoices', 'review', 'mail'],
    jobs: ['Client A: fix checkout', 'Client A: run tests', 'Client A: write notes', 'Client B: new form', 'Client B: test phones', 'Client B: open a PR', 'Client C: speed pass', 'Client C: publish', 'Draft two invoices', 'Log the hours', 'Update WordPress', 'Check the backups'],
    papers: ['Client email', 'Bug report', 'New request', 'Invoice', 'Design file', 'Contract'],
    asks: [
      { who: 'studio', q: 'Send the draft?', yes: 'Send', no: 'Later', done: 'Sent to your client.' },
      { who: 'shop', q: 'Put the checkout fix live?', yes: 'Go live', no: 'Later', done: 'Live. The worker is watching it.' },
      { who: 'invoices', q: 'Send two November invoices?', yes: 'Send', no: 'Review', done: 'Sent.' } ]
  },
  business: {
    workers: ['inbox', 'invoices', 'calls', 'reports', 'filing', 'calendar'],
    jobs: ['Sort the inbox', 'Draft the replies', 'File attachments', 'Match 214 bank lines', 'Chase late invoices', 'Log the payments', 'Return missed calls', 'Book the visits', 'Write the weekly report', 'Check the numbers', 'Update the calendar', 'Tidy the records'],
    papers: ['Invoice', 'Client email', 'Signed form', 'Bank statement', 'Missed call', 'Contract'],
    head: 'Paper comes in. The usual ones file themselves.',
    asks: [
      { who: 'calls', q: 'Book the visit?', yes: 'Book', no: 'Later', done: 'Booked for Tuesday at 10.' },
      { who: 'invoices', q: 'Send 3 payment reminders?', yes: 'Send', no: 'Review', done: 'Sent. Replies come to you.' },
      { who: 'filing', q: 'This invoice has no PO. Pay it?', yes: 'Approve', no: 'Hold', done: 'Approved and filed.' } ]
  },
  'accounting-firms': {
    workers: ['docs', 'bank', 'close', 'review', 'notices', 'payroll'],
    jobs: ['Match 214 bank lines', 'Sort card charges', 'Reconcile accounts', 'Chase missing W-9s', 'Read the statements', 'File the receipts', 'Close Bayview', 'Send the package', 'Check the balances', 'Flag odd entries', 'Draft the notices', 'Update the tracker'],
    papers: ['Bank statement', 'Receipt', 'W-9', 'Card charges', 'Payroll report', 'Tax notice'],
    head: 'Month end comes in. The usual lines post themselves.',
    asks: [
      { who: 'close', q: 'Close November?', yes: 'Close', no: 'Review', done: 'Closed and filed.' },
      { who: 'bank', q: '$4,180 with no receipt. Ask the client?', yes: 'Ask', no: 'Hold', done: 'The client has your question.' },
      { who: 'docs', q: 'Remind 5 clients about documents?', yes: 'Send', no: 'Review', done: 'Reminders sent.' } ]
  },
  'skilled-nursing-facilities': {
    workers: ['census', 'intake', 'MDS', 'claims', 'staffing', 'reports'],
    jobs: ['Count the census', 'Check payer mix', 'Update the board', 'Read the referral', 'Verify coverage', 'List what is missing', 'Track MDS dates', 'Ask the nurse', 'Find denied claims', 'Draft the appeal', 'Check open shifts', 'Text the list'],
    papers: ['Referral', 'Coverage check', 'Denied claim', 'MDS due', 'Physician order', 'Shift request'],
    head: 'Referrals come in. The complete ones are ready to read.',
    asks: [
      { who: 'intake', q: 'Accept the referral?', yes: 'Accept', no: 'Hold', done: 'Accepted. The hospital has the reply.' },
      { who: 'claims', q: 'Send the appeal for this denial?', yes: 'Send', no: 'Review', done: 'Sent, with the notes attached.' },
      { who: 'MDS', q: 'Two assessments are due. Remind the nurse?', yes: 'Remind', no: 'Later', done: 'Reminder sent.' } ]
  },
  'healthcare-recruiting': {
    workers: ['match', 'licenses', 'submit', 'check-ins', 'records', 'rates'],
    jobs: ['Read the job order', 'Match candidates', 'Rank the top three', 'Check the license', 'Chase references', 'Update the file', 'Draft the submittal', 'Submit it', 'Text 9 travelers', 'Log the replies', 'Merge duplicates', 'Update start dates'],
    papers: ['Job order', 'Resume', 'License', 'Reference', 'Skills checklist', 'Timesheet'],
    head: 'Orders and files come in. The complete ones are ready to go.',
    asks: [
      { who: 'submit', q: 'Submit Maria R.?', yes: 'Submit', no: 'Edit', done: 'Submitted. A follow-up is set.' },
      { who: 'licenses', q: 'License ends in 20 days. Text the nurse?', yes: 'Text', no: 'Later', done: 'Texted.' },
      { who: 'rates', q: 'Quote $2,480 a week?', yes: 'Quote', no: 'Change', done: 'Quoted.' } ]
  },
  'dental-practices': {
    workers: ['insurance', 'recall', 'claims', 'schedule', 'calls', 'reports'],
    jobs: ['Check tomorrow\'s plans', 'Verify 14 patients', 'Flag the gaps', 'List overdue recalls', 'Text the reminders', 'Book the replies', 'Read the denial', 'Resend it', 'Fill the 2 pm gap', 'Confirm Friday', 'Return missed calls', 'Write the day sheet'],
    papers: ['Benefits check', 'Denied claim', 'New patient form', 'X-ray request', 'Recall list', 'Missed call'],
    head: 'Forms and claims come in. The clean ones are ready.',
    asks: [
      { who: 'claims', q: 'Resend the claim?', yes: 'Resend', no: 'Hold', done: 'Resent with the X-ray.' },
      { who: 'recall', q: 'Text 32 patients who are overdue?', yes: 'Text', no: 'Review', done: 'Texted. 6 have booked so far.' },
      { who: 'schedule', q: 'Offer the 2 pm gap to the waitlist?', yes: 'Offer', no: 'Later', done: 'Offered.' } ]
  },
  'merchant-cash-advance': {
    workers: ['intake', 'statements', 'packets', 'offers', 'contracts', 'renewals'],
    jobs: ['Open the submission', 'Sort the files', 'Reply to the broker', 'Read 7 statements', 'Find open positions', 'Average the deposits', 'Build the packet', 'Send the offer', 'Price from your rules', 'Fill the disclosure', 'Prepare the contract', 'Find renewals'],
    papers: ['Broker email', 'Bank statement', 'Application', 'Voided check', 'Disclosure', 'Renewal'],
    head: 'Deals come in. Each one is read before you open it.',
    asks: [
      { who: 'packets', q: 'Approve the terms?', yes: 'Approve', no: 'Decline', done: 'Approved. The contract is ready to sign.' },
      { who: 'statements', q: 'One open position, $310 a day. Go on?', yes: 'Go on', no: 'Decline', done: 'The packet goes to pricing.' },
      { who: 'renewals', q: 'Offer renewals to 4 merchants?', yes: 'Offer', no: 'Review', done: 'Offers drafted and sent.' } ]
  },
  'property-management': {
    workers: ['repairs', 'rent', 'leasing', 'vendors', 'owners', 'notices'],
    jobs: ['Sort repair requests', 'Text the vendor', 'Confirm the visit', 'Match rent payments', 'List late units', 'Draft the notices', 'Answer 11 inquiries', 'Renew 4B', 'Compare two quotes', 'Book the plumber', 'Draft owner reports', 'Check the totals'],
    papers: ['Repair request', 'Rent payment', 'Lease', 'Vendor invoice', 'Inquiry', 'Inspection'],
    head: 'Requests come in. The usual ones are handled.',
    asks: [
      { who: 'leasing', q: 'Renew the lease?', yes: 'Renew', no: 'Hold', done: 'The renewal went to the tenant.' },
      { who: 'vendors', q: 'Approve $640 for the water heater?', yes: 'Approve', no: 'Hold', done: 'Approved. The plumber is booked.' },
      { who: 'notices', q: 'Send 3 late-rent notices?', yes: 'Send', no: 'Review', done: 'Sent.' } ]
  },
  'home-services': {
    workers: ['leads', 'quotes', 'prices', 'schedule', 'reviews', 'invoices'],
    jobs: ['Answer the web lead', 'Find the customer', 'Offer a time', 'Draft two quotes', 'Follow up on five', 'Mark the wins', 'Check supplier costs', 'Update them', 'Fill Thursday', 'Text arrival times', 'Ask for reviews', 'Send the invoices'],
    papers: ['Web lead', 'Missed call', 'Supplier invoice', 'Quote request', 'Job photos', 'Review'],
    head: 'Leads and bills come in. The usual ones are handled.',
    asks: [
      { who: 'prices', q: 'Update 41 prices?', yes: 'Update', no: 'Review', done: 'Updated. Open quotes keep theirs.' },
      { who: 'quotes', q: 'Send the $1,925 water heater quote?', yes: 'Send', no: 'Edit', done: 'Sent to the customer.' },
      { who: 'reviews', q: 'Ask 8 happy customers for a review?', yes: 'Ask', no: 'Later', done: 'Asked by text.' } ]
  },
  'law-firms': {
    workers: ['intake', 'conflicts', 'letters', 'deadlines', 'billing', 'filing'],
    jobs: ['Read the inquiry', 'Search for conflicts', 'Open the matter', 'Compare the names', 'Check old matters', 'Note the match', 'Draft the letter', 'Send it', 'Track 6 deadlines', 'Remind the attorney', 'Draft time entries', 'File the documents'],
    papers: ['New inquiry', 'Court notice', 'Signed letter', 'Invoice', 'Discovery', 'Client email'],
    head: 'Inquiries come in. Nothing goes out without an attorney.',
    asks: [
      { who: 'letters', q: 'Send the letter?', yes: 'Send', no: 'Hold', done: 'Sent for signature.' },
      { who: 'conflicts', q: 'Possible conflict: same address as a closed matter. Clear it?', yes: 'Clear', no: 'Decline', done: 'Cleared by you. The letter is next.' },
      { who: 'deadlines', q: 'Add the answer date to the calendar?', yes: 'Add', no: 'Check', done: 'Added, with two reminders.' } ]
  },
  'trade-contractors': {
    workers: ['leads', 'dispatch', 'quotes', 'members', 'reviews', 'costs'],
    jobs: ['Answer the 7:42 lead', 'Find the customer', 'Pick the technician', 'Check the board', 'Fill the 8 am slot', 'Text arrival times', 'Follow up on quotes', 'Book one', 'List expired members', 'Draft renewals', 'Ask for reviews', 'Compare job costs'],
    papers: ['Web lead', 'Missed call', 'Job request', 'Estimate', 'Membership', 'Supplier bill'],
    head: 'Calls and leads come in. Good ones are ready to book.',
    asks: [
      { who: 'dispatch', q: 'Book 8 am?', yes: 'Book it', no: 'Edit', done: 'Booked. The customer has the text.' },
      { who: 'members', q: 'Offer renewal to 12 lapsed members?', yes: 'Offer', no: 'Review', done: 'Offers sent.' },
      { who: 'costs', q: 'This job ran 18% over. Flag it?', yes: 'Flag', no: 'Ignore', done: 'Flagged for the weekly review.' } ]
  }
};
