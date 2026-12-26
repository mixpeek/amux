// Owner, 2026-11-25: "I currently can't open the settings". The held-email
// strip above the header had grown to 17,536px, so the header and its gear sat
// far below the first screen, and the Settings menu hung under the gear: in an
// 832px Mac app window it started 55px from the bottom. Now the strip scrolls
// inside 45% of the window, and Settings is a full page wherever the gear is
// (owner, 2026-12-22: "the settings popup should be full screen").
import { test, expect, Page } from './fixtures';

function held(i: number) {
  return {
    id: 'apr_inview' + String(i).padStart(4, '0'), session: 'gtm-engine', age_s: 60, expires: false, expires_in_s: null, requests: 1,
    preview: { endpoint: 'send', from: 'info@example.com', to: `buyer${i}@example.org`, subject: `Draft ${i}`,
      reply_all: false, body: 'Hello,\n\n' + 'A long held draft line.\n'.repeat(30), external_recipients: [`buyer${i}@example.org`] },
  };
}

async function open(page: Page, n: number) {
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.setItem('amuxApprCollapsed', '0'); });
  await page.route(/\/api\/email\/approvals(?:\?.*)?$/, r => r.fulfill({ json: { pending: Array.from({ length: n }, (_, i) => held(i)) } }));
  await page.route(/\/api\/grants(?:\?.*)?$/, r => r.fulfill({ json: { pending: [] } }));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._approvalsRefresh === 'function' && typeof (window as any)._homeSimple === 'function');
  await page.evaluate(() => { (window as any)._homeSimple(false); (window as any).switchView('sessions'); });   // the full workspace for this visit
  await page.evaluate(() => (window as any)._approvalsRefresh());
  await expect(page.locator('#email-approvals-banner')).toBeVisible();
  // Until the server says which home to show, up to 12 s on a first visit, the header is hidden and Settings is in it.
  await expect(page.locator('html')).not.toHaveClass(/boot-home-pending/, { timeout: 15_000 });
}

async function menuBox(page: Page) {
  return page.evaluate(() => {
    const m = document.getElementById('settings-menu')!, r = m.getBoundingClientRect();
    const t = document.elementFromPoint(r.left + r.width / 2, r.top + Math.min(r.height / 2, 200));
    return { top: r.top, bottom: r.bottom, left: r.left, right: r.right, vh: innerHeight, vw: innerWidth, hit: !!(t && m.contains(t)) };
  });
}

test('many held emails leave the header and its gear on the first screen', async ({ page }) => {
  await page.setViewportSize({ width: 1200, height: 832 });
  await open(page, 25);
  const strip = await page.locator('#email-approvals-banner').boundingBox();
  expect(strip!.height).toBeLessThanOrEqual(832 * 0.45 + 1);
  // The drafts are all there, scrolled inside the strip.
  await expect(page.locator('#email-approvals-banner details')).toHaveCount(25);
  const gear = await page.locator('#settings-btn').boundingBox();
  expect(gear!.y + gear!.height).toBeLessThan(832);
  await page.locator('#settings-btn').click();
  await expect(page.locator('#settings-menu')).toHaveClass(/open/);
  const b = await menuBox(page);
  expect(b.hit).toBe(true);
  // The whole window under the page's own tab bar, and no gap at any edge.
  const bar = await page.evaluate(() => parseFloat(getComputedStyle(document.documentElement).getPropertyValue('--chrome-tab-h')) || 0);
  expect(Math.abs(b.top - bar)).toBeLessThanOrEqual(1);
  expect(b.left).toBe(0);
  expect(Math.abs(b.right - b.vw)).toBeLessThanOrEqual(1);
  expect(Math.abs(b.bottom - b.vh)).toBeLessThanOrEqual(1);
  await page.screenshot({ path: test.info().outputPath('settings-with-held-mail.png') });
});

test('a gear low in the window still opens the full page, and Back or Escape closes it', async ({ page }) => {
  await page.setViewportSize({ width: 1200, height: 832 });
  await open(page, 1);
  // Push the header to the bottom edge, as any tall strip above it would.
  await page.evaluate(() => {
    const d = document.createElement('div'); d.style.height = (innerHeight - 70) + 'px';
    const h = document.querySelector('.header-row')!; h.parentNode!.insertBefore(d, h); scrollTo(0, 0);
  });
  const menu = page.locator('#settings-menu');
  await page.locator('#settings-btn').click();
  const b = await menuBox(page);
  expect(b.bottom - b.top).toBeGreaterThan(b.vh * 0.9);
  expect(b.hit).toBe(true);
  await page.locator('.settings-sidebar-back').click();
  await expect(menu).not.toHaveClass(/open/);
  await page.locator('#settings-btn').click();
  await page.keyboard.press('Escape');
  await expect(menu).not.toHaveClass(/open/);
});

test('on a phone Settings fills the screen with its tabs and a way out on the first row', async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 812 });
  await open(page, 1);
  await page.evaluate(() => (window as any).toggleSettings());
  const b = await menuBox(page);
  expect(b.left).toBe(0);
  expect(Math.abs(b.right - b.vw)).toBeLessThanOrEqual(1);
  expect(b.bottom - b.top).toBeGreaterThan(b.vh * 0.9);
  for (const tab of ['General', 'Workers', 'Notifications', 'Connections', 'Account']) {
    const t = page.locator('#settings-tabs').getByRole('button', { name: tab, exact: true });
    await t.click();
    await expect(t).toHaveClass(/active/);
    await expect(page.locator('#settings-close')).toBeInViewport({ ratio: 1 });   // pinned while the strip scrolls
  }
  await page.screenshot({ path: test.info().outputPath('settings-phone.png') });
  await page.locator('#settings-close').click();
  await expect(page.locator('#settings-menu')).not.toHaveClass(/open/);
});

test('Settings opened with a worker on screen covers the worker, and its sections use the full width', async ({ page }) => {
  await open(page, 1);
  await page.evaluate(() => { document.getElementById('peek-overlay')!.removeAttribute('hidden'); document.getElementById('peek-overlay')!.classList.add('active'); (window as any).toggleSettings(); });
  const b = await menuBox(page);
  expect(b.hit).toBe(true);
  const gap = await page.evaluate(() => { const c = document.getElementById('settings-content')!.getBoundingClientRect(), p = document.querySelector('.settings-tab-panel.active')!.getBoundingClientRect(); return { left: p.left - c.left, right: innerWidth - p.right }; });
  expect(gap.left).toBe(0);
  expect(gap.right).toBeLessThanOrEqual(16);   // a scrollbar at most
});
