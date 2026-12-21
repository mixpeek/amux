// Owner, 2026-12-21: "This is missing from email" (a one-off CRM email showed
// no From) and "We need better feedback ... stays present even if its approved".
// The Outbound tab advances only once the server accepts a decision (541ca5db3,
// ef68f252d); this pins the From pick and what each outcome says.
//
// Real server, real touches. Two things are staged at the browser's edge: the
// list of connected Google accounts (the test server has none, and a fake token
// would call Google) and a slow or refusing answer, which is the state the
// owner was looking at. What the server does with `from` is pinned in Rust:
// crm_sender::a_one_off_email_goes_from_the_address_the_owner_picked.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

test('a one-off email takes its From, says where it goes, and a refusal keeps it with the reason', async ({ page, request }, info) => {
  test.setTimeout(120_000);
  const run = `${info.repeatEachIndex}-${Math.random().toString(36).slice(2, 8)}`;
  const worker = `ob-fb-${info.project.name}-${run}`.replace(/[^a-z0-9-]/gi, '-').toLowerCase();
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const uiToken = await page.evaluate(() => (window as any)._AMUX_UI_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  expect((await request.post('/api/sessions', { headers: auth, data: { name: worker, dir: '/tmp', start: false } })).status()).toBe(201);
  // One contact per email: the CRM refuses a second open email to one person.
  const contacts: string[] = [];
  const tids: string[] = [];
  for (const n of [1, 2]) {
    const c = await request.post('/api/crm/contacts', { headers: auth, data: { name: `Ada${n} From ${run}`, email: `ada${n}-${run}@example.com` } });
    expect(c.ok(), await c.text()).toBeTruthy();
    const contact = (await c.json()).id as string;
    contacts.push(contact);
    const t = await request.post('/api/crm/touches', {
      headers: { ...auth, 'X-Amux-Session': worker },
      data: { contact_id: contact, channel: 'email', action: 'email', body: `Subject: Note ${n} ${run}\n\nHi Ada, note ${n} ${run}`, assignee: worker },
    });
    expect(t.ok(), await t.text()).toBeTruthy();
    tids.push((await t.json()).id as string);
  }
  const refs = tids.map((t) => `crm:${t}`);
  const accounts = ['info@example.com', 'me@example.com'];
  let feedGate: Promise<void> = Promise.resolve();
  await page.route(/\/api\/outbound\/feed/, async (route) => {
    const res = await route.fetch();
    const d = await res.json();
    for (const it of d.items || []) if (refs.includes(it.ref) && it.state === 'needs') { it.from_options = accounts; it.account = ''; }
    await feedGate;
    await route.fulfill({ response: res, json: d }).catch(() => {});
  });
  const sentFrom: any[] = [];
  let answer: 'refuse' | 'pass' = 'refuse';
  let release = () => {};
  const gate = () => new Promise<void>((r) => { release = r; });
  let approveGate = gate();
  await page.route(/\/api\/crm\/touches\/[^/]+\/approve$/, async (route) => {
    sentFrom.push(route.request().postDataJSON());
    await approveGate;
    if (answer === 'refuse') return route.fulfill({ status: 409, json: { error: 'the person opted out', code: 'opted_out' } });
    // This server has no Google account to check the pick against.
    return route.continue({ postData: '{}' });
  });

  // Page errors and the approve answers, named in a failure.
  const seen: string[] = [];
  // A page error is a failure on its own: a refusal once threw here (string.repeat).
  page.on('pageerror', (e) => seen.push('pageerror: ' + e.message));
  page.on('console', (m) => { if (m.type() === 'error') seen.push('console: ' + m.text()); });
  page.on('response', (r) => { if (/\/approve$/.test(r.url())) seen.push(`approve answered ${r.status()}`); });
  try {
    await page.waitForFunction("typeof _obEnter === 'function'");
    await page.evaluate("switchView('outbound')");
    const row = (i: number) => page.locator(`#ob-list .ob-row[data-ref="${refs[i]}"]`);
    const detail = page.locator('#ob-detail');
    const approve = detail.locator('.ob-approve');
    const needs = page.locator('#ob-views .ob-view[data-v="needs"] .ob-count, .ob-view[data-v="needs"] .ob-count').first();
    const toast = (t: RegExp) => page.locator('#toast, .toast').filter({ hasText: t }).first();
    await expect(row(0)).toBeVisible({ timeout: 15_000 });
    await row(0).click();

    // From is on the card, and an address nobody picked is not guessed.
    const from = detail.locator('select.ob-from');
    await expect(from).toBeVisible();
    await expect(from.locator('option')).toHaveText(['Choose an address', ...accounts]);
    await expect(approve).toBeDisabled();
    if (page.viewportSize()!.width <= 600) {
      expect((await from.boundingBox())!.height, 'touch target').toBeGreaterThanOrEqual(44);
      expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 1), 'nothing overflows sideways').toBe(true);
    }
    await from.selectOption('me@example.com');
    await expect(approve).toBeEnabled();
    await page.screenshot({ path: info.outputPath('outbound-from.png') });

    // Approve while the server has not answered: it says so and waits.
    const before = Number(await needs.textContent());
    await approve.click();
    await expect(approve).toHaveText(/Approving/);
    expect(sentFrom).toEqual([{ from: 'me@example.com' }]);

    // Refused: still there, open, the pick kept, with the reason.
    release();
    await expect(toast(/Not approved: the person opted out/), seen.join('\n')).toBeVisible();
    await expect(row(0)).toHaveCount(1);   // in the list; on a phone the open message covers it
    await expect(needs).toHaveText(String(before));
    await expect(detail.locator('.ob-body')).toContainText(`note 1 ${run}`);
    await expect(from).toHaveValue('me@example.com');

    // Accepted, while the feed that follows is still in flight: a reload does
    // not bring it back, and the outcome names both ends.
    answer = 'pass';
    approveGate = Promise.resolve();
    let openFeed = () => {};
    feedGate = new Promise<void>((r) => { openFeed = r; });
    await page.waitForTimeout(800); // the settle after the last decision
    await expect(approve).toBeEnabled();
    await approve.click();
    await expect(toast(/Approved\. Sending to .* from me@example\.com\./)).toBeVisible();
    await expect(row(0)).toHaveCount(0);
    openFeed();
    await expect.poll(async () => {
      const all = await (await request.get(`/api/crm/touches?contact_id=${encodeURIComponent(contacts[0])}`, { headers: auth })).json();
      const rows = Array.isArray(all) ? all : (all.touches || all.items || []);
      return rows.find((r: any) => r.id === tids[0])?.status;
    }, { timeout: 10_000 }).toBe('approved');
    await page.evaluate('_obLoad()');
    await expect(row(0)).toHaveCount(0);
    await expect(needs).toHaveText(String(before - 1));
    // The other one is untouched, and its address was not picked for it.
    expect(await page.evaluate(`(_obItem(${JSON.stringify(refs[1])}) || {}).state`)).toBe('needs');
    expect(await page.evaluate(`_obFrom(_obItem(${JSON.stringify(refs[1])}))`)).toBe('');
    expect(seen.filter((x) => x.startsWith('pageerror')), 'no page errors').toEqual([]);
  } finally {
    release();
    await cleanup('remove the routes', () => page.unrouteAll({ behavior: 'ignoreErrors' }), info);
    for (const t of tids) await cleanup('skip the touch', () => request.patch(`/api/crm/touches/${t}`, { headers: auth, data: { status: 'skipped', result: 'e2e fixture' } }), info);
    await cleanup('clear the worker queue', async () => {
      const q = await (await request.get(`/api/sessions/${worker}/steer`, { headers: auth })).json().catch(() => []);
      for (const m of Array.isArray(q) ? q : []) await request.delete(`/api/sessions/${worker}/steer/${m.id}`, { headers: auth }).catch(() => {});
    }, info);
    for (const c of contacts) await cleanup('delete the fixture contact', () => request.delete(`/api/crm/contacts/${c}`, { headers: auth }), info);
    await cleanup('delete the fixture worker', () => request.post(`/api/sessions/${encodeURIComponent(worker)}/delete`,
      { headers: { ...auth, 'X-Amux-UI-Token': uiToken }, data: {} }), info);
  }
});
