// A day with no connection (docs/design/offline.md): a note, a journal entry and an
// event made offline show at once, survive being edited, and are on the server soon
// after the connection is back. Two people changing one file keep both versions.
import { test, expect, Page } from './fixtures';

const ev = (page: Page, code: string): Promise<any> => page.evaluate(c => (0, eval)(c), code);
const boot = async (page: Page) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._warmOffline === 'function');
};
const get = async (page: Page, path: string): Promise<any> => page.evaluate(async p => (await fetch(p)).json(), path);

test('notes, journal and calendar made and edited offline show at once and all reach the server', async ({ page, context }, info) => {
  const tag = info.project.name + '-' + Date.now().toString(36) + Math.random().toString(36).slice(2, 7);
  await boot(page);
  for (const v of ['scratchpad', 'journal', 'calendar']) { await ev(page, `switchView('${v}')`); await page.waitForTimeout(600); }
  await context.setOffline(true);

  await ev(page, `switchView('scratchpad')`);
  expect(await ev(page, `_spCaptureSave('Plane ${tag}\\nfirst')`)).toBe(true);
  await ev(page, `_scratchpadLoad()`);
  const dir = await ev(page, `_spPath`);
  const name = (await get(page, '/api/ls?path=' + encodeURIComponent(dir) + '&hidden=0')).entries.find((e: any) => e.waiting).name;
  await expect(page.locator('#scratchpad-body')).toContainText(name);
  const note = `${dir}/${name}`;
  expect((await get(page, '/api/file?path=' + encodeURIComponent(note))).content).toContain('first');
  await page.evaluate(async ([p, t]) => {
    const send = (u: string, method: string, body: any) => fetch(u, { method, headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) });
    await send('/api/file', 'PUT', { path: p, content: 'edited twice' });
    await send('/api/fs/rename', 'POST', { path: p, new_name: 'trip-' + t + '.md' });
    await send('/api/cal-events', 'POST', { title: 'Landing ' + t, start: '2026-12-26T10:00:00', end: '2026-12-26T11:00:00' });
  }, [note, tag]);
  expect((await get(page, '/api/cal-events')).some((e: any) => e.title === 'Landing ' + tag)).toBe(true);

  await ev(page, `switchView('journal')`);
  await ev(page, `_jrnlNew(); document.getElementById('jrnl-ed-text').value = 'Offline ${tag}'; _jrnlSave()`);
  await expect(page.locator('#jrnl-entry-list')).toContainText('Offline ' + tag);
  expect(String(await ev(page, `_jrnlActiveId`))).toMatch(/^local-/);
  await ev(page, `document.getElementById('jrnl-ed-text').value = 'Offline ${tag} edited'; _jrnlSave()`);
  await expect(page.locator('#jrnl-entry-list')).toContainText(tag + ' edited');
  await page.screenshot({ path: info.outputPath('offline-journal.png') });

  await context.setOffline(false);
  await expect.poll(() => ev(page, `offlineQueue.length`), { timeout: 45000 }).toBe(0);
  const entries = (await get(page, '/api/journal')).filter((e: any) => String(e.text).includes(tag));
  expect(entries.map((e: any) => e.text), 'one entry, with its last words').toEqual([`Offline ${tag} edited`]);
  expect(String(entries[0].id)).not.toMatch(/^local-/);
  expect((await get(page, '/api/cal-events')).filter((e: any) => e.title === 'Landing ' + tag)).toHaveLength(1);
  expect((await get(page, '/api/file?path=' + encodeURIComponent(`${dir}/trip-${tag}.md`))).content).toBe('edited twice');
});

test('an answer lost on the way back makes one entry, and its later edit still arrives', async ({ page, context }, info) => {
  const tag = info.project.name + '-' + Date.now().toString(36) + Math.random().toString(36).slice(2, 7);
  await boot(page);
  await ev(page, `switchView('journal')`);
  await page.waitForTimeout(500);
  await context.setOffline(true);
  await ev(page, `_jrnlNew(); document.getElementById('jrnl-ed-text').value = 'Lost ${tag}'; _jrnlSave()`);
  await ev(page, `document.getElementById('jrnl-ed-text').value = 'Lost ${tag} edited'; _jrnlSave()`);
  let lost = 0;
  await page.route('**/api/journal', async r => {
    if (r.request().method() !== 'POST' || lost) return r.fallback();
    lost++;
    await r.fetch();       // amux has it
    await r.abort();       // and the device never hears
  });
  await context.setOffline(false);
  await expect.poll(async () => { await ev(page, `runSyncBanner(true)`); return ev(page, `offlineQueue.length`); }, { timeout: 25000 }).toBe(0);
  expect(lost).toBe(1);
  const entries = (await get(page, '/api/journal')).filter((e: any) => String(e.text).includes(tag));
  expect(entries.map((e: any) => e.text)).toEqual([`Lost ${tag} edited`]);
});

test('a file somebody changed meanwhile keeps both versions', async ({ page, context, request }, info) => {
  const tag = info.project.name + '-' + Date.now().toString(36) + Math.random().toString(36).slice(2, 7);
  await boot(page);
  await ev(page, `switchView('scratchpad')`);
  await page.waitForTimeout(500);
  const path = `${await ev(page, '_spPath')}/shared-${tag}.md`;
  await page.evaluate(b => fetch('/api/file', { method: 'PUT', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(b) }), { path, content: 'one' });
  const was = (await get(page, '/api/file?path=' + encodeURIComponent(path))).etag;
  expect(was, 'premise: the server versions files').toBeTruthy();
  const token = await ev(page, `window._AMUX_AUTH_TOKEN`);
  await context.setOffline(true);
  await page.evaluate(b => { void fetch('/api/file', { method: 'PUT', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(b) }); }, { path, content: 'mine', expected_etag: was });
  await expect.poll(() => ev(page, `offlineQueue.length`)).toBeGreaterThan(0);
  const theirs = await request.put('/api/file', { headers: { Authorization: 'Bearer ' + token }, data: { path, content: 'theirs' } });
  expect(theirs.ok()).toBe(true);
  await context.setOffline(false);
  await expect.poll(() => ev(page, `offlineQueue.length`), { timeout: 45000 }).toBe(0);
  expect((await get(page, '/api/file?path=' + encodeURIComponent(path))).content).toBe('theirs');
  const names = (await get(page, '/api/ls?path=' + encodeURIComponent(path.slice(0, path.lastIndexOf('/'))) + '&hidden=0')).entries.map((e: any) => e.name);
  expect(names.filter((n: string) => n.startsWith(`shared-${tag} (offline copy`))).toHaveLength(1);
});

test('amux being out of reach never uses up the tries of a change', async ({ page }) => {
  await boot(page);
  let down = true, asked = 0;
  await page.route('**/api/saved-messages', r => {
    if (r.request().method() !== 'POST') return r.fallback();
    asked++;
    return down ? r.abort() : r.fallback();
  });
  await page.evaluate(() => { void fetch('/api/saved-messages', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ text: 'kept', session: '' }) }); });
  await expect.poll(() => ev(page, `offlineQueue.length`)).toBe(1);
  await expect.poll(async () => { await ev(page, `runSyncBanner(true)`); return asked; }, { timeout: 30000 }).toBeGreaterThan(6);
  expect(await ev(page, `offlineQueue.map(q => q.state).join()`)).toBe('pending');
  down = false;
  await expect.poll(async () => { await ev(page, `runSyncBanner(true)`); return ev(page, `offlineQueue.length`); }, { timeout: 30000 }).toBe(0);
});

test('a file and a message wait on the device, are listed, and arrive once', async ({ page, context }, info) => {
  const tag = info.project.name + '-' + Date.now().toString(36) + Math.random().toString(36).slice(2, 7);
  await boot(page);
  await ev(page, `switchView('scratchpad')`);
  await page.waitForTimeout(500);
  const conv = await page.evaluate(async () => ((await (await fetch('/api/conversations')).json()).conversations || [])[0]?.key || 'g:general');
  // amux stops answering. Not setOffline: under it Playwright's WebKit cannot read a
  // File's own bytes (NotReadableError), which Safari with no network can.
  const gone = (r: any) => r.abort();
  await context.route(/\/api\//, gone);
  await ev(page, `setOnline(false)`);
  await page.evaluate(t => { void (0, eval)('_spUploadFiles')([new File(['bytes of ' + t], 'photo-' + t + '.txt', { type: 'text/plain' })]); }, tag);
  await page.evaluate(([c, t]) => { void fetch('/api/conversations/' + encodeURIComponent(c) + '/posts', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ body: 'hello ' + t }) }); }, [conv, tag]);
  await page.getByRole('button', { name: 'Notifications', exact: true }).click();
  const panel = page.locator('#ops-panel');
  await expect(panel).toContainText('amux cannot be reached', { timeout: 10000 });
  const more = panel.locator('.op-more');
  if (await more.isVisible()) await more.click();
  await expect(panel).toContainText('Upload photo-' + tag);
  await expect(panel).toContainText('New message');
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  await page.screenshot({ path: info.outputPath('queues.png') });
  await context.unroute(/\/api\//, gone);
  const there = async () => (await get(page, '/api/ls?path=' + encodeURIComponent(await ev(page, '_spPath')) + '&hidden=0')).entries.filter((e: any) => e.name.includes(tag)).length;
  await expect.poll(there, { timeout: 25000 }).toBe(1);
  await expect.poll(async () => (await get(page, '/api/conversations/' + encodeURIComponent(conv) + '/posts')).posts.filter((p: any) => String(p.body).includes(tag)).length, { timeout: 15000 }).toBe(1);
  await expect(panel).not.toContainText('photo-' + tag, { timeout: 15000 });
});

test('a waiting upload and a waiting new worker are listed while online too', async ({ page }) => {
  await boot(page);
  const rows = await page.evaluate(async () => {
    const old = Date.now() - 60000, g = (0, eval);
    g('drafts').push({ name: 'e2e-draft', created_at: old, prompt: '', tags: [] });
    await g('_idb').putUpload({ id: 'e2e-up', surface: 'directory', name: 'stuck.bin', dir: '/', kind: 'file', size: 1, mime: '', ts: old, file: new Blob(['x']), totalChunks: 1 });
    const out = (await g('_hereRows')()).map((r: any) => r.title);
    g('drafts').length = 0; await g('_idb').deleteUpload('e2e-up');
    return out;
  });
  expect(rows).toEqual(expect.arrayContaining(['Create and start e2e-draft', 'Upload stuck.bin']));
});
