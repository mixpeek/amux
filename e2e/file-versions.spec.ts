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

async function open(page: Page, f: string) {
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: [{ name: W, running: true, status: 'idle', dir: '/tmp' }] }));
  allowUnusedRoute(page, /\/api\/sessions(?:\?.*)?$/);
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.removeItem('amux_mdx_mode'); });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openFilePreview === 'function');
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
  await open(page, f);

  // Two saves by a worker. The bytes found on disk before amux's first save are
  // kept too, attributed to nobody.
  expect((await api(page, 'PUT', '/api/file', { path: f, content: '# Plan\n\n- first\n- second\n' }, 'writer-a')).status).toBe(200);
  const saved = await api(page, 'PUT', '/api/file', { path: f, content: '# Plan\n\n- first\n- second\n- third\n' }, 'writer-a');
  expect(saved.status).toBe(200);
  expect(saved.json.version_seq, 'the save reply names the version it made').toBe(3);

  const v = await versionsOf(page, f);
  expect(v.status).toBe(200);
  expect(v.json.measured).toBe(true);
  expect(v.json.versions.map((x: any) => [x.seq, x.source, x.actor])).toEqual([
    [3, 'viewer', 'writer-a'],
    [2, 'viewer', 'writer-a'],
    [1, 'pre_image', 'unattributed'],
  ]);

  // History shows the kept versions above the (absent) git history.
  await page.evaluate(() => { const m = (globalThis as any).eval('_mdx'); if (m.histFor) m.histFor.at = 0; });
  await mdxView(page, 'history');
  const kept = page.locator('#mdx-alt .mdx-kept');
  await expect(kept).toHaveCount(3);
  await expect(page.locator('#mdx-alt .mdx-hist-head').first()).toContainText('3 versions kept by amux');
  await expect(kept.nth(0)).toContainText('writer-a');
  await expect(kept.nth(2)).toContainText('unattributed');
  await expect(page.locator('#mdx-alt .mdx-empty')).toContainText('not in a git repository');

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

  const del = await api(page, 'DELETE', '/api/fs/delete', { path: f }, 'cleaner');
  expect(del.status).toBe(200);
  expect(del.json.versions_kept).toBe(1);
  expect(existsSync(f)).toBe(false);

  const v = await versionsOf(page, f);
  const [gone, last] = v.json.versions;
  expect(gone).toMatchObject({ source: 'delete', deleted: true, actor: 'cleaner' });
  expect(last).toMatchObject({ source: 'pre_image', stored: true });

  const body = await api(page, 'GET', '/api/versions/content?path=' + encodeURIComponent(f) + '&id=' + last.id);
  expect(body.text).toBe('the only copy\n');

  const r = await api(page, 'POST', '/api/versions/restore', { path: f, id: last.id }, 'cleaner');
  expect(r.status, JSON.stringify(r.json)).toBe(200);
  expect(readFileSync(f, 'utf8')).toBe('the only copy\n');
  const after = (await versionsOf(page, f)).json.versions[0];
  expect(after).toMatchObject({ source: 'restore', actor: 'cleaner', parent_id: last.id });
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
