import { test, expect } from '@playwright/test';

// BLOCK THE SERVICE WORKER (AF-46). Nothing here tests offline behaviour, but
// sw.js reloads the page on `controllerchange` (app.js:24253) as soon as a
// freshly-registered worker claims the client — which, on the clean profile
// each project now gets, happens right where these tests call page.evaluate.
// The result was "Execution context was destroyed, most likely because of a
// navigation" on a spec about CSS geometry: a red that says nothing about the
// menu it is guarding. sw-offline-notice.spec.ts owns the worker's real behaviour.
test.use({ serviceWorkers: 'block' });

// The owner, 2026-08-13: "I still can't view the tabs when I click the box which was
// historically a drop-down list of all the tabs." The ⊞ button (#peek-tab-customize)
// opens #peek-tab-customizer-menu — the show/hide/reorder list of every worker tab.
// A bottom-sheet fix shipped the same day and he still could not see it, so this
// asserts what a USER can see (geometry on screen), never that the element exists.
//
// The customizer is static markup, so it needs a visible overlay, not a live worker —
// openPeek() is called directly rather than seeding a session the harness has none of.
async function openPeek(page) {
  // SUPPRESS THE WALKTHROUGH (AMUX-4986). `_wtMaybeStart` opens it 1500ms
  // after load when `sessions.length === 0` and this key is unset. Every CI
  // project gets an isolated server with a clean home and therefore NO
  // workers, so that is the normal state there and never the normal state on
  // a dev box with a live fleet — which is why this passed locally and died
  // in CI. The tooltip covers the button and `locator.click` retries against
  // it until the entire test budget is gone.
  //
  // Verbatim from the e2e-shards(4) trace on b08e1802:
  //   locator.click: Test timeout of 90000ms exceeded
  //     - <div id="wt-tooltip">…</div> intercepts pointer events
  //
  // Reproduced locally by stubbing /api/sessions to [] and waiting past
  // 1500ms; fixed by this line, same probe, 3 passed.
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function', { timeout: 20000 });
  await page.evaluate(() => (window as any).openPeek('e2e-probe'));
  await page.waitForSelector('#peek-overlay', { state: 'visible', timeout: 15000 });
}

test('the tab customizer opens and its rows are visible on screen', async ({ page }, info) => {
  await openPeek(page);
  const btn = page.locator('#peek-tab-customize');
  await expect(btn, 'the ⊞ button itself is missing').toBeVisible();
  await btn.click();

  const menu = page.locator('#peek-tab-customizer-menu');
  await expect(menu, 'menu did not become visible').toBeVisible();

  const vp = page.viewportSize()!;
  const box = await menu.boundingBox();
  expect(box, 'menu has no layout box').not.toBeNull();
  expect(box!.height, 'menu rendered with zero height').toBeGreaterThan(20);
  expect(box!.width, 'menu rendered with zero width').toBeGreaterThan(40);
  // On screen, not merely in the DOM — this is the actual complaint.
  expect(box!.y + box!.height, `menu is above the fold (y=${box!.y})`).toBeGreaterThan(0);
  expect(box!.y, `menu starts below the fold (y=${box!.y}, vh=${vp.height})`).toBeLessThan(vp.height);
  expect(box!.x + box!.width, 'menu is off-screen left').toBeGreaterThan(0);
  expect(box!.x, 'menu is off-screen right').toBeLessThan(vp.width);

  const items = menu.locator('.tab-customizer-item');
  expect(await items.count(), 'menu lists no tabs').toBeGreaterThan(3);
  const row = items.nth(1);
  await expect(row, 'a tab row is not visible').toBeVisible();
  const ib = await row.boundingBox();
  expect(ib!.height, 'a tab row has zero height').toBeGreaterThan(10);
  expect(ib!.y + ib!.height, 'first tab row is above the viewport').toBeGreaterThan(0);
  expect(ib!.y, 'first tab row is below the viewport').toBeLessThan(vp.height);

  await page.screenshot({ path: `../test-results/tabcust-${info.project.name}.png` });
});

// THE BUTTON HAS TO BE ON SCREEN BEFORE ANY OF THE ABOVE MATTERS (AF-45,
// 2026-09-04). Every assertion in this file, including the geometry ones written
// specifically to catch "correctly positioned off-screen", runs AFTER
// `btn.click()` — and Playwright scrolls an element into view before clicking
// it. So the whole file tested a path a user cannot take, and passed on three
// targets for three weeks while the button sat 590px past the right edge of a
// scroller with no visible scrollbar.
//
// Measured on the shipped build before the fix: strip scrollWidth 1025 against a
// 393px iPhone 15 viewport, ⊞ at left=983; Chromium 375 gave left=943 out of 985.
// Nine of sixteen tabs were off-screen with it.
//
// THE ASSERTION IS "NO SCROLLING HAPPENED", not "the box is on screen". Reading
// the rect after a click would pass on the broken build, since the click is what
// puts it there. It is read before anything touches the page, and the strip's
// scrollLeft is asserted to still be 0 so the cell cannot be satisfied by a
// scroll some earlier line performed.
test('the customizer button is reachable without scrolling the tab strip', async ({ page }) => {
  await openPeek(page);
  const vp = page.viewportSize()!;

  const strip = page.locator('.peek-tabs');
  expect(await strip.evaluate((e: Element) => (e as HTMLElement).scrollLeft),
         'the strip was already scrolled; this cell measures the resting state').toBe(0);

  const box = await page.locator('#peek-tab-customize').boundingBox();
  expect(box, 'the ⊞ button has no layout box').not.toBeNull();
  expect(box!.x, `⊞ starts past the right edge (x=${box!.x}, vw=${vp.width}) — a user has `
       + `to discover that a scrollbar-less strip pans horizontally and drag it there`)
    .toBeLessThan(vp.width);
  expect(box!.x + box!.width, `⊞ ends off-screen left (x=${box!.x})`).toBeGreaterThan(0);

  // The 44px floor this repo already requires, asserted on the RESTING rect
  // rather than the scrolled-into-view one the click above would produce.
  expect(box!.width, `⊞ is ${box!.width}px wide, under the 44px mobile floor`)
    .toBeGreaterThanOrEqual(vp.width <= 600 ? 44 : 16);

  // CONTROL: the strip really does overflow here, so the cell above is not
  // passing because there was nothing to scroll. Without this, a future change
  // that removed nine tabs would make the assertion vacuous and still green.
  const overflow = await strip.evaluate((e: Element) =>
    (e as HTMLElement).scrollWidth - (e as HTMLElement).clientWidth);
  if (vp.width <= 600) {
    expect(overflow, 'the strip no longer overflows on mobile, so this cell proves nothing')
      .toBeGreaterThan(100);
  }
});

// THE GLOBAL customizer, which the test above does NOT cover. There are three
// menus sharing the .tab-customizer-menu class (index.html:499, :1948, :2199)
// and the peek one is only the second. The owner's words — "a drop-down list of ALL
// the tabs" — describe the main nav (Sessions/Board/Cost/.../Terminal/MCP)
// better than the per-worker one, and the mobile bottom-sheet fix was written
// against a CSS comment that names the global menu as the clipped case:
// position:absolute under a bar with overflow-x:auto. Verifying one menu and
// reporting "the tab customizer works" is how the wrong control gets cleared.
test('the GLOBAL tab customizer opens and its rows are visible on screen', async ({ page }, info) => {
  // Same walkthrough suppression as openPeek (AMUX-4986): CI's empty fleet
  // opens #wt-overlay over this button too, and the click retries until timeout.
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).toggleTabCustomizer === 'function',
                             { timeout: 20000 });

  const btn = page.locator('.tab-customize-wrap button[onclick*="toggleTabCustomizer"]');
  await expect(btn, 'the global ⊞ button itself is missing').toBeVisible();
  await btn.click();

  const menu = page.locator('#tab-customizer-menu');
  await expect(menu, 'global menu did not become visible').toBeVisible();

  const vp = page.viewportSize()!;
  const box = await menu.boundingBox();
  expect(box, 'global menu has no layout box').not.toBeNull();
  expect(box!.height, 'global menu rendered with zero height').toBeGreaterThan(20);
  expect(box!.width, 'global menu rendered with zero width').toBeGreaterThan(40);
  expect(box!.y + box!.height, `global menu is above the fold (y=${box!.y})`).toBeGreaterThan(0);
  expect(box!.y, `global menu starts below the fold (y=${box!.y}, vh=${vp.height})`).toBeLessThan(vp.height);
  expect(box!.x + box!.width, 'global menu is off-screen left').toBeGreaterThan(0);
  expect(box!.x, 'global menu is off-screen right').toBeLessThan(vp.width);

  // Not merely on-screen: NOT CLIPPED by an ancestor's overflow. A menu that
  // drops out of an overflow:auto bar has a correct boundingBox and is
  // invisible to the user, which is exactly the reported symptom — so the box
  // checks above cannot catch it and this one has to.
  const clipped = await menu.evaluate((el: Element) => {
    const r = el.getBoundingClientRect();
    for (let p = el.parentElement; p; p = p.parentElement) {
      const s = getComputedStyle(p);
      if (s.overflow === 'visible' && s.overflowX === 'visible' && s.overflowY === 'visible') continue;
      if (getComputedStyle(el).position === 'fixed') continue; // fixed escapes non-transformed ancestors
      const pr = p.getBoundingClientRect();
      if (r.bottom > pr.bottom + 1 || r.top < pr.top - 1)
        return `${p.tagName}.${p.className} clips it (menu ${r.top}-${r.bottom} vs parent ${pr.top}-${pr.bottom})`;
    }
    return null;
  });
  expect(clipped, `global menu is clipped by an overflow ancestor: ${clipped}`).toBeNull();

  const items = menu.locator('.tab-customizer-item');
  expect(await items.count(), 'global menu lists no tabs').toBeGreaterThan(3);
  const row = items.nth(1);
  await expect(row, 'a global tab row is not visible').toBeVisible();
  const ib = await row.boundingBox();
  expect(ib!.height, 'a global tab row has zero height').toBeGreaterThan(10);
  expect(ib!.y + ib!.height, 'first global tab row is above the viewport').toBeGreaterThan(0);
  expect(ib!.y, 'first global tab row is below the viewport').toBeLessThan(vp.height);

  await page.screenshot({ path: `../test-results/tabcust-global-${info.project.name}.png` });
});

// DASHBOARD ZOOM (owner, 2026-09-26: "i click this it doesnt appear"). The
// desktop zoom setting puts CSS `zoom` on <html>, and an inline left/top on the
// fixed menu is multiplied by it while the button's rect is not. At 120% the
// menu drew at x=1333 in a 1280px window, which is exactly what his
// tabcust-geo beacons recorded. Every test above runs at 100%, where the two
// coordinate systems coincide, so none of them could see it. Touch devices
// scale font-size instead of zoom, so this only applies with a fine pointer.
for (const zoom of [90, 120, 150]) {
  test(`the tab customizer hangs under its button at ${zoom}% dashboard zoom`, async ({ page }) => {
    const coarse = await page.evaluate(() => matchMedia('(pointer: coarse)').matches);
    test.skip(coarse, 'touch devices scale font-size, not CSS zoom');
    const vp = page.viewportSize()!;
    test.skip(vp.width <= 600, 'the phone layout is a bottom sheet with no anchor');
    await page.addInitScript(z => localStorage.setItem('amux_zoom', String(z)), zoom);
    await openPeek(page);
    await page.locator('#peek-tab-customize').click();
    await expect(page.locator('#peek-tab-customizer-menu')).toBeVisible();
    const g = await page.evaluate(() => {
      const b = document.getElementById('peek-tab-customize')!.getBoundingClientRect();
      const m = document.getElementById('peek-tab-customizer-menu')!.getBoundingClientRect();
      return { b: [b.left, b.top, b.right, b.bottom], m: [m.left, m.top, m.right, m.bottom], vw: innerWidth, vh: innerHeight };
    });
    const [ml, mt, mr] = g.m;
    expect(ml, `menu off-screen left: ${JSON.stringify(g)}`).toBeGreaterThanOrEqual(0);
    expect(mr, `menu off-screen right: ${JSON.stringify(g)}`).toBeLessThanOrEqual(g.vw);
    expect(mt, `menu below the fold: ${JSON.stringify(g)}`).toBeLessThan(g.vh);
    // Same presentation as the worker-list ⊞: right edge under the button's.
    expect(Math.abs(mr - g.b[2]), `menu not aligned under ⊞: ${JSON.stringify(g)}`).toBeLessThan(6);
    expect(Math.abs(mt - g.b[3]), `menu not directly under ⊞: ${JSON.stringify(g)}`).toBeLessThan(12);
  });
}

// The owner, 2026-12-12: "add an X to these tab list drop downs on home and worker
// details page". Both lists close from their own X, and reopen from the ⊞ after.
test('an X closes the worker tab list and the home tab list', async ({ page }) => {
  await openPeek(page);
  const peekMenu = page.locator('#peek-tab-customizer-menu');
  await page.locator('#peek-tab-customize').click();
  await expect(peekMenu).toBeVisible();
  await peekMenu.getByRole('button', { name: 'Close tab list' }).click();
  await expect(peekMenu, 'the X left the worker tab list open').toBeHidden();
  await page.locator('#peek-tab-customize').click();
  await expect(peekMenu, 'the ⊞ did not reopen the list after the X').toBeVisible();
  await peekMenu.getByRole('button', { name: 'Close tab list' }).click();
  await expect(peekMenu).toBeHidden();

  await page.evaluate(() => (window as any).closePeek && (window as any).closePeek());
  const homeBtn = page.locator('.tab-customize-wrap > .tab-customize-btn');
  const homeMenu = page.locator('#tab-customizer-menu');
  await homeBtn.click();
  await expect(homeMenu).toBeVisible();
  await homeMenu.getByRole('button', { name: 'Close tab list' }).click();
  await expect(homeMenu, 'the X left the home tab list open').toBeHidden();
  await homeBtn.click();
  await expect(homeMenu, 'the ⊞ did not reopen the list after the X').toBeVisible();
});
