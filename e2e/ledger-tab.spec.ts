// Owner, 2026-12-25: a global tab where an executive can see, for anything that
// happened, who did it, on whose authority, based on what, and what it produced.
// These drive the real server: work is done through its API, and the tab must
// tell that work back.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

type Page = import('@playwright/test').Page;

async function boot(page: Page) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._ldGo === 'function', { timeout: 20000 });
}
const call = (page: Page, method: string, path: string, body?: any) =>
  page.evaluate(async ([m, p, b]) => {
    const r = await fetch(p as string, { method: m as string, headers: { 'Content-Type': 'application/json' }, body: b ? JSON.stringify(b) : undefined });
    let j: any = null; try { j = await r.json(); } catch (_) {}
    return { status: r.status, j };
  }, [method, path, body] as const);
async function openTab(page: Page) {
  const tab = page.locator('#tab-ledger');
  await tab.scrollIntoViewIfNeeded();
  await tab.click();
  await expect(page.locator('#ledger-view')).toBeVisible();
}
// A place joins the history a third of a second after it opens (_navSoon), and
// quicker moves count as one. Back returns only to a place that got there.
const kept = (page: Page, layer: RegExp) =>
  expect.poll(() => page.evaluate(() => (window as any).eval('_nav.list[_nav.pos].sub'))).toMatch(layer);

test('a finished task can be followed from the Ledger tab to the proof of one step, and back', async ({ page }, info) => {
  test.setTimeout(90_000); // several screens in one journey
  await boot(page);
  const w = `e2e-ledger-${info.project.name}-${Date.now()}`;
  const title = `Write the launch note ${w}`;
  expect((await call(page, 'POST', '/api/sessions', { name: w, dir: '/tmp' })).status).toBe(201);
  let id = '';
  try {
    const made = await call(page, 'POST', '/api/board', { title, status: 'todo', session: w });
    id = made.j.id;
    await call(page, 'PATCH', `/api/board/${id}`, { status: 'doing' });
    const done = await call(page, 'PATCH', `/api/board/${id}`, { status: 'done', evidence: 'https://example.test/launch-note', gate_ack: true });
    expect(done.status, JSON.stringify(done.j)).toBeLessThan(300);

    await openTab(page);
    await page.locator('#ledger-bar [data-page="outcomes"]').click();
    const row = page.locator('#ledger-body .ld-row', { hasText: title });
    await expect(row).toBeVisible({ timeout: 15000 });
    await row.click();
    await expect(page.locator('#ledger-body h2')).toContainText(title);
    await kept(page, /^o:/);
    // It opens as a graph that ends at the outcome.
    await expect.poll(() => page.evaluate(() => (window as any).eval('_lg.rows.map(n => n.kind)'))).toContain('outcome');
    // Pressing the drawn node, not calling its function, opens it in the panel.
    // Measured again on each try: the header above it can still be filling in.
    await expect(async () => {
      await page.evaluate(() => (window as any).eval('_lgCenter(_lg.rows.find(x => x.event).key)'));
      await page.waitForTimeout(200);
      const box = (await page.locator('#lg-canvas').boundingBox())!;
      await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
      await expect(page.locator('#lg-side')).toContainText('Unchanged since it was written', { timeout: 5000 });
    }).toPass({ timeout: 25000 });
    // A long panel scrolls beside the graph. It used to stretch the graph past the
    // screen, so on real stories the nodes were drawn below the fold.
    if ((page.viewportSize()?.width || 0) > 900) {
      const low = await page.evaluate(() => {
        document.querySelector('.lg-info')!.insertAdjacentHTML('beforeend', '<div style="height:3000px"></div>');
        return document.getElementById('lg-canvas')!.getBoundingClientRect().bottom - innerHeight;
      });
      expect(low).toBeLessThanOrEqual(1);
    }
    await page.getByRole('button', { name: 'List', exact: true }).click();
    await expect(page.locator('.ld-steps')).toContainText('created a task');
    // Nothing asked for this through a message, so the story says that is missing.
    await expect(page.locator('#ledger-body')).toContainText('does not show what asked for this');
    // A step opens to its authority and the seal on its record.
    await page.locator('.ld-steps .ld-row[onclick]').first().click();
    const open = page.locator('.ld-open').first();
    await expect(open).toContainText('Allowed by');
    await expect(open).toContainText('Unchanged since it was written');
    await open.getByRole('button', { name: 'Open this action' }).click();
    await expect(page.locator('#ledger-body')).toContainText('Came from');
    // Each layer has an address, and Back walks up through them.
    await kept(page, /^e:/);
    expect(decodeURIComponent(page.url())).toContain('at=e:');
    await page.goBack();
    await expect(page.locator('.ld-steps')).toBeVisible();
  } finally {
    await cleanup('ledger task', async () => { if (id) await call(page, 'DELETE', `/api/board/${id}`); }, info);
    await cleanup('ledger worker', () => call(page, 'DELETE', `/api/sessions/${w}`), info);
  }
});

test('the first screen counts the work, and says who was looking', async ({ page }) => {
  await boot(page);
  await call(page, 'POST', '/api/prefs', { key: 'e2e_ledger', value: '1' });
  await openTab(page);
  // Test servers run no background jobs, so nothing is counted, and the tab must
  // say why instead of showing zeros.
  await expect(page.locator('#ledger-body')).toContainText('Counting is switched off', { timeout: 15000 });
  // The same answer once counted. The counting itself is tested in ledger_view_tests.rs.
  await page.route('**/api/ledger/overview*', async route => {
    const r = await route.fetch();
    await route.fulfill({ response: r, json: { ...(await r.json()), measured: true, why_unmeasured: null } });
  });
  await page.reload();
  await page.waitForFunction(() => typeof (window as any)._ldGo === 'function');
  await page.evaluate(() => { (window as any).switchView('ledger'); (window as any)._ldGo(''); });
  await expect(page.locator('.ld-tile')).toHaveCount(5);
  await expect(page.locator('#ledger-body')).toContainText('Waiting for a person');
  await page.locator('#ledger-bar [data-page="actions"]').click();
  // The kinds of action are the server's list, with its words.
  await expect(page.locator('#ld-cat option', { hasText: 'Approvals and decisions' })).toHaveCount(1, { timeout: 15000 });
  // Specs running beside this one fill the first page, so it is searched for.
  await page.locator('#ld-q').fill('looked at the ledger');
  await expect(page.locator('#ledger-body .ld-row', { hasText: 'looked at the ledger' }).first()).toBeVisible({ timeout: 15000 });
});

test('the audit package downloads', async ({ page }) => {
  await boot(page);
  await openTab(page);
  const got = page.waitForEvent('download');
  await page.locator('#ld-package').click();
  expect((await got).suggestedFilename()).toMatch(/^amux-audit-.*\.zip$/);
});

test('on a phone the controls are one row and nothing runs off the side', async ({ page }) => {
  await boot(page);
  await page.setViewportSize({ width: 375, height: 740 });
  await page.evaluate(() => (window as any).switchView('ledger'));
  await page.evaluate(() => (window as any)._ldGo('actions'));
  await expect(page.locator('#ledger-body .ld-row').first()).toBeVisible({ timeout: 15000 });
  const m = await page.evaluate(() => {
    const bar = document.getElementById('ledger-bar')!, body = document.getElementById('ledger-body')!;
    const tops = new Set([...bar.children].map(e => Math.round(e.getBoundingClientRect().top + e.getBoundingClientRect().height / 2)));
    return { rows: tops.size, bar: bar.getBoundingClientRect().height, body: body.getBoundingClientRect().height, over: body.scrollWidth - body.clientWidth, win: innerHeight };
  });
  expect(m.rows).toBe(1);
  expect(m.bar).toBeLessThan(70);
  expect(m.over).toBeLessThanOrEqual(0);
  expect(m.body).toBeGreaterThan(m.win / 2);
});
