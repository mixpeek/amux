// Universal versioning, phase 1 (docs/design/universal-versioning.md): a save,
// an upload, a delete or a restore made through amux keeps the content it
// replaced, and the file viewer's History lists those versions and restores one.
// Before this, a file outside git said "Saving does not keep earlier versions",
// and /api/fs/delete removed a file for good.
import { test, expect, Page, allowUnusedRoute } from './fixtures';
import { mkdtempSync, writeFileSync, readFileSync, existsSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { mdxView } from './mdx-view';

const W = 'versions-w';

async function boot(page: Page) {
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: [{ name: W, running: true, status: 'idle', dir: '/tmp' }] }));
  allowUnusedRoute(page, /\/api\/sessions(?:\?.*)?$/);
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.removeItem('amux_mdx_mode'); });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openFilePreview === 'function');
}

async function open(page: Page, f: string) {
  await boot(page);
  await page.evaluate(p => (window as any).openFilePreview(p), f);
  await expect(page.locator('#mdx')).toBeVisible();
}

// An API call from the page, with its auth, as a named worker would make it.
async function api(page: Page, method: string, path: string, body?: unknown, worker?: string) {
  return page.evaluate(async ({ method, path, body, worker }) => {
    const h: Record<string, string> = { ...(globalThis as any).eval('_authHeaders')(), 'Content-Type': 'application/json' };
    if (worker) h['X-Amux-Session'] = worker;
    const r = await fetch(path, { method, headers: h, body: body === undefined ? undefined : JSON.stringify(body) });
    const text = await r.text();
    let json: any = null;
    try { json = JSON.parse(text); } catch {}
    return { status: r.status, json, text };
  }, { method, path, body, worker });
}

const versionsOf = (page: Page, f: string) => api(page, 'GET', '/api/versions?path=' + encodeURIComponent(f));

test('saves keep each version with its author; History lists them and Restore puts one back', async ({ page }) => {
  const dir = mkdtempSync(join(tmpdir(), 'amux-e2e-versions-'));
  const f = join(dir, 'plan.md');
  writeFileSync(f, '# Plan\n\n- first\n');
  // The page is loaded first (for its auth), the file opened after the saves
  // so the editor holds the newest text.
  await boot(page);

  // Two saves from the dashboard. The bytes found on disk before amux's first
  // save are kept too, attributed to nobody. (A worker's own header is not
  // sent: the e2e server does not accept a made-up worker identity.)
  expect((await api(page, 'PUT', '/api/file', { path: f, content: '# Plan\n\n- first\n- second\n' })).status).toBe(200);
  const saved = await api(page, 'PUT', '/api/file', { path: f, content: '# Plan\n\n- first\n- second\n- third\n' });
  expect(saved.status).toBe(200);
  expect(saved.json.version_seq, 'the save reply names the version it made').toBe(3);

  const v = await versionsOf(page, f);
  expect(v.status).toBe(200);
  expect(v.json.measured).toBe(true);
  expect(v.json.versions.map((x: any) => [x.seq, x.source])).toEqual([
    [3, 'viewer'],
    [2, 'viewer'],
    [1, 'pre_image'],
  ]);
  const saver = v.json.versions[0].actor;
  expect(saver, 'a save names who made it').toBeTruthy();
  expect(saver).not.toBe('unattributed');
  expect(v.json.versions[2].actor).toBe('unattributed');

  // History shows the kept versions above the (absent) git history.
  await page.evaluate(p => (window as any).openFilePreview(p), f);
  await expect(page.locator('#mdx')).toBeVisible();
  await expect(page.locator('#file-edit-ta')).toHaveValue('# Plan\n\n- first\n- second\n- third\n');
  await mdxView(page, 'history');
  const kept = page.locator('#mdx-alt .mdx-kept');
  await expect(kept).toHaveCount(3);
  await expect(page.locator('#mdx-alt .mdx-hist-head').first()).toContainText('3 versions kept by amux');
  await expect(kept.nth(0)).toContainText(saver);
  await expect(kept.nth(2)).toContainText('unattributed');
  await expect(page.locator('#mdx-alt .mdx-empty')).toContainText('not in a git repository');
  await page.screenshot({ path: test.info().outputPath('file-versions-list.png') });

  // Diff against the oldest names it and shows what changed since.
  await kept.nth(2).locator('[data-act="diff"]').click();
  await expect(page.locator('.mdx-diff-ends')).toContainText('v1 kept by amux');
  await expect(page.locator('.mdx-row-add')).toHaveCount(2);

  // Restore asks, then puts v1 in the editor, which saves like any edit and
  // becomes a new version (history is never rewritten).
  await mdxView(page, 'history');
  await page.locator('#mdx-alt .mdx-kept').nth(2).locator('[data-act="restore"]').click();
  await page.locator('#modal-btns button', { hasText: 'Restore' }).click();
  await expect(page.locator('#file-edit-ta')).toHaveValue('# Plan\n\n- first\n');
  await expect.poll(() => readFileSync(f, 'utf8'), { timeout: 10000 }).toBe('# Plan\n\n- first\n');
  await expect.poll(async () => (await versionsOf(page, f)).json.versions.length, { timeout: 10000 }).toBe(4);
  await page.screenshot({ path: test.info().outputPath('file-versions-history.png') });
});

test('a deleted file can be restored from the version kept at delete', async ({ page }) => {
  const dir = mkdtempSync(join(tmpdir(), 'amux-e2e-versions-del-'));
  const f = join(dir, 'report.md');
  writeFileSync(f, 'the only copy\n');
  await open(page, f);

  const del = await api(page, 'DELETE', '/api/fs/delete', { path: f });
  expect(del.status).toBe(200);
  expect(del.json.versions_kept).toBe(1);
  expect(existsSync(f)).toBe(false);

  const v = await versionsOf(page, f);
  const [gone, last] = v.json.versions;
  expect(gone).toMatchObject({ source: 'delete', deleted: true });
  expect(last).toMatchObject({ source: 'pre_image', stored: true });

  const body = await api(page, 'GET', '/api/versions/content?path=' + encodeURIComponent(f) + '&id=' + last.id);
  expect(body.text).toBe('the only copy\n');

  const r = await api(page, 'POST', '/api/versions/restore', { path: f, id: last.id });
  expect(r.status, JSON.stringify(r.json)).toBe(200);
  expect(readFileSync(f, 'utf8')).toBe('the only copy\n');
  const after = (await versionsOf(page, f)).json.versions[0];
  expect(after).toMatchObject({ source: 'restore', actor: gone.actor, parent_id: last.id });
});

test('a version id cannot be read through another file', async ({ page }) => {
  const dir = mkdtempSync(join(tmpdir(), 'amux-e2e-versions-iso-'));
  const a = join(dir, 'a.md'), b = join(dir, 'b.md');
  writeFileSync(a, 'secret a\n');
  writeFileSync(b, 'b\n');
  await open(page, b);
  await api(page, 'PUT', '/api/file', { path: a, content: 'secret a, edited\n' });
  const id = (await versionsOf(page, a)).json.versions[0].id;
  const r = await api(page, 'GET', '/api/versions/content?path=' + encodeURIComponent(b) + '&id=' + id);
  expect(r.status).toBe(404);
});

test('a kept version can be pinned with a name and unpinned, from the row it is listed in', async ({ page }) => {
  const dir = mkdtempSync(join(tmpdir(), 'amux-e2e-versions-pin-'));
  const f = join(dir, 'plan.md');
  writeFileSync(f, '# Plan\n\n- first\n');
  await boot(page);
  await api(page, 'PUT', '/api/file', { path: f, content: '# Plan\n\n- first\n- second\n' });
  await api(page, 'PUT', '/api/file', { path: f, content: '# Plan\n\n- first\n- second\n- third\n' });
  await page.evaluate(p => (window as any).openFilePreview(p), f);
  await expect(page.locator('#file-edit-ta')).toHaveValue('# Plan\n\n- first\n- second\n- third\n');
  await mdxView(page, 'history');
  const oldest = page.locator('#mdx-alt .mdx-kept').nth(2);
  const pin = oldest.locator('[data-act="pin"]');
  await expect(pin).toHaveText('Pin');
  // The control sits in the version's own row: no new row of controls.
  const [row, btn] = await Promise.all([oldest.boundingBox(), pin.boundingBox()]);
  expect(btn!.y).toBeGreaterThanOrEqual(row!.y);
  expect(btn!.y + btn!.height).toBeLessThanOrEqual(row!.y + row!.height + 1);
  expect(btn!.height).toBeGreaterThanOrEqual(28);

  await pin.click();
  await page.locator('#modal-prompt-input').fill('as found');
  await page.locator('#modal-btns button', { hasText: 'OK' }).click();
  await expect(page.locator('#mdx-alt .mdx-kept').nth(2).locator('[data-act="pin"]')).toHaveText('Pinned');
  await expect(page.locator('#mdx-alt .mdx-kept').nth(2)).toContainText('pinned “as found”');
  const v = (await versionsOf(page, f)).json.versions[2];
  expect(v).toMatchObject({ pinned: true, label: 'as found', seq: 1 });
  await page.screenshot({ path: test.info().outputPath('file-versions-pinned.png') });

  await page.locator('#mdx-alt .mdx-kept').nth(2).locator('[data-act="pin"]').click();
  await expect(page.locator('#mdx-alt .mdx-kept').nth(2).locator('[data-act="pin"]')).toHaveText('Pin');
  expect((await versionsOf(page, f)).json.versions[2]).toMatchObject({ pinned: false, label: '' });

  // An id is pinned only through the file it belongs to.
  const other = join(dir, 'other.md');
  writeFileSync(other, 'x\n');
  const wrong = await api(page, 'POST', '/api/versions/pin', { path: other, id: v.id, pinned: true });
  expect(wrong.status).toBe(404);
});
