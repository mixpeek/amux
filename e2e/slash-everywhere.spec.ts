// Owner, 2026-12-22: "when i type / the skills dropdown should appear across all inputs". Every box
// whose text goes to a worker or a model offers the worker input's list, and Enter picks from it.
import { test, expect, Page, allowUnusedRoute } from './fixtures';

declare function switchView(view: string): void;
const W = 'slash-w';

async function boot(page: Page) {
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: [{ name: W, provider: 'claude', running: true, status: 'idle', dir: '/tmp', tags: [], steering: [] }] }));
  await page.route(/\/api\/slash-commands$/, r => r.fulfill({ json: [{ cmd: '/clear', desc: 'Clear', source: 'builtin' }, { cmd: '/zz-skill', desc: 'A skill', source: 'skill' }] }));
  await page.route(/\/api\/skills\/zz-skill\/examples/, r => r.fulfill({ json: { examples: [] } }));
  allowUnusedRoute(page, /\/api\/skills\/zz-skill\/examples/);   // the note offers nothing, so asks nothing
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function' && (window as any).eval('sessions').length === 1);
}
async function offers(page: Page, sel: string) {
  const box = page.locator(sel);
  await box.click();
  await box.pressSequentially('/zz');
  const row = page.locator('.ac-list.open .ac-item', { hasText: '/zz-skill' });
  await expect(row, sel + ' offers the skill').toBeVisible();
  const r = (await row.boundingBox())!, vp = page.viewportSize()!;
  expect(r.y, sel + ': on screen').toBeGreaterThanOrEqual(0);
  expect(r.y + r.height, sel + ': on screen').toBeLessThanOrEqual(vp.height + 1);
  expect(await row.evaluate(e => { const b = e.getBoundingClientRect(), t = document.elementFromPoint(b.left + 20, b.top + b.height / 2); return !!t && e.contains(t); }), sel + ': nothing covers it').toBe(true);
  await page.keyboard.press('ArrowDown');
  await page.keyboard.press('Enter');
  await expect(box, sel + ': Enter picks').toHaveValue(/^\/zz-skill ?$/);
  await box.fill('');
}

test('/ opens the skills in the worker, Home, Messages, full screen and form boxes', async ({ page }) => {
  await boot(page);
  await page.evaluate(w => (window as any).openPeek(w), W);
  await offers(page, '#peek-cmd-input');
  await page.evaluate(() => (window as any)._expandPeekInput());
  await offers(page, '#peek-input-fs-ta');
  await page.evaluate(() => { (window as any)._collapsePeekInput(); (window as any).closePeek(); });
  for (const mode of ['chats', 'work']) {
    await page.evaluate(m => { switchView('home'); (window as any)._homeSetMode(m); }, mode);
    await offers(page, '#peek-cmd-input');
  }
  await page.evaluate(() => { switchView('scheduler'); (window as any).openSchedModal(); });
  await offers(page, '#sched-command');
});

test('/ in a note stays text', async ({ page }) => {
  await boot(page);
  await page.evaluate(() => switchView('scratchpad'));
  await page.locator('#sp-capture').click();
  await page.locator('#sp-capture').pressSequentially('/zz');
  await expect(page.locator('.ac-list.open')).toHaveCount(0);
});
