// Cmd+K on a phone (owner, 2026-12-11). A phone has no Cmd+K, so the palette
// opens from the 🔍 in the top bar (still one row), from a pull down on the top
// bar, and from holding +. It is a full-screen sheet with the search box at the
// bottom, results stacking up above it, rows at least 44px with their kind,
// recent items before typing, a mic, and a swipe down closes it. Desktop keeps
// the centred palette and no 🔍 (owner, 2026-10-20).
import { test, expect, Page } from './fixtures';

const box = (page: Page, sel: string) => page.locator(sel).first().boundingBox();

async function boot(page: Page) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/', { waitUntil: 'domcontentloaded' });
  await page.waitForFunction("typeof openCmdk === 'function' && typeof _cmdkMobileWire === 'function'");
  await expect(page.locator('#add-btn')).toBeVisible();
  // A recent pick, so the empty sheet has a Recent section to show.
  // _NAV is a script-level const, not a window property: set it by name.
  await page.evaluate("_NAV.usage = { 'card:E2E-CMDK-1': [3, Date.now(), 'Seeded recent card'] }; _NAV.loadedAt = Date.now();");
}

// Touch gestures, dispatched as the browser would (works in Chromium and WebKit).
async function swipe(page: Page, sel: string, dy: number) {
  await page.evaluate(([sel, dy]) => {
    const el = document.querySelector(sel as string)!;
    const r = el.getBoundingClientRect(), x = r.left + r.width / 2, y = r.top + Math.min(20, r.height / 2);
    const ev = (type: string, cy: number) => {
      const e = new Event(type, { bubbles: true, cancelable: true }) as any;
      const t = [{ clientX: x, clientY: cy, target: el }];
      Object.defineProperty(e, 'touches', { value: type === 'touchend' ? [] : t });
      Object.defineProperty(e, 'changedTouches', { value: t });
      el.dispatchEvent(e);
    };
    ev('touchstart', y); ev('touchmove', y + (dy as number) / 2); ev('touchend', y + (dy as number));
  }, [sel, dy] as const);
}

const open = (page: Page) => page.locator('#cmdk-overlay.active');

test('phone: the 🔍 sits in the one top row and opens a full-screen sheet, search box at the bottom', async ({ page }) => {
  const vp = page.viewportSize()!;
  test.skip(vp.width > 600, 'phone layout');
  await boot(page);
  // The bar's 🔍 shows on a page without a search field of its own
  // (e2e/mobile-app-bar.spec.ts); Calendar has none.
  await page.evaluate("switchView('calendar')");
  await expect(page.locator('#cmdk-btn')).toBeVisible();
  const bar = (await box(page, '.header-row'))!;
  expect(bar.height, 'the top bar is still one row').toBeLessThanOrEqual(64);
  const btn = (await box(page, '#cmdk-btn'))!;
  expect(btn.width).toBeGreaterThanOrEqual(44);
  expect(btn.height).toBeGreaterThanOrEqual(44);
  const mid = btn.y + btn.height / 2;
  expect(mid, 'the 🔍 is in the top row').toBeGreaterThanOrEqual(bar.y);
  expect(mid, 'the 🔍 is in the top row').toBeLessThanOrEqual(bar.y + bar.height);
  expect(btn.x + btn.width, 'the 🔍 fits on screen').toBeLessThanOrEqual(vp.width);

  await page.locator('#cmdk-btn').click();
  await expect(open(page)).toBeVisible();
  const sheet = (await box(page, '.modal.cmdk'))!;
  expect(sheet.width, 'full width').toBeGreaterThanOrEqual(vp.width - 1);
  // Full height: the shared dialog viewport once capped it 40px short of the screen.
  expect(sheet.y + sheet.height, 'the sheet reaches the bottom of the screen').toBeGreaterThanOrEqual(vp.height - 1);
  expect(sheet.y, 'and the top').toBeLessThanOrEqual(1);
  const input = (await box(page, '#cmdk-input'))!, list = (await box(page, '#cmdk-list'))!;
  expect(input.y + input.height, 'the search box is at the bottom').toBeGreaterThan(vp.height - 140);
  expect(list.y + list.height, 'results sit above the search box').toBeLessThanOrEqual(input.y + 1);
  expect(list.height, 'results get most of the sheet').toBeGreaterThan(vp.height * 0.5);
  const mic = (await box(page, '#cmdk-mic'))!;
  expect(mic.height).toBeGreaterThanOrEqual(44);
  expect(Math.abs((mic.y + mic.height / 2) - (input.y + input.height / 2)), 'the mic is beside the box').toBeLessThan(12);

  // Before typing: recent first, and every row 44px with its kind badge.
  await expect(page.locator('#cmdk-list .cmdk-section').first()).toHaveText(/Recent/i);
  await expect(page.locator('#cmdk-list .cmdk-row', { hasText: 'Seeded recent card' })).toBeVisible();
  const rows = page.locator('#cmdk-list .cmdk-row');
  // Read in one go: the list is drawn again as each source loads, and a row looked up
  // on its own can be replaced before its box is read.
  const drawn = await rows.evaluateAll(els => els.map(e => { const r = e.getBoundingClientRect(); return { h: r.height, bottom: r.bottom, kinds: e.querySelectorAll('.cmdk-kind').length }; }));
  expect(drawn.length).toBeGreaterThan(1);
  drawn.forEach((r, i) => {
    expect(r.h, 'row ' + i + ' is a 44px target').toBeGreaterThanOrEqual(44);
    expect(r.kinds, 'row ' + i + ' names its kind once').toBe(1);
  });
  // The rows stack up from the box: the last row ends just above it.
  expect(input.y - drawn[drawn.length - 1].bottom, 'results stack up from the search box').toBeLessThan(80);

  await swipe(page, '.cmdk-grab', 140);
  await expect(open(page)).toHaveCount(0);
});

test('phone: a pull down on the top bar opens it, and a short one does not', async ({ page }) => {
  test.skip(page.viewportSize()!.width > 600, 'phone layout');
  await boot(page);
  await swipe(page, '.header-row', 20);
  await expect(open(page)).toHaveCount(0);
  await swipe(page, '.header-row', 120);
  await expect(open(page)).toBeVisible();
  // A swipe that starts in scrolled results scrolls them instead of closing.
  await page.locator('#cmdk-list').evaluate(e => { e.scrollTop = 0; });
  await swipe(page, '.cmdk-grab', 30);
  await expect(open(page), 'a short swipe keeps it open').toBeVisible();
});

// Owner, 2026-12-26: "on mobile when I scroll from the top it opens up the search
// spotlight thing". Settings and the header's menus are inside the bar in the page,
// so their touches reached the bar's pull.
test('phone: scrolling down in Settings or a header menu does not open search', async ({ page }) => {
  test.skip(page.viewportSize()!.width > 600, 'phone layout');
  await boot(page);
  await page.locator('#settings-btn').click();
  await expect(page.locator('#settings-menu')).toHaveClass(/open/);
  for (const sel of ['#settings-content', '#settings-tabs', '#settings-menu .settings-tab-panel.active']) {
    await swipe(page, sel, 200);
    await expect(open(page), sel).toHaveCount(0);
  }
  await page.locator('#settings-close').click();
  await page.locator('#add-btn').click();
  await expect(page.locator('#add-menu')).toHaveClass(/open/);
  await swipe(page, '#add-menu', 200);
  await expect(open(page), 'the + menu').toHaveCount(0);
  // The bar itself still pulls.
  await swipe(page, '.header-row', 120);
  await expect(open(page)).toBeVisible();
});

test('phone: holding + opens search, and the + menu does not open with it', async ({ page }) => {
  test.skip(page.viewportSize()!.width > 600, 'phone layout');
  await boot(page);
  const add = page.locator('#add-btn');
  await add.dispatchEvent('pointerdown');
  await page.waitForTimeout(700);
  await add.dispatchEvent('pointerup');
  await add.dispatchEvent('click');
  await expect(open(page)).toBeVisible();
  await expect(page.locator('#add-menu')).not.toHaveClass(/open|show|active/);
  // A tap is still a tap: the + menu opens and search does not, even when the
  // hold's own click landed on the sheet instead of + (review F1).
  await page.evaluate("closeCmdk()");
  await page.waitForTimeout(700);
  await add.click();
  await expect(open(page)).toHaveCount(0);
  await expect(page.locator('#add-menu')).toHaveClass(/open/);
});

test('phone: /?search=1 (the home-screen shortcut) opens it', async ({ page }) => {
  test.skip(page.viewportSize()!.width > 600, 'phone layout');
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/?keep=1&search=1', { waitUntil: 'domcontentloaded' });
  await expect(open(page)).toBeVisible();
  expect(new URL(page.url()).search, 'only the flag is cleared, so a reload does not reopen it').toBe('?keep=1');
});

test('desktop: no 🔍 in the header, and the palette stays a centred dialog without the phone parts', async ({ page }) => {
  const vp = page.viewportSize()!;
  test.skip(vp.width <= 600, 'desktop layout');
  await boot(page);
  await expect(page.locator('#cmdk-btn')).toBeHidden();
  await page.evaluate("openCmdk()");
  await expect(open(page)).toBeVisible();
  await expect(page.locator('#cmdk-mic')).toBeHidden();
  await expect(page.locator('.cmdk-grab')).toBeHidden();
  const sheet = (await box(page, '.modal.cmdk'))!, input = (await box(page, '#cmdk-input'))!, list = (await box(page, '#cmdk-list'))!;
  expect(sheet.width).toBeLessThanOrEqual(641);
  expect(input.y, 'the search box is on top on desktop').toBeLessThan(list.y);
});
