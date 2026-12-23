// The Email tab in Gmail's layout (owner, 2026-12-22: "reverse engineer Google
// Calendar and email and bake into amux"). The browser is given one connected
// mailbox with three conversations; every write the real dashboard makes is
// captured and checked for exactly what it sends to the server: archive and
// delete act on whole threads, star toggles, a reply carries the thread and
// the message it answers, compose sends Cc and Bcc. Gmail's frame is checked
// too: Compose, the folder rail with the unread count, search, the toolbar
// range, one row per conversation, and the keyboard (j, o, u, e, c). The
// server's half (Gmail's request shapes) is covered by the tests in
// integrations/gmail_mailbox.rs.
import { test, expect } from './fixtures';

const ACCT = 'me@work.test';
const now = Date.now();
const threads = () => [
  { id: 't1', thread_id: 't1', subject: 'Team Meetup', snippet: 'Sounds like a great idea', from: 'Pascal Roy <pascal@x.test>', to: ACCT,
    date: '', internal_date: now - 60_000, count: 2, unread: true, starred: false, important: false, has_attachment: true,
    labels: ['INBOX', 'UNREAD', 'Label_1'], senders: [{ name: 'me', unread: false }, { name: 'Pascal Roy', unread: true }], last_message_id: 'm2' },
  { id: 't2', thread_id: 't2', subject: 'Invoice', snippet: 'The invoice went out this morning', from: 'Ann Lee <ann@x.test>', to: ACCT,
    date: '', internal_date: now - 3_600_000, count: 1, unread: false, starred: true, important: false, has_attachment: false,
    labels: ['INBOX', 'STARRED'], senders: [{ name: 'Ann Lee', unread: false }], last_message_id: 'm3' },
  { id: 't3', thread_id: 't3', subject: 'Travel plans', snippet: 'Paris in September', from: 'Gary <gary@x.test>', to: ACCT,
    date: '', internal_date: now - 7_200_000, count: 1, unread: false, starred: false, important: false, has_attachment: false,
    labels: ['INBOX'], senders: [{ name: 'Gary', unread: false }], last_message_id: 'm4' },
];

test('the Email tab reads, files, answers and composes mail the way Gmail does', async ({ page }, info) => {
  const writes: { url: string; body: any }[] = [];
  const lists: string[] = [];
  await page.route(/\/api\/gmail\/accounts(?:\?.*)?$/, r => r.fulfill({ json: { accounts: [ACCT], health: {} } }));
  await page.route(/\/api\/gmail\/counts(?:\?.*)?$/, r => r.fulfill({ json: {
    labels: [{ id: 'INBOX', name: 'INBOX', type: 'system' }, { id: 'Label_1', name: 'Clients', type: 'user' }],
    counts: { INBOX: { threads_unread: 93, threads_total: 3613 }, Label_1: { threads_unread: 2, threads_total: 9 } },
  } }));
  await page.route(/\/api\/gmail\/threads\?/, r => { lists.push(r.request().url()); return r.fulfill({ json: { threads: threads(), next_page_token: 'p2', result_size_estimate: 3613, failed: 0 } }); });
  await page.route(/\/api\/gmail\/thread\/t1\?/, r => r.fulfill({ json: { thread_id: 't1', messages: [
    { id: 'm1', thread_id: 't1', from: `Me <${ACCT}>`, to: 'Pascal Roy <pascal@x.test>', cc: '', subject: 'Team Meetup', date: '', internal_date: now - 120_000,
      message_id_header: '<m1@x.test>', html_body: '', text_body: 'Shall we meet?', unread: false, labels: ['SENT'], attachments: [] },
    { id: 'm2', thread_id: 't1', from: 'Pascal Roy <pascal@x.test>', to: ACCT, cc: 'Zoe <zoe@x.test>', subject: 'Re: Team Meetup', date: '', internal_date: now - 60_000,
      message_id_header: '<m2@x.test>', html_body: '<p>Sounds like a <b>great</b> idea</p>', text_body: '', unread: true, labels: ['INBOX', 'UNREAD'],
      attachments: [{ filename: 'agenda.pdf', mime_type: 'application/pdf', size: 52000, attachment_id: 'att1', inline: false, kind: 'document' }] },
  ] } }));
  await page.route(/\/api\/gmail\/threads\/(modify|trash)$/, async r => {
    writes.push({ url: r.request().url(), body: r.request().postDataJSON() });
    await r.fulfill({ json: { ok: true, changed: (r.request().postDataJSON().ids || []).length, failed: [] } });
  });
  await page.route(/\/api\/gmail\/send$/, async r => {
    writes.push({ url: r.request().url(), body: r.request().postDataJSON() });
    await r.fulfill({ json: { ok: true, id: 'sent1', thread_id: 't1' } });
  });
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).switchView === 'function', null, { timeout: 30_000 });
  await page.evaluate(() => (window as any).switchView('email'));

  const view = page.locator('#email-view');
  const row = (subj: string) => view.locator('.gm-row', { hasText: subj });
  await expect(row('Team Meetup')).toBeVisible({ timeout: 20_000 });
  await expect(view.locator('.gm-row')).toHaveCount(3);
  await expect(row('Team Meetup')).toHaveClass(/unread/);
  await expect(row('Team Meetup')).toContainText('Clients');
  expect(lists[0]).toContain('label=INBOX');

  const mobile = info.project.name !== 'desktop';
  if (mobile) {
    // The rail is a drawer behind the menu button; the list keeps the screen.
    await expect(view.locator('.gm-rail')).not.toBeInViewport();
    await view.locator('.gm-rail-btn').click();
    await expect(view.locator('.gm-rail')).toBeInViewport();
    await expect(view.locator('.gm-folder', { hasText: 'Inbox' })).toContainText('93');
    await view.locator('.gm-scrim').click({ position: { x: 360, y: 300 } });
    await expect(view.locator('.gm-rail')).not.toBeInViewport();
    expect(await page.evaluate(() => document.documentElement.scrollWidth - innerWidth), 'no sideways overflow').toBeLessThanOrEqual(0);
  } else {
    // Gmail's frame: Compose, folders with the unread count, labels, amux's folders.
    await expect(view.locator('.gm-compose-btn')).toBeVisible();
    await expect(view.locator('.gm-folder.on', { hasText: 'Inbox' })).toContainText('93');
    for (const f of ['Starred', 'Snoozed', 'Sent', 'Drafts', 'All Mail', 'Spam', 'Trash', 'Clients', 'Priority', 'Scheduled']) {
      await expect(view.locator('.gm-folder', { hasText: f })).toBeVisible();
    }
    await expect(view.locator('.gm-range')).toHaveText('1–3 of about 3,613');
    // Keyboard: j moves the cursor, e archives the conversation under it.
    await page.locator('body').press('j');
    await page.locator('body').press('j');
    await expect(row('Invoice')).toHaveClass(/cursor/);
    await page.locator('body').press('e');
    await expect(row('Invoice')).toHaveCount(0);
    expect(writes.at(-1)!.body).toEqual({ account: ACCT, ids: ['t2'], add: [], remove: ['INBOX'] });
    await expect(page.locator('#gm-snack')).toContainText('Conversation archived');
  }

  // Star toggles on the row.
  await row('Travel plans').locator('.gm-star').click();
  expect(writes.at(-1)!.body).toEqual({ account: ACCT, ids: ['t3'], add: ['STARRED'], remove: [] });
  await expect(row('Travel plans').locator('.gm-star')).toHaveClass(/on/);

  // Bulk delete through the selection (desktop has the checkboxes).
  if (!mobile) {
    await row('Travel plans').locator('.gm-cb input').check();
    await expect(view.locator('.gm-selcount')).toHaveText('1 selected');
    await view.locator('#email-toolbar button[title^="Delete"]').click();
    await expect(row('Travel plans')).toHaveCount(0);
    expect(writes.at(-1)!.url).toMatch(/\/threads\/trash$/);
    expect(writes.at(-1)!.body).toEqual({ account: ACCT, ids: ['t3'], undo: false });
  }

  // Open a conversation: messages as cards, the older one folded, the file listed.
  await row('Team Meetup').click();
  const th = view.locator('#email-thread');
  await expect(th.locator('.gm-th-subj')).toHaveText('Team Meetup');
  await expect(th.locator('.gm-msg')).toHaveCount(2);
  await expect(th.locator('.gm-msg').first()).not.toHaveClass(/open/);
  await expect(th.locator('.gm-msg').last()).toHaveClass(/open/);
  await expect(th.locator('.gm-file', { hasText: 'agenda.pdf' })).toHaveAttribute('href', /\/api\/gmail\/attachment\?.*id=att1/);
  // The HTML body renders in a frame that can run no script.
  await expect(th.locator('iframe.gm-frame')).toHaveAttribute('sandbox', /allow-same-origin/);
  expect(await th.locator('iframe.gm-frame').getAttribute('sandbox')).not.toContain('allow-scripts');
  await expect(view.locator('#email-list')).toBeHidden();

  // Reply all: to the sender, Cc everyone else but me, threaded on the last message.
  await th.getByRole('button', { name: 'Reply all' }).click();
  const form = th.locator('.gm-inline form');
  await expect(form.locator('input[name=to]')).toHaveValue('Pascal Roy <pascal@x.test>');
  await expect(form.locator('input[name=cc]')).toHaveValue('Zoe <zoe@x.test>');
  await form.locator('textarea').fill('Count me in.');
  await form.getByRole('button', { name: 'Send' }).click();
  await expect(page.locator('#gm-snack')).toContainText('Message sent');
  const reply = writes.at(-1)!.body;
  expect(reply).toMatchObject({ account: ACCT, to: 'Pascal Roy <pascal@x.test>', cc: 'Zoe <zoe@x.test>', subject: 'Re: Team Meetup',
    body: 'Count me in.', thread_id: 't1', reply_to_message_id: '<m2@x.test>', references: '<m1@x.test> <m2@x.test>', signature: true });

  // u goes back to the list.
  await page.locator('body').press('u');
  await expect(view.locator('#email-list')).toBeVisible();

  // Compose: c opens the window; Cc and Bcc ride along.
  await page.locator('body').press('c');
  const cw = page.locator('#email-compose');
  await expect(cw).toBeVisible();
  await cw.locator('input[name=to]').fill('ann@x.test');
  await cw.getByRole('button', { name: 'Cc Bcc' }).click();
  await cw.locator('input[name=bcc]').fill('log@x.test');
  await cw.locator('input[name=subject]').fill('Hello');
  await cw.locator('textarea').fill('Hi Ann');
  await cw.getByRole('button', { name: 'Send' }).click();
  await expect(cw).toBeHidden();
  expect(writes.at(-1)!.body).toMatchObject({ account: ACCT, to: 'ann@x.test', cc: '', bcc: 'log@x.test', subject: 'Hello', body: 'Hi Ann', signature: true });
  expect(writes.at(-1)!.body.thread_id).toBeUndefined();

  // Search replaces the folder, with Gmail's syntax passed through.
  await view.locator('#email-search').fill('from:ann has:attachment');
  await view.locator('#email-search').press('Enter');
  await expect.poll(() => lists.at(-1)).toContain('q=from%3Aann+has%3Aattachment');
  expect(lists.at(-1)).not.toContain('label=');
});

// A refused write puts the row back as it was. The rollback once restored the
// same row objects the optimistic update had already edited, so a star Gmail
// refused stayed filled (review of c77136bd1). A 403 is used because the
// dashboard's outbox queues a 5xx for retry and answers 202, so that path
// never reaches the rollback.
test('a star Gmail refuses is taken back off the row', async ({ page }) => {
  await page.route(/\/api\/gmail\/accounts(?:\?.*)?$/, r => r.fulfill({ json: { accounts: [ACCT], health: {} } }));
  await page.route(/\/api\/gmail\/counts(?:\?.*)?$/, r => r.fulfill({ json: { labels: [], counts: {} } }));
  await page.route(/\/api\/gmail\/threads\?/, r => r.fulfill({ json: { threads: threads(), next_page_token: '', result_size_estimate: 3, failed: 0 } }));
  await page.route(/\/api\/gmail\/threads\/modify$/, r => r.fulfill({ status: 403, json: { error: 'Gmail refused the label change', code: 'owner_mailbox' } }));
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).switchView === 'function', null, { timeout: 30_000 });
  await page.evaluate(() => (window as any).switchView('email'));
  const star = page.locator('#email-view .gm-row', { hasText: 'Travel plans' }).locator('.gm-star');
  await expect(star).toBeVisible({ timeout: 20_000 });
  await expect(star).not.toHaveClass(/on/);
  const refused = page.waitForResponse(r => /\/api\/gmail\/threads\/modify$/.test(r.url()));
  await star.click();
  await refused;
  await expect(star).not.toHaveClass(/on/);
});
