// The owner, 2026-12-25: "make it so when I select an email that stays as the
// default. Also opening an email and any other ... detail view in mobile should
// have the same worker details peek view where I have focus view and dragging the
// top to the top so I can full height". The mailbox picker keeps its choice across
// a reload and on a device that has never seen it, and every full-screen detail on
// a phone carries the worker page's grip: up (or a tap) folds the header to the
// slim bar and gives the content the room, down brings it back.
import { test, expect, Page } from './fixtures';

const A = 'first@work.test', B = 'second@work.test';
const now = Date.now();
const thread = (id: string, subject: string) => ({ id, thread_id: id, subject, snippet: 'Hello', from: 'Pascal Roy <pascal@x.test>', to: B, date: '',
  internal_date: now - 60_000, count: 1, unread: false, starred: false, important: false, has_attachment: false, labels: ['INBOX'],
  senders: [{ name: 'Pascal Roy', unread: false }], last_message_id: id + 'm' });

async function mail(page: Page) {
  const asked: string[] = [];
  await page.route(/\/api\/gmail\/accounts(?:\?.*)?$/, r => r.fulfill({ json: { accounts: [A, B], health: {} } }));
  await page.route(/\/api\/gmail\/counts(?:\?.*)?$/, r => r.fulfill({ json: { labels: [], counts: {} } }));
  await page.route(/\/api\/gmail\/threads\?/, r => {
    asked.push(new URL(r.request().url()).searchParams.get('account') || '');
    return r.fulfill({ json: { threads: [thread('t1', 'Team Meetup'), thread('t2', 'Invoice')], next_page_token: '', result_size_estimate: 2, failed: 0 } });
  });
  return asked;
}
async function body(page: Page) {
  await page.route(/\/api\/gmail\/thread\/t\d\?/, r => {
    const id = /thread\/(t\d)/.exec(r.request().url())![1];
    return r.fulfill({ json: { thread_id: id, messages: [{ id: id + 'm', thread_id: id, from: 'Pascal Roy <pascal@x.test>', to: B, cc: '',
      subject: id === 't1' ? 'Team Meetup' : 'Invoice', date: '', internal_date: now, message_id_header: '<m@x.test>', html_body: '',
      text_body: 'A long line of the message.\n'.repeat(120), unread: false, labels: ['INBOX'], attachments: [] }] } });
  });
}
async function go(page: Page, view: string) {
  await page.waitForFunction(() => typeof (window as any).switchView === 'function', null, { timeout: 30_000 });
  await page.evaluate(v => (window as any).switchView(v), view);
}
async function drag(page: Page, root: string, on: string, dy: number) {
  const b = (await page.locator(`${root} ${on}`).boundingBox())!;
  await page.mouse.move(b.x + b.width / 3, b.y + b.height / 2);
  await page.mouse.down();
  await page.mouse.move(b.x + b.width / 3, b.y + b.height / 2 + dy, { steps: 5 });
  await page.mouse.up();
}
async function auth(page: Page) {
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  return { Authorization: `Bearer ${token}` };
}
const height = (page: Page, sel: string) => page.locator(sel).evaluate(e => e.getBoundingClientRect().height);

// Every detail goes through the same moves.
async function folds(page: Page, root: string, content: string, name: string, head: string) {
  const r = page.locator(root);
  await expect(r.locator('.dh-grip')).toBeVisible();
  await expect(r.locator('.dh-bar')).toBeHidden();
  await expect(r.locator(head).first()).toBeVisible();
  // Nothing of the page behind shows above the detail or takes its taps.
  expect(await r.evaluate(e => { const b = e.getBoundingClientRect(); return { x: b.left, w: Math.round(b.width) === innerWidth, top: e.contains(document.elementFromPoint(innerWidth / 2, b.top + 14)) }; }))
    .toEqual({ x: 0, w: true, top: true });
  const full = await height(page, content);
  await drag(page, root, '.dh-grip', -60);
  await expect(r).toHaveClass(/dh-folded/);
  await expect(r.locator(head).first()).toBeHidden();
  await expect(r.locator('.dh-bar')).toContainText(name);
  expect(await height(page, content), 'the content gains the header\'s room').toBeGreaterThanOrEqual(full + 20);
  const bar = await r.locator('.dh-bar').boundingBox();
  expect(bar!.y, 'the slim bar is at the top').toBeLessThan(20);
  expect(bar!.height).toBeLessThanOrEqual(34);
  await drag(page, root, '.dh-bar', 60);
  await expect(r).not.toHaveClass(/dh-folded/);
  await r.locator('.dh-grip').click();
  await expect(r).toHaveClass(/dh-folded/);
  await r.locator('.dh-expand').click();
  await expect(r.locator(head).first()).toBeVisible();
  await r.locator('.dh-grip').click();
}

test('the mailbox picked stays the default, here and on a new device', async ({ page }) => {
  const asked = await mail(page);
  await page.goto('/');
  const headers = await auth(page);
  const clear = async () => expect((await page.request.post('/api/prefs', { headers, data: { key: 'email_default_account', value: '' } })).ok()).toBe(true);
  await clear();
  await go(page, 'email');
  const pick = page.locator('#email-subtabs select');
  await expect(pick).toHaveValue(A, { timeout: 20_000 });
  const saved = page.waitForResponse(r => r.url().includes('/api/prefs') && r.request().method() === 'POST' && (r.request().postData() || '').includes('email_default_account'));
  await pick.selectOption(B);
  expect((await saved).ok()).toBe(true);
  await page.evaluate(() => localStorage.removeItem('amux_email_default_account'));   // a device that never saw the pick
  asked.length = 0;
  await page.reload();
  await go(page, 'email');
  await expect(pick).toHaveValue(B, { timeout: 20_000 });
  await expect(page.locator('#email-view .gm-row')).toHaveCount(2);
  expect(new Set(asked), 'the first mailbox is never loaded on the way').toEqual(new Set([B]));
  await clear();
});

test('an open email folds like the worker page, remembers it, and Back returns to the list', async ({ page }, info) => {
  await mail(page); await body(page);
  await page.goto('/');
  await go(page, 'email');
  const row = page.locator('#email-view .gm-row', { hasText: 'Team Meetup' });
  await row.click({ timeout: 20_000 });
  await expect(page.locator('#email-thread .gm-msg')).toBeVisible();
  if (info.project.name === 'desktop') {
    await expect(page.locator('#email-view .dh-grip')).toBeHidden();
    await expect(page.locator('#email-view .gm-top')).toBeVisible();
    expect(await page.locator('#email-view').evaluate(e => getComputedStyle(e).position)).toBe('relative');
    return;
  }
  await folds(page, '#email-view', '#email-thread', 'Team Meetup', '.gm-toolbar');
  await page.locator('#email-view .dh-close').click();
  await expect(row).toBeVisible();
  await expect(page.locator('#email-view .gm-top')).toBeVisible();
  // The next one opens folded, with its own name.
  await page.locator('#email-view .gm-row', { hasText: 'Invoice' }).click();
  await expect(page.locator('#email-view .dh-bar')).toContainText('Invoice');
  await page.waitForFunction(() => location.hash.includes('t2'));
  await page.goBack();
  await expect(row).toBeVisible();
  await expect(page.locator('#email-view')).not.toHaveClass(/gm-reading/);
  // Tapped at once, sooner than places are noted: Back is still the list.
  await page.evaluate(() => { (window as any)._gmOpen(0); (window as any)._gmBack(); (window as any)._gmOpen(1); });
  await page.waitForFunction(() => location.hash.includes('t2'));
  await page.goBack();
  await expect(row).toBeVisible();
});

test('a card, a schedule, a file and a drawer fold the same way', async ({ page, request }, info) => {
  const phone = info.project.name !== 'desktop';
  await page.goto('/');
  const headers = await auth(page);
  const make = async (url: string, data: object) => { const r = await request.post(url, { headers, data }); expect(r.ok(), await r.text()).toBe(true); return r.json(); };
  const card = await make('/api/board', { title: 'Fold me ' + info.project.name + now, desc: 'line\n\n'.repeat(80), status: 'backlog' });
  const sched = await make('/api/schedules', { title: 'Nightly ' + info.project.name, command: 'true', kind: 'shell', schedule_expr: 'daily at 3am', enabled: 0 });
  await go(page, 'board');
  await page.evaluate(id => (window as any).openBoardDetail(id), card.id);
  if (!phone) { await expect(page.locator('#board-detail-overlay')).toBeVisible(); await expect(page.locator('#board-detail-overlay .dh-grip')).toBeHidden(); }
  else await folds(page, '#board-detail-overlay', '#board-detail-overlay .board-detail-body', 'Fold me', '.overlay-header');
  await page.evaluate(() => (window as any).closeBoardDetail());

  if (phone) {
    await go(page, 'scheduler');
    await page.waitForFunction(id => { (window as any).openSchedDetail(id); return !document.getElementById('sched-detail')!.hidden; }, sched.id || sched.schedule?.id, { timeout: 15_000 });
    await page.waitForTimeout(300);
    await folds(page, '#sched-detail .sx-detail', '#sched-detail-body', 'Nightly', '.sx-tabs');
    await page.locator('#sched-detail .dh-close').click();
    await expect(page.locator('#sched-detail')).toBeHidden();

    await page.route(/\/api\/file\?/, r => r.fulfill({ json: { path: '/tmp/fold.txt', content: 'text\n'.repeat(200), size: 1000, mtime: now / 1000 } }));
    await page.evaluate(() => (window as any).openFilePreview('/tmp/fold.txt'));
    await expect(page.locator('#file-overlay')).toHaveClass(/active/);
    await folds(page, '#file-overlay', '#file-body', 'fold.txt', '.file-overlay-header');
    await page.locator('#file-overlay .dh-close').click();
    await expect(page.locator('#file-overlay')).not.toHaveClass(/active/);

    // A drawer is rebuilt on every repaint: it stays folded, with one grip.
    await go(page, 'connectors');
    await page.waitForFunction(() => { try { (window as any)._connOpen('google-gmail'); } catch (e) { return false; } return !!document.querySelector('#cx-drawer .cx-dhead'); }, null, { timeout: 15_000 });
    await folds(page, '#cx-drawer', '#cx-drawer .cx-dbody', 'Gmail', '.cx-dhead');
    await page.evaluate(() => (window as any)._connDrawerRender());
    await expect(page.locator('#cx-drawer .dh-grip')).toHaveCount(1);
    await expect(page.locator('#cx-drawer .dh-bar')).toContainText('Gmail');
    await expect(page.locator('#cx-drawer .cx-dhead')).toBeHidden();
    await page.locator('#cx-drawer .dh-close').click();
    await expect(page.locator('#cx-drawer')).toHaveCount(0);
  }
});
