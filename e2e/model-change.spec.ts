// Owner, 2026-12-11 9:59: changing a worker's model or provider "is either
// delayed or doesn't happen at all". A change now shows on the card only once
// it took effect; until then the card names what is pending and why, and the
// toast says what the server did. This drives the real edit dialog against
// the real Rust API, on desktop and on a phone, and re-checks after a
// re-render (the SSE path rebuilds every card from the same data).
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

test.setTimeout(90_000);

test('a model or provider change says where it stands, on the card and in the toast', async ({ page, request }, testInfo) => {
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const walkthrough = page.locator('#wt-overlay.open');
  await walkthrough.waitFor({ state: 'visible', timeout: 2_000 }).catch(() => {});
  if (await walkthrough.isVisible()) await page.locator('#wt-tooltip .wt-skip').click();

  const name = `model-change-${testInfo.project.name}-${Date.now()}`;
  const created = await request.post('/api/sessions', { headers: auth, data: { name, dir: '/tmp' } });
  expect(created.status()).toBe(201);
  try {
    await expect.poll(async () => {
      const r = await request.get('/api/sessions', { headers: auth });
      if (!r.ok()) return 'HTTP ' + r.status();
      const rows = await r.json();
      const hit = rows.some((x: any) => x.name === name);
      if (!hit) console.log('[model-change] /api/sessions has', rows.length, 'rows:', rows.slice(0, 5).map((x: any) => x.name).join(','));
      return hit ? 'listed' : 'absent of ' + rows.length;
    }, { message: 'the new worker is on /api/sessions', timeout: 20_000 }).toBe('listed');
    await page.reload();
    const card = page.locator(`.card[data-session="${name}"]`).locator('visible=true').first();
    await expect(card).toBeVisible({ timeout: 15_000 });
    const toast = page.locator('#toast');
    const change = card.locator('.badge.model-change');

    // ── a model change on a worker that is not running ───────────────────
    await page.evaluate((n) => (window as any).editField(n, 'model', '', 'claude'), name);
    const sel = page.locator('#edit-select');
    await expect(sel.locator('option[value="opus"]')).toHaveCount(1, { timeout: 10_000 });
    await sel.selectOption('opus');
    const saved = page.waitForResponse(r => r.url().includes(`/api/sessions/${name}/config`) && r.request().method() === 'PATCH');
    await page.locator('#edit-overlay .btn.primary').click();
    const body = await (await saved).json();
    expect(body.change?.state, JSON.stringify(body)).toBe('next_start');
    await expect(toast).toContainText('is not running: it starts on opus');
    await expect(change, 'the card says the change is pending, not done').toContainText('opus', { timeout: 15_000 });
    await expect(change).toContainText('at next start');
    await expect(change).toHaveAttribute('title', /not running/);

    // The same after a re-render and a fresh fetch (what an SSE update does).
    await page.evaluate(async () => { await (window as any).fetchSessions(); (window as any).render(); });
    await expect(card.locator('.badge.model-change')).toContainText('at next start', { timeout: 15_000 });
    const row = (await (await request.get('/api/sessions', { headers: auth })).json()).find((s: any) => s.name === name);
    expect(row.model_change.state).toBe('next_start');
    expect(row.model_change.model).toBe('opus');

    // ── a provider change ────────────────────────────────────────────────
    const prov = page.waitForResponse(r => r.url().includes(`/api/sessions/${name}/config`) && r.request().method() === 'PATCH');
    await page.evaluate((n) => (window as any).editField(n, 'provider', 'claude'), name);
    await page.locator('#edit-select').selectOption('codex');
    const pbody = await (await prov).json();
    expect(pbody.change?.state, JSON.stringify(pbody)).toBe('next_start');
    await expect(card.locator('.badge.model-change')).toContainText('at next start', { timeout: 15_000 });
    await expect(toast).toContainText(name);

    // ── an id the catalog does not know is refused; nothing changes ──────
    const before = (await (await request.get('/api/sessions', { headers: auth })).json()).find((s: any) => s.name === name).model_change;
    const bad = await request.patch(`/api/sessions/${name}/config`, { headers: auth, data: { provider: 'claude' } });
    expect(bad.status()).toBeLessThan(300);
    const refused = await request.patch(`/api/sessions/${name}/config`, { headers: auth, data: { model: 'definitely-not-a-model' } });
    expect(refused.status()).toBe(422);
    const after = (await (await request.get('/api/sessions', { headers: auth })).json()).find((s: any) => s.name === name).model_change;
    expect(after.model, 'a refused id is not recorded as pending').not.toBe('definitely-not-a-model');
    expect(before).toBeTruthy();

    // On a phone the badge joins the card's one badges row, which scrolls
    // sideways (css-mobile rule): the row stays inside the card, and the
    // badge scrolls into view rather than adding a second row.
    if (testInfo.project.name === 'mobile') {
      const row = (await card.locator('.card-key').boundingBox())!;
      const c = (await card.boundingBox())!;
      expect(row.x + row.width, 'the badges row stays inside the card').toBeLessThanOrEqual(c.x + c.width + 1);
      await card.locator('.badge.model-change').scrollIntoViewIfNeeded();
      const b = (await card.locator('.badge.model-change').boundingBox())!;
      expect(b.x + b.width, 'the badge scrolls into view').toBeLessThanOrEqual(c.x + c.width + 1);
      expect(b.height, 'one line, not a wrapped second row').toBeLessThan(40);
    }
    await page.screenshot({ path: testInfo.outputPath(`model-change-${testInfo.project.name}.png`) });
  } finally {
    await cleanup('delete the e2e worker', () => request.delete(`/api/sessions/${name}`, { headers: auth }), testInfo);
  }
});
