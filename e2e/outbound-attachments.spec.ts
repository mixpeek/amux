// The files that go with a held outbound message (owner, 2026-12-21, on a held
// Slack reply: "I dont see any attachments - figure it out and fix").
//
// REAL PATH, NO MOCKS. A worker files a Slack reply with a Word file and a
// text file through POST /api/outbound. The Outbound tab names both with their
// sizes, its notes and its links; Open shows the held bytes; a file changed
// after filing says so, and Approve is refused until the worker attaches it
// again. Then Approve goes through.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';

test('a held Slack reply shows its files, opens them, and is approved only with the files that were filed', async ({ page, request }, info) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._obLoad === 'function' && typeof (window as any).switchView === 'function', { timeout: 20000 });
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const run = `${info.project.name}-${info.repeatEachIndex}-${Math.random().toString(36).slice(2, 7)}`;
  const worker = `oba-${run}`;
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'oba-'));
  const order = path.join(dir, 'Order Form.docx');
  const terms = path.join(dir, 'Service terms.txt');
  fs.writeFileSync(order, 'not really a Word file');
  fs.writeFileSync(terms, `terms v1 ${run}`);
  const asWorker = { ...auth, 'X-Amux-Session': worker };
  let id = '';
  try {
    const r = await request.post('/api/outbound', { headers: asWorker, data: {
      channel: 'slack', action: 'reply', to: 'Sam, thread in #ext', target_url: 'https://app.slack.com/client/T1/C1',
      text: `Both files are attached ${run}`, reason: 'Sam asked for them', attachments: [order, terms], oops: 1,
      context: { notes: `Two files go with this ${run}`, links: ['https://example.com/order'] } } });
    expect(r.status(), await r.text()).toBe(202);
    const made = await r.json();
    id = made.id;
    expect(made.ignored_fields, 'a field nothing reads is named').toEqual(['oops']);

    await page.evaluate(() => (window as any).switchView('outbound'));
    const row = page.locator(`#outbound-view .ob-row[data-ref="outbound:${id}"], .ob-row[data-ref="outbound:${id}"]`).first();
    await expect(row).toBeVisible({ timeout: 20000 });
    await row.click();
    const files = page.locator('.ob-files:visible');
    await expect(files.locator('.ob-section-h')).toHaveText('Attachments (2)');
    await expect(files.locator('.ob-att-name')).toHaveText(['Order Form.docx', 'Service terms.txt']);
    await expect(files.locator('.ob-att-open')).toHaveCount(2);
    await expect(page.locator('.ob-notes:visible')).toContainText(`Two files go with this ${run}`);
    await expect(page.locator('.ob-links:visible a')).toHaveAttribute('href', 'https://example.com/order');
    if (page.viewportSize()!.width <= 600) {
      for (const b of await files.locator('.ob-att-open').all()) {
        expect((await b.boundingBox())!.height, 'touch target').toBeGreaterThanOrEqual(44);
      }
      expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 1), 'nothing overflows sideways').toBe(true);
    }
    await files.scrollIntoViewIfNeeded();
    await page.screenshot({ path: info.outputPath('outbound-files.png') });

    // Open shows the bytes that were filed.
    await files.locator('.ob-att-open').nth(1).click();
    await expect(page.locator('.attach-preview-text')).toHaveText(`terms v1 ${run}`);
    await page.locator('.attach-preview .modal-close').click();
    await expect(page.locator('.attach-preview-text')).toHaveCount(0);

    // Changed on disk (same length): Approve is refused and it stays held.
    fs.writeFileSync(terms, `terms v2 ${run}`);
    await page.locator('.ob-approve:visible').click();
    await expect.poll(async () => page.evaluate(() => document.body.innerText)).toContain('Service terms.txt changed since it was filed');
    const state = async () => (await (await request.get(`/api/outbound/${id}`, { headers: auth })).json()).state;
    expect(await state()).toBe('held');

    // Attached again by its worker: the owner approves those bytes.
    const e = await request.post(`/api/outbound/${id}/edit`, { headers: asWorker, data: { attachments: [order, terms] } });
    expect(e.status(), await e.text()).toBe(200);
    await page.evaluate(() => (window as any)._obLoad(false, 'main'));
    await expect(files.locator('.ob-att-open')).toHaveCount(2);
    await page.waitForTimeout(800); // the tab ignores a second decision for 700 ms after one
    await page.locator('.ob-approve:visible').click();
    await expect.poll(state).toBe('approved');
    const d = await request.post(`/api/outbound/${id}/done`, { headers: asWorker, data: { attachments: ['Order Form.docx', 'Service terms.txt'] } });
    expect((await d.json()).sent_files.sent.length).toBe(2);
  } finally {
    if (id) await cleanup('reject the test message', () => request.post(`/api/outbound/${id}/reject`, { headers: auth, data: {} }), info);
    await cleanup('remove the test files', () => fs.rmSync(dir, { recursive: true, force: true }), info);
  }
});
