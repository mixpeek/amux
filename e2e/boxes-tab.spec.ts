// Owner, 2026-12-08: amux box needs "a global tab that has groups and workers scoped using
// existing primitives ... a way to clearly monitor and interact, and then maybe even a way to
// SSH and verify this all". Box records seeded into this project's AMUX_HOME (the shape
// scripts/amux-box.py writes) must show under their owner's group with time left, cost so
// far, the connect command and the actions; ended boxes and receipts must read as ended; the
// actions must be the owner's alone.
import { test, expect } from './fixtures';
import fs from 'fs';
import path from 'path';

type Page = import('@playwright/test').Page;

function seed(home: string, lane: string) {
  const now = Math.floor(Date.now() / 1000);
  const group = `${lane}-grp`;
  fs.mkdirSync(path.join(home, 'sessions'), { recursive: true });
  fs.writeFileSync(path.join(home, 'sessions', `${lane}.env`), `CC_TAGS=${group}\n`);
  const dir = path.join(home, 'boxes');
  fs.mkdirSync(dir, { recursive: true });
  const live = `box-${lane}-aaaaaa`, ended = `box-${lane}-bbbbbb`;
  fs.writeFileSync(path.join(dir, `${live}.json`), JSON.stringify({
    id: live, owner: lane, goal: 'run the bench', state: 'running', machine: 'n2-standard-8', spot: true, zone: 'us-east1-b',
    created: now - 7200, expires: now + 5400, transport: 'iap', check: 'test -f done', quote: { measured: true, usd_hour: 0.5 },
    last_seen: { at: now - 60, status: 'RUNNING' },
  }));
  const receipt = { id: ended, owner: lane, goal: 'old bench', why: 'goal_met', machine: 'e2-standard-2', spot: true, hours: 1.5, usd: 0.12,
    started: now - 9000, ended: now - 3600, cleanup_errors: [] };
  fs.writeFileSync(path.join(dir, `${ended}.json`), JSON.stringify({
    id: ended, owner: lane, goal: 'old bench', state: 'deleted', machine: 'e2-standard-2', spot: true, zone: 'us-east1-b',
    created: now - 9000, expires: now - 1800, quote: { measured: true, usd_hour: 0.08 }, receipt,
  }));
  fs.appendFileSync(path.join(dir, 'receipts.jsonl'), JSON.stringify(receipt) + '\n');
  return { group, live, ended, files: [path.join(dir, `${live}.json`), path.join(dir, `${ended}.json`), path.join(home, 'sessions', `${lane}.env`)] };
}

async function boot(page: Page) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._boxEnter === 'function', { timeout: 20000 });
}
async function openTab(page: Page) {
  const tab = page.locator('#tab-boxes');
  await tab.scrollIntoViewIfNeeded();
  await tab.click();
  await expect(page.locator('#boxes-view')).toBeVisible();
}
const call = (page: Page, method: string, p: string, body?: any, worker?: string) =>
  page.evaluate(async ([m, url, b, w]) => {
    const headers: Record<string, string> = { 'Content-Type': 'application/json' };
    if (w) headers['X-Amux-Session'] = w as string;
    const tok = (window as any)._AMUX_AUTH_TOKEN;
    if (tok && !w) headers.Authorization = 'Bearer ' + tok;
    const r = await fetch(url as string, { method: m as string, headers, body: b ? JSON.stringify(b) : undefined });
    let j: any = null; try { j = await r.json(); } catch (_) {}
    return { status: r.status, body: j };
  }, [method, p, body, worker] as const);

test('boxes show under their owner\'s group with time, cost and actions, and only the owner acts', async ({ page }, info) => {
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  const lane = `pw-box-${info.project.name}-${Math.random().toString(36).slice(2, 7)}`.replace(/[^a-z0-9-]/gi, '-').toLowerCase();
  const s = seed(home, lane);
  try {
    await boot(page);
    await openTab(page);
    const body = page.locator('#boxes-body');
    const card = body.locator(`.box-card[data-box="${s.live}"]`);
    await expect(card).toBeVisible({ timeout: 15000 });
    // Grouped by the owner's group, with what a person needs to judge it.
    await expect(body.locator('section', { has: page.locator(`.box-card[data-box="${s.live}"]`) }).locator('h3')).toContainText(s.group);
    await expect(card).toContainText('run the bench');
    await expect(card).toContainText(/1 h (2[89]|30) min left/);
    await expect(card).toContainText('$1.00 so far');
    await page.screenshot({ path: info.outputPath('boxes-tab.png'), fullPage: false });
    await expect(card).toContainText('IAP tunnel');
    await expect(card).toContainText('RUNNING');
    await expect(card.locator('code')).toHaveText(`amux box ssh ${s.live}`);
    for (const name of ['Verify', 'Run command', 'Stop']) await expect(card.getByRole('button', { name })).toBeVisible();
    // An ended box has no actions, and its receipt is listed.
    const old = body.locator(`.box-card[data-box="${s.ended}"]`);
    await expect(old).toHaveClass(/ended/);
    await expect(old.getByRole('button', { name: 'Stop' })).toHaveCount(0);
    await expect(old).toContainText('Ended (goal_met) after 1.5 h, $0.12');
    await expect(body.locator('.pol-rec', { hasText: s.ended })).toContainText('$0.12');
    // Stop asks first; cancelling sends nothing.
    let posted = 0;
    page.on('request', r => { if (r.method() === 'POST' && r.url().includes('/api/boxes/')) posted++; });
    await card.getByRole('button', { name: 'Stop' }).click();
    await expect(page.locator('#modal-backdrop.open')).toBeVisible();
    await page.locator('#modal-backdrop.open').getByRole('button', { name: 'Cancel' }).click();
    expect(posted, 'a cancelled Stop sends nothing').toBe(0);
    // A re-render (the 15 s poll's path) keeps the card.
    await page.evaluate(() => (window as any)._boxLoad());
    await expect(card).toContainText('$1.00 so far');

    // Scoping uses the worker's own groups: a group or worker filter narrows; another one empties.
    const byGroup = await call(page, 'GET', `/api/boxes?group=${s.group}`);
    expect(byGroup.status).toBe(200);
    expect(byGroup.body.measured).toBe(true);
    expect(byGroup.body.boxes.map((b: any) => b.id).sort()).toEqual([s.live, s.ended].sort());
    expect((await call(page, 'GET', `/api/boxes?worker=${lane}`)).body.boxes).toHaveLength(2);
    expect((await call(page, 'GET', `/api/boxes?group=${s.group}-none`)).body.boxes).toHaveLength(0);

    // Every action is the owner's. A worker is refused before anything runs.
    for (const [m, p, b] of [['POST', `/api/boxes/${s.live}/verify`], ['POST', `/api/boxes/${s.live}/down`],
      ['POST', `/api/boxes/${s.live}/exec`, { command: 'id' }], ['POST', '/api/boxes', { owner: lane, goal: 'x' }]] as const) {
      const r = await call(page, m, p, b, lane);
      expect(r.status, `${p} as a worker`).toBe(403);
    }
    // The owner gets a reason for each bad request rather than a run.
    expect((await call(page, 'POST', `/api/boxes/box-${lane}-zzzzzz/verify`)).status).toBe(404);
    expect((await call(page, 'POST', '/api/boxes/..%2Fetc/verify')).status).toBeGreaterThanOrEqual(400);
    expect((await call(page, 'POST', `/api/boxes/${s.live}/exec`, { command: '' })).status).toBe(400);
    const noProject = await call(page, 'POST', '/api/boxes', { owner: lane, goal: 'bench' });
    expect(noProject.status).toBe(409);
    expect(noProject.body.error).toContain('AMUX_BOX_PROJECT');
    expect((await call(page, 'POST', '/api/boxes', { owner: 'no-such-worker', goal: 'bench' })).status).toBe(400);
  } finally {
    for (const f of s.files) fs.rmSync(f, { force: true });
  }
});

test('on a phone the Boxes tab keeps one row of controls and the cards fit', async ({ page }, info) => {
  test.skip(info.project.name === 'desktop', 'phone layout');
  const home = String(info.project.metadata?.home || '');
  const lane = `pw-boxm-${info.project.name}-${Math.random().toString(36).slice(2, 7)}`.replace(/[^a-z0-9-]/gi, '-').toLowerCase();
  const s = seed(home, lane);
  try {
    await boot(page);
    await openTab(page);
    const card = page.locator(`.box-card[data-box="${s.live}"]`);
    await expect(card).toBeVisible({ timeout: 15000 });
    await page.screenshot({ path: info.outputPath('boxes-tab-phone.png') });
    const bar = await page.locator('#boxes-view .pol-bar').boundingBox();
    expect(bar!.height, 'one row of controls (44 px targets plus padding, under two rows)').toBeLessThanOrEqual(64);
    for (const sel of ['#box-group', '#box-worker', '#boxes-view .pol-bar .btn.primary']) {
      const b = await page.locator(sel).boundingBox();
      expect(b!.y + b!.height / 2, `${sel} sits in the one bar`).toBeLessThan(bar!.y + bar!.height);
      expect(b!.x + b!.width, `${sel} is on screen without scrolling the bar`).toBeLessThanOrEqual(page.viewportSize()!.width);
    }
    const overflow = await page.evaluate(() => {
      const v = document.getElementById('boxes-body')!;
      return v.scrollWidth - v.clientWidth;
    });
    expect(overflow, 'no sideways scroll in the list').toBeLessThanOrEqual(1);
    const stop = await card.getByRole('button', { name: 'Stop' }).boundingBox();
    expect(stop!.height, '44 px touch target').toBeGreaterThanOrEqual(44);
  } finally {
    for (const f of s.files) fs.rmSync(f, { force: true });
  }
});
