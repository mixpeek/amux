// A dashboard page shown inside another one (a split's Files pane) has no tab of
// its own. It read itself as the page's tab: a Files pane that started before the
// page had saved its address put its folder there, and the page left its worker
// for the folder (red on main's CI as split-pane.spec.ts, 2026-12-19). When the
// address was already saved it added a tab to the bar instead.
import { test, expect } from './fixtures';

const W = 'embed-w';
for (const saved of [false, true])
  test(`a Files pane leaves the page's tab alone when its address is ${saved ? 'saved' : 'not saved yet'}`, async ({ page }) => {
    await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: [{ name: W, running: true, status: 'idle', dir: '/tmp' }] }));
    await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
    await page.goto('/');
    await page.waitForFunction(() => typeof (window as any).openPeek === 'function');
    await page.evaluate(n => (window as any).openPeek(n), W);
    const state = () => page.evaluate(() => ({
      worker: (0, eval)('peekSession'), hash: location.hash, tabs: (0, eval)('_chromeTabs.length'),
      addresses: Object.entries(localStorage).filter(([k]) => k.startsWith('amux_chrome_tab_view:')).map(([, v]) => v),
    }));
    await expect.poll(async () => (await state()).addresses).toEqual(['#peek=' + W]);
    const tabs = (await state()).tabs;
    await page.evaluate(keep => {
      if (!keep) Object.keys(localStorage).filter(k => k.startsWith('amux_chrome_tab_view:')).forEach(k => localStorage.removeItem(k));
      const f = document.createElement('iframe');
      f.id = 'pane'; f.src = (window as any)._peekSplitSrc('files');
      document.body.appendChild(f);
    }, saved);
    await page.frameLocator('#pane').locator('#files-breadcrumb').waitFor({ state: 'attached' });
    await page.waitForTimeout(2500);   // both pages save their address every second
    expect(await state()).toEqual({ worker: W, hash: '#peek=' + W, tabs, addresses: saved ? ['#peek=' + W] : [] });
    await expect(page.locator('#peek-overlay')).toHaveCSS('opacity', '1');
  });
