// A worker's own Outbound tab (owner, 2026-12-09: "in the worker page, include
// a tab for outbound where it only shows the outbound stuff relevant to that
// particular worker; make sure you use the same UX").
//
// REAL PATH, NO MOCKS. Two workers are created, each files browser-typed
// messages through POST /api/outbound exactly as a worker does, and each
// worker's peek Outbound tab is opened. The tab is the Outbound tab's own
// renderer (app.js _ob*, where='peek') over GET /api/outbound/feed?worker=, so
// it must list only that worker's messages, count only those, show the same
// Approve / Edit / Discard controls, and decide through the same path.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

type Page = import('@playwright/test').Page;

async function openOutbound(page: Page, worker: string) {
  await page.evaluate(() => { if ((window as any).peekSession) (window as any).closePeek(); });
  await page.evaluate(w => (window as any).openPeek(w), worker);
  await page.waitForSelector('#peek-overlay', { state: 'visible', timeout: 15000 });
  const tab = page.locator('#peek-tab-outbound');
  await tab.scrollIntoViewIfNeeded();
  await tab.click();
  await expect(page.locator('#peek-outbound-panel')).toBeVisible();
  await expect(page.locator('#obp-views .ob-view[data-v="needs"]')).toBeVisible();
}

const rowRefs = (page: Page) => page.evaluate(() =>
  Array.from(document.querySelectorAll('#obp-list .ob-row')).map(e => (e as HTMLElement).dataset.ref || '').sort());
const rowWorkers = (page: Page) => page.evaluate(() =>
  [...new Set(Array.from(document.querySelectorAll('#obp-list .ob-row .ob-row-worker')).map(e => e.textContent || ''))]);

test('a worker\'s Outbound tab lists, counts and decides only that worker\'s messages, with the Outbound tab\'s controls', async ({ page, request }, info) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function' && typeof (window as any)._obLoad === 'function', { timeout: 20000 });
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  // Unique per project and run: projects share one server.
  const run = `${info.project.name}-${info.repeatEachIndex}-${Math.random().toString(36).slice(2, 7)}`;
  const alpha = `obw-a-${run}`;
  const beta = `obw-b-${run}`;
  // A third worker's sequence, waiting on approval. AF-1781: every waiting
  // sequence in the fleet used to land in every worker's tab, labelled with
  // its owner. It needs no session: the feed reads the CRM.
  const gamma = `obw-g-${run}`;
  const ids: string[] = [];
  const contacts: string[] = [];
  let seq = '';
  const teardown = async () => {
    if (seq) await request.delete(`/api/crm/sequences/${seq}`, { headers: auth }).catch(() => {});
    for (const c of contacts) await request.delete(`/api/crm/contacts/${c}`, { headers: auth }).catch(() => {});
    for (const id of ids) await request.post(`/api/outbound/${id}/reject`, { headers: auth, data: {} }).catch(() => {});
    // The page's own fetch, as the Artifacts spec deletes its workers.
    for (const w of [alpha, beta]) await page.evaluate(n => fetch('/api/sessions/' + encodeURIComponent(n), { method: 'DELETE' }).then(r => r.status), w).catch(() => 0);
  };
  try {
    for (const name of [alpha, beta]) {
      const r = await request.post('/api/sessions', { headers: auth, data: { name, dir: '/tmp' } });
      expect(r.status(), await r.text()).toBe(201);
    }
    const file = async (worker: string, data: Record<string, unknown>) => {
      const r = await request.post('/api/outbound', { headers: { ...auth, 'X-Amux-Session': worker }, data });
      expect(r.status(), await r.text()).toBe(202);
      const id = (await r.json()).id as string;
      ids.push(id);
      return 'outbound:' + id;
    };
    const a1 = await file(alpha, { channel: 'x', action: 'dm', to: '@rio_longacre', target_url: 'https://x.com/messages/compose',
      text: `alpha one ${run}`, reason: 'Rio asked when it ships' });
    const a2 = await file(alpha, { channel: 'linkedin', action: 'comment', target_url: 'https://www.linkedin.com/feed/update/urn:li:activity:1',
      text: `alpha two ${run}`, reason: 'A partner launched' });
    const b1 = await file(beta, { channel: 'x', action: 'dm', to: '@fei', target_url: 'https://x.com/messages/compose',
      text: `beta one ${run}`, reason: 'Fei asked for the deck' });
    const asGamma = { ...auth, 'X-Amux-Session': gamma };
    const c = await request.post('/api/crm/contacts', { headers: auth, data: { name: `Gus Obw ${run}`, linkedin: `linkedin.com/in/gus-${run}`, company: 'Acme' } });
    expect(c.ok(), await c.text()).toBeTruthy();
    contacts.push((await c.json()).id);
    const sq = await request.post('/api/crm/sequences', { headers: asGamma, data: { name: `Obw gamma ${run}`, steps: [
      { day: 0, channel: 'linkedin', action: 'connect', template: `Hi {first_name} ${run}.` }] } });
    expect(sq.ok(), await sq.text()).toBeTruthy();
    seq = (await sq.json()).id;
    const en = await request.post(`/api/crm/sequences/${seq}/enroll`, { headers: asGamma, data: { contact_ids: contacts, assignee: gamma } });
    expect(en.ok(), await en.text()).toBeTruthy();
    // The probe can see it: gamma's own view lists it, labelled gamma.
    const feedG = await (await request.get('/api/outbound/feed?worker=' + encodeURIComponent(gamma), { headers: auth })).json();
    expect(feedG.items.map((i: any) => i.ref), 'gamma\'s sequence waits in gamma\'s own view').toContain('crm:' + seq);
    expect(feedG.items.every((i: any) => i.worker === gamma)).toBe(true);
    expect(feedG.matched_by.sequence_owner).toBe(1);
    expect(feedG.label_mismatch).toBe(0);
    await expect.poll(() => page.evaluate(async w => { await (window as any).fetchSessions(); return ((0, eval)('sessions') || []).some((s: any) => s.name === w); }, beta),
      { timeout: 30000 }).toBe(true);

    // The server's own answer for alpha: the tab must agree with it.
    const feedA = await (await request.get('/api/outbound/feed?worker=' + encodeURIComponent(alpha), { headers: auth })).json();
    expect(feedA.measured).toBe(true);
    expect(feedA.worker).toBe(alpha);
    expect(feedA.counts.needs).toBe(2);
    expect(feedA.items.every((i: any) => i.worker === alpha)).toBe(true);
    expect(feedA.items.map((i: any) => i.ref), 'another worker\'s sequence is not alpha\'s').not.toContain('crm:' + seq);
    expect(feedA.matched_by).toEqual({ worker: feedA.listed, sequence_owner: 0, sequence_touches: 0 });
    expect(feedA.label_mismatch).toBe(0);

    // ── alpha ──
    await openOutbound(page, alpha);
    await expect.poll(() => rowRefs(page), { timeout: 20000 }).toEqual([a1, a2].sort());
    expect(await rowWorkers(page)).toEqual([alpha]);
    await expect(page.locator(`#obp-list .ob-row[data-ref="crm:${seq}"]`)).toHaveCount(0);
    // The counts are alpha's: the needs chip, the list head, the tab's count chip and the channels.
    await expect(page.locator('#obp-views .ob-view[data-v="needs"] .ob-count')).toHaveText('2');
    await expect(page.locator('#obp-views .ob-view[data-v="all"] .ob-count')).toHaveText(String(feedA.n_considered));
    await expect(page.locator('#peek-tab-outbound-count')).toHaveText('2');
    await expect(page.locator('#obp-channels .ob-chip[data-c="x"] .ob-chip-n')).toHaveText('1');
    await expect(page.locator('#obp-channels .ob-chip[data-c="linkedin"] .ob-chip-n')).toHaveText('1');
    // The worker is fixed: no worker filter in this copy.
    await expect(page.locator('#obp-view .ob-worker')).toHaveCount(0);
    // Same controls as the Outbound tab on a waiting item.
    const phone = page.viewportSize()!.width <= 600;
    await page.locator(`#obp-list .ob-row[data-ref="${a1}"]`).click();
    const detail = page.locator('#obp-detail');
    await expect(detail).toBeVisible();
    await expect(detail.locator('.ob-body')).toHaveText(`alpha one ${run}`);
    await expect(detail.locator('.ob-approve')).toBeEnabled();
    await expect(detail.locator('.ob-discard')).toBeVisible();
    await expect(detail.locator('.ob-edit-btn')).toBeVisible();
    if (!phone) {
      // Bulk select, as on the Outbound tab.
      await expect(page.locator('#obp-list-head .ob-check')).toBeVisible();
    }
    await page.screenshot({ path: info.outputPath('worker-outbound-alpha.png') });
    if (phone) {
      await detail.locator('.ob-back').click();
      await expect(page.locator('#obp-list')).toBeVisible();
      // One row of controls above the list at 375px, 44px targets, the list keeps the screen.
      const bar = (await page.locator('#obp-view .ob-bar').boundingBox())!;
      expect(bar.height, 'the bar is one row').toBeLessThanOrEqual(64);
      expect(await page.locator('#obp-view .ob-bar').evaluate(e => getComputedStyle(e).flexWrap)).toBe('nowrap');
      expect(await page.locator('#obp-view .ob-bar').evaluate(e => getComputedStyle(e).overflowX)).toBe('auto');
      for (const c of await page.locator('#obp-view .ob-bar .ob-view, #obp-view .ob-bar .ob-chip, #obp-view .ob-bar .ob-refresh').all()) {
        const b = await c.boundingBox();
        if (!b) continue;
        expect(b.height, 'touch target').toBeGreaterThanOrEqual(44);
        const mid = b.y + b.height / 2;
        expect(mid, 'in the one row').toBeGreaterThanOrEqual(bar.y);
        expect(mid, 'in the one row').toBeLessThanOrEqual(bar.y + bar.height);
      }
      const list = (await page.locator('#obp-view .ob-list-pane').boundingBox())!;
      expect(list.height, 'the list is not squeezed').toBeGreaterThan(page.viewportSize()!.height * 0.4);
      expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 1), 'nothing overflows sideways').toBe(true);
      await page.screenshot({ path: info.outputPath('worker-outbound-alpha-list.png') });
    }

    // ── beta: only beta's, and a decision goes through the same path ──
    await openOutbound(page, beta);
    await expect.poll(() => rowRefs(page), { timeout: 20000 }).toEqual([b1]);
    expect(await rowWorkers(page)).toEqual([beta]);
    await expect(page.locator('#obp-views .ob-view[data-v="needs"] .ob-count')).toHaveText('1');
    await expect(page.locator('#peek-tab-outbound-count')).toHaveText('1');
    await expect(page.locator('#obp-channels .ob-chip[data-c="linkedin"]')).toHaveCount(0);
    await page.locator(`#obp-list .ob-row[data-ref="${b1}"]`).click();
    await page.locator('#obp-detail .ob-approve').click();
    await expect.poll(async () => (await (await request.get(`/api/outbound/${ids[2]}`, { headers: auth })).json()).state).toBe('approved');
    await expect(page.locator(`#obp-list .ob-row[data-ref="${b1}"]`)).toHaveCount(0);
    await expect(page.locator('#obp-views .ob-view[data-v="needs"] .ob-count')).toHaveText('0');
    await expect(page.locator('#obp-list .ob-empty')).toContainText(beta);
    // A re-render (the live refresh) keeps it beta's.
    await page.evaluate(() => (window as any)._obLoad(true, 'peek'));
    await page.locator('#obp-views .ob-view[data-v="approved"]').click();
    await expect.poll(() => rowRefs(page)).toEqual([b1]);
    expect(await rowWorkers(page)).toEqual([beta]);

    // Back to alpha: its own state again, nothing of beta's carried over.
    await openOutbound(page, alpha);
    await expect.poll(() => rowRefs(page), { timeout: 20000 }).toEqual([a1, a2].sort());
    await expect(page.locator('#obp-views .ob-view.on')).toHaveAttribute('data-v', 'needs');
  } finally {
    await cleanup('reject the filed outbound messages, delete the two test workers and the gamma sequence', teardown, info);
  }
});
