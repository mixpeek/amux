// Owner, 2026-12-19: "if it's not scoped to a worker, it should be global and
// it should be explicitly indicated in the dictation tab for both global and
// worker". A take said in a worker's view belongs to that worker; any other
// take is global. The worker's tab says where its takes go; the Dictation tab
// lists every take, labelled, and filters to global only or one worker.
import { test, expect, Page } from './fixtures';
import { cleanup } from './teardown';

const api = (page: Page, method: string, path: string, body?: any) => page.evaluate(async ([m, p, b]) => {
  const r = await fetch(p as string, { method: m as string, headers: (window as any)._authHeaders({ 'Content-Type': 'application/json' }),
    body: b ? JSON.stringify(b) : undefined });
  return { ok: r.ok, json: await r.json().catch(() => null) };
}, [method, path, body]);

test('worker takes and global takes are labelled and filtered apart', async ({ page }, info) => {
  const tag = info.project.name.replace(/[^a-z0-9]/gi, '') + Date.now().toString(36);
  const worker = 'dict-scope-' + tag.slice(-6).toLowerCase();
  const said = { global: 'global take ' + tag, worker: 'worker take ' + tag };
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function' && typeof (window as any)._dictOpenSettings === 'function');
  await page.addLocatorHandler(page.locator('#sw-fail-bar'), async (bar) => { await bar.locator('button').last().click(); });
  const ids: number[] = [];
  try {
    for (const [session, text] of [['', said.global], [worker, said.worker]]) {
      const r = await api(page, 'POST', '/api/dictate', { text, engine: 'apple', session, dur_ms: 900, source: 'mac_global' });
      expect(r.ok, JSON.stringify(r.json)).toBe(true);
      ids.push(r.json.id);
    }

    // The worker's tab: its own take, and it says where takes go.
    await page.evaluate(w => { (window as any).openPeek(w); (window as any).setPeekTab('dictation'); }, worker);
    await expect(page.locator('#dict-scope-lbl')).toHaveText('Saved to ' + worker);
    await expect(page.locator('#dict-body')).toContainText(said.worker);
    await expect(page.locator('#dict-body')).not.toContainText(said.global);

    // The Dictation tab: both, each labelled.
    await page.locator('#dict-open-settings').click();
    await expect(page.locator('#dictation-view')).toBeVisible();
    await page.locator('#dict-tabs').getByRole('tab', { name: 'History' }).click();
    const body = page.locator('#dict-g-body');
    await expect(body).toContainText(said.global);
    await expect(body).toContainText(said.worker);
    await expect(body.locator('.dict-row', { hasText: said.global }).locator('.dict-chip')).toHaveText('Global');
    await expect(body.locator('.dict-row', { hasText: said.worker }).locator('.dict-chip')).toHaveText(worker);

    // Global only, then one worker.
    const sel = page.locator('#dict-g-scope');
    await sel.selectOption('');
    await expect(body).toContainText(said.global);
    await expect(body).not.toContainText(said.worker);
    await sel.selectOption(worker);
    await expect(body).toContainText(said.worker);
    await expect(body).not.toContainText(said.global);
    // The choice survives a refresh of the list.
    await page.evaluate(() => (window as any)._dictGHistoryLoad());
    await expect(sel).toHaveValue(worker);
    await expect(body).not.toContainText(said.global);

    // Deleting a take from History removes it there, not only from its worker's tab.
    await page.evaluate(id => { (window as any)._dictDelete(id); }, ids[ids.length - 1]);
    await page.locator('#modal-btns .btn.danger').click();
    await sel.selectOption('*');
    await expect.poll(async () => (await body.locator('.dict-row').allInnerTexts()).filter(t => t.includes(said.worker) || t.includes(said.global)).length).toBe(1);

    // Phone: the history controls are one row, touchable, inside the screen.
    const vp = page.viewportSize()!;
    if (vp.width <= 600) {
      const bar = (await page.locator('#dictation-history-section .dict-subtabs').boundingBox())!;
      expect(bar.height, 'one row').toBeLessThanOrEqual(60);
      for (const s of ['#dict-g-scope', '#dict-g-search']) {
        const b = (await page.locator(s).boundingBox())!;
        expect(b.y + b.height / 2, s + ' in the row').toBeLessThanOrEqual(bar.y + bar.height);
        expect(b.x + b.width, s + ' fits').toBeLessThanOrEqual(vp.width + 1);
        expect(b.height, s + ' touchable').toBeGreaterThanOrEqual(44);
      }
    }
  } finally {
    await cleanup('remove the two test takes', async () => {
      for (const id of ids) await api(page, 'DELETE', '/api/dictation/history/' + id);
    }, info);
  }
});
