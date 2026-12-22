// Owner, 2026-12-16: "Remove the yolo pill from all worker cards we dont need
// it". A worker with YOLO on shows no pill, on the first draw and after a
// re-render.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

test.setTimeout(90_000);

test('a worker with YOLO on has no YOLO pill on its card', async ({ page, request }, testInfo) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const name = `no-yolo-pill-${testInfo.project.name}-${Date.now()}`;
  const created = await request.post('/api/sessions', { headers: auth, data: { name, dir: '/tmp', yolo: true, model: 'opus' } });
  expect(created.status()).toBe(201);
  try {
    // The worker really has YOLO on, so a missing pill is the card's choice.
    await expect.poll(async () => {
      const r = await request.get('/api/sessions', { headers: auth });
      return r.ok() ? (await r.json()).find((s: any) => s.name === name)?.yolo : `HTTP ${r.status()}`;
    }, { timeout: 20_000 }).toBe(true);
    await page.reload();
    const card = page.locator(`.card[data-session="${name}"]`).locator('visible=true').first();
    await expect(card).toBeVisible({ timeout: 15_000 });
    // The badge row is drawn (the model is in it) without the pill.
    await expect(card.locator('.card-key .badge.model')).toContainText('opus');
    await expect(card.locator('.badge').filter({ hasText: /yolo/i })).toHaveCount(0);
    await page.evaluate(async () => { await (window as any).fetchSessions(); (window as any).render(); });
    await expect(card.locator('.card-key .badge.model')).toContainText('opus');
    await expect(card.locator('.badge').filter({ hasText: /yolo/i })).toHaveCount(0);
    if (process.env.AMUX_SHOT_DIR) await card.screenshot({ path: `${process.env.AMUX_SHOT_DIR}/card-${testInfo.project.name}.png` });
  } finally {
    await cleanup(`worker ${name}`, () => request.delete(`/api/sessions/${name}`, { headers: auth }));
  }
});
