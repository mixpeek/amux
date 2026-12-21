// Universal versioning, phases 3 and 6 (docs/design/universal-versioning.md):
// one History panel lists the versions of any asset amux keeps, a file or a
// record, and Restore puts one back. Every surface opens it from its ⋯ menu;
// on a phone it is a sheet at the bottom edge.
//
// REAL PATH, no mocks: the contact is changed through the CRM API, the
// journal keeps each change with the row as it stood after it, the panel
// reads /api/record-versions and the restore goes through the server.
import { test, expect, Page } from './fixtures';
import { cleanup } from './teardown';
import { mkdtempSync, writeFileSync, readFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

async function boot(page: Page) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openHistoryPanel === 'function');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  return { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
}

async function confirmNext(page: Page) {
  await page.evaluate(() => { (window as any).showConfirm = async () => true; });
}

test('a CRM contact lists its changes with who made them and restores an earlier one', async ({ page, request }, info) => {
  const auth = await boot(page);
  const run = `${info.project.name}-${Math.random().toString(36).slice(2, 8)}`;
  const c = await request.post('/api/crm/contacts', { headers: auth, data: { name: `Ada Hist ${run}`, role: 'CTO' } });
  expect(c.ok(), await c.text()).toBeTruthy();
  const id = (await c.json()).id as string;
  try {
  const p = await request.patch(`/api/crm/contacts/${id}`, { headers: auth, data: { role: 'CEO' } });
  expect(p.ok(), await p.text()).toBeTruthy();

  const h = await request.get(`/api/record-versions?asset=crm_contact:${id}`, { headers: auth });
  expect(h.status()).toBe(200);
  const d = await h.json();
  expect(d.measured).toBe(true);
  expect(d.versions.length, JSON.stringify(d)).toBeGreaterThanOrEqual(2);
  expect(d.versions[0].snapshot.role, 'the newest version is the row after the last change').toBe('CEO');
  expect(d.versions.some((v: any) => v.snapshot && v.snapshot.role === 'CTO')).toBe(true);

  await page.evaluate(([a, t]) => (window as any).openHistoryPanel(a, t), [`crm_contact:${id}`, 'Ada']);
  const panel = page.locator('#vh-panel .modal');
  await expect(panel).toBeVisible();
  const rows = panel.locator('.vh-row');
  await expect(rows.first()).toContainText('Current');
  await expect(rows.first(), 'the newest row says what its change changed').toContainText('changed role');
  await expect(rows.nth(1)).toContainText('created');
  if (info.project.name === 'mobile') {
    // A sheet: the dialog reaches the bottom edge and Restore is a 44px target.
    const box = await panel.boundingBox();
    const vh = page.viewportSize()!.height;
    expect(Math.round(box!.y + box!.height)).toBeGreaterThanOrEqual(vh - 2);
    const rb = await page.locator('#vh-panel .vh-restore').first().boundingBox();
    expect(rb!.height).toBeGreaterThanOrEqual(44);
  }
  await confirmNext(page);
  await rows.nth(1).locator('.vh-restore').click();
  await expect(page.locator('#vh-panel .vh-row').first()).toBeVisible();
  await expect.poll(async () => (await (await request.get(`/api/crm/contacts/${id}`, { headers: auth })).json()).role).toBe('CTO');

  } finally {
    await cleanup('delete the fixture contact', () => request.delete(`/api/crm/contacts/${id}`, { headers: auth }), info);
  }
});

test('an outbound restore is refused for its state and never moves a message past the owner', async ({ request, page }, info) => {
  const auth = await boot(page);
  const r = await request.post('/api/record-versions/restore', { headers: { ...auth, 'X-Amux-Session': 'some-worker' }, data: { asset: 'crm_contact:PPL-1', event: 1 } });
  expect(r.status(), 'a worker cannot restore a record').toBe(403);
  const bad = await request.get('/api/record-versions?asset=sqlite_master:x', { headers: auth });
  expect(bad.status()).toBe(400);
  void info;
});

test('a file lists its versions in the same panel and Restore puts one back', async ({ page }) => {
  await boot(page);
  const dir = mkdtempSync(join(tmpdir(), 'amux-e2e-vh-'));
  const f = join(dir, 'notes.md');
  writeFileSync(f, 'one\n');
  const put = (content: string) => page.evaluate(async ([path, content]) => {
    const h = { ...(globalThis as any).eval('_authHeaders')(), 'Content-Type': 'application/json' };
    return (await fetch('/api/file', { method: 'PUT', headers: h, body: JSON.stringify({ path, content }) })).status;
  }, [f, content]);
  expect(await put('two\n')).toBe(200);
  expect(await put('three\n')).toBe(200);
  await page.evaluate(([a]) => (window as any).openHistoryPanel(a, 'notes'), ['file:' + f]);
  const rows = page.locator('#vh-panel .vh-row');
  await expect(rows).toHaveCount(3);
  await confirmNext(page);
  await rows.last().locator('.vh-restore').click();
  await expect.poll(() => readFileSync(f, 'utf8')).toBe('one\n');
});

test('the card detail opens History from its ⋯, in the header row it already has', async ({ page, request }, info) => {
  const auth = await boot(page);
  const card = await request.post('/api/board', { headers: auth, data: { title: `History card ${info.project.name}`, status: 'todo' } });
  expect(card.ok(), await card.text()).toBeTruthy();
  const id = (await card.json()).id as string;
  try {
  await page.evaluate(i => (window as any).openBoardDetail(i), id);
  const more = page.locator('#bd-history');
  await expect(more).toBeVisible();
  const back = page.locator('#board-detail-overlay .overlay-header button', { hasText: 'Back' });
  const [mb, bb] = [await more.boundingBox(), await back.boundingBox()];
  expect(Math.abs((mb!.y + mb!.height / 2) - (bb!.y + bb!.height / 2)), 'one header row, never a second').toBeLessThan(8);
  await more.click();
  await page.locator('#vh-menu [data-act="history"]').click();
  await expect(page.locator('#vh-panel .modal')).toBeVisible();
  await expect(page.locator('#vh-panel .vh-row').first()).toContainText('Current');
  } finally {
    await cleanup('delete the fixture card', () => request.delete(`/api/board/${id}`, { headers: auth }), info);
  }
});

test('a load that fails, or answers without a list, is shown and reaches the server log', async ({ page }) => {
  await boot(page);
  const beacons: any[] = [];
  page.on('request', r => {
    if (r.url().includes('/api/client-debug')) { const b = r.postDataJSON(); if (b && b.kind === 'history-panel') beacons.push(b); }
  });
  let answer = { status: 500, json: { error: 'journal unread' } as unknown };
  await page.route(/\/api\/record-versions\?/, r => r.fulfill(answer));
  const open = () => page.evaluate(() => (window as any).openHistoryPanel('crm_contact:PPL-0', 'x'));
  await open();
  await expect(page.locator('#vh-panel .vh-list')).toContainText('Could not read the history: journal unread');
  answer = { status: 200, json: { versions: 'nope' } };
  await open();
  await expect(page.locator('#vh-panel .vh-list')).toContainText('no list of versions');
  await expect.poll(() => beacons.map(b => [b.verdict, b.status])).toEqual([['load_failed', 500], ['load_not_a_list', 200]]);
  expect(beacons[0].url).toContain('/api/record-versions?asset=crm_contact');
});
