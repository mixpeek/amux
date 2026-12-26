import { test, expect } from './fixtures';

// Owner, 2026-12-26 3:19 PM, iPhone app screenshot with two arrows: an empty
// band between the clock and the worker header, and another under the
// composer down to the screen edge. The same report on 2026-12-22 landed a
// 20px composer rule (242c70347) that never applied in the app.
//
// Measured from the device (peek-inset-report, AmuxApp/12005, 375x812, insets
// 50/34): the composer bar padded 34px because the app was marked
// body.safari-tab (an iPhone user agent with no navigator.standalone), and the
// header began 6px below the inset with a 44px title row whose badges sat 12px
// lower still.
//
// Chromium has no notch, so the served stylesheets get the device's insets
// substituted for env(). Everything else is the shipped page.
const TOP = 50, BOTTOM = 34;
// A full page load on a loaded host; the geometry checks themselves are instant.
test.describe.configure({ timeout: 180_000 });
const APP_UA = 'Mozilla/5.0 (iPhone; CPU iPhone OS 18_7 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148 AmuxApp/12005';
const SAFARI_UA = 'Mozilla/5.0 (iPhone; CPU iPhone OS 18_7 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.7 Mobile/15E148 Safari/604.1';

async function openOnPhone(page, ua: string) {
  await page.setViewportSize({ width: 375, height: 812 });
  await page.addInitScript((u) => {
    Object.defineProperty(navigator, 'userAgent', { get: () => u });
    localStorage.setItem('amux_walkthrough_done', '1');
  }, ua);
  await page.route(/\/app\.css(\?|$)/, async (route) => {
    // route.fetch can drop a connection on a loaded host (the run's
    // e2e_node_drops_connections note); a page without the substitution
    // would measure a flat screen, so retry rather than continue.
    let r;
    for (let i = 0; ; i++) {
      try { r = await route.fetch(); break; } catch (e) { if (i >= 3) throw e; }
    }
    const body = (await r.text())
      .replace(/env\(\s*safe-area-inset-top\s*(,[^)]*)?\)/g, TOP + 'px')
      .replace(/env\(\s*safe-area-inset-bottom\s*(,[^)]*)?\)/g, BOTTOM + 'px');
    await route.fulfill({ response: r, body });
  });
  // domcontentloaded: the geometry needs the page's own CSS and app.js, not
  // every CDN script the load event waits on.
  await page.goto('/', { waitUntil: 'domcontentloaded' });
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function', { timeout: 20000 });
  await page.evaluate(() => (window as any).openPeek('e2e-probe'));
  await page.waitForSelector('#peek-overlay', { state: 'visible', timeout: 15000 });
  return page.evaluate(() => {
    const ov = document.getElementById('peek-overlay')!;
    const bar = ov.querySelector('.peek-cmd-bar')!;
    const row = document.getElementById('peek-title-row')!;
    const back = row.querySelector('.nav-back-btn') as HTMLElement;
    // The worker's name: the first thing a reader sees in the header. (The
    // model badge is an empty pill on a probe worker, so its top says nothing.)
    const title = document.getElementById('peek-title')!.getBoundingClientRect();
    return {
      safariTab: document.body.classList.contains('safari-tab'),
      barPad: parseFloat(getComputedStyle(bar).paddingBottom),
      inputBottom: document.getElementById('peek-cmd-input')!.getBoundingClientRect().bottom,
      rowTop: row.getBoundingClientRect().top,
      titleTop: title.top,
      backH: back && !back.hidden ? back.getBoundingClientRect().height : 44,
      innerHeight: window.innerHeight,
    };
  });
}

test('the iOS app: header right under the status bar, composer right above the home indicator', async ({ page }) => {
  const g = await openOnPhone(page, APP_UA);
  expect(g.safariTab, 'the iOS app is not a Safari tab').toBe(false);
  expect(g.barPad, 'the composer pads just clear of the home indicator, not the whole inset').toBeLessThanOrEqual(24);
  expect(g.barPad).toBeGreaterThanOrEqual(16);
  expect(g.innerHeight - g.inputBottom, 'no empty band under the composer').toBeLessThanOrEqual(26);
  expect(g.rowTop, 'the header starts at the status bar inset').toBeLessThanOrEqual(TOP + 1);
  // Before: 19px (6px padding, then the name centred in a 44px row). After: 7.5.
  expect(g.titleTop - TOP, 'no empty band above the header').toBeLessThanOrEqual(10);
  expect(g.backH, 'Back keeps its 44px tap target').toBeGreaterThanOrEqual(44);
});

test('Safari in a tab still keeps the composer clear of its toolbar', async ({ page }) => {
  const g = await openOnPhone(page, SAFARI_UA);
  expect(g.safariTab).toBe(true);
  expect(g.barPad).toBeGreaterThanOrEqual(BOTTOM);
});
