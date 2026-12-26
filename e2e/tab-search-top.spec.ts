import { test, expect } from '@playwright/test';

// The owner, 2026-12-26 (MSG-167646): "tab search results should be at the
// top". On the iPhone PWA the ⊞ at the end of the nav opened the tab list as a
// sheet pinned to the BOTTOM of the screen, so the filter and its matches sat
// at the far end from the button that opened them. The sheet now hangs from
// under the ⊞ with the filter as its first row, and a query's best match leads.
test.use({ serviceWorkers: 'block' });

async function openGlobalTabList(page) {
  // Walkthrough suppression, as in tab-customizer.spec.ts (AMUX-4986).
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).toggleTabCustomizer === 'function', { timeout: 20000 });
  await page.locator('.tab-customize-wrap button[onclick*="toggleTabCustomizer"]').click();
  await expect(page.locator('#tab-customizer-menu')).toBeVisible();
}

// Visible rows in the order a person sees them (top to bottom).
async function visibleRows(page) {
  return page.locator('#tab-customizer-menu .tab-customizer-item[data-tab-id]').evaluateAll(els =>
    els.filter(el => getComputedStyle(el).display !== 'none')
      .map(el => { const r = el.getBoundingClientRect(); return { label: (el.textContent || '').trim(), top: r.top, bottom: r.bottom }; })
      .sort((a, b) => a.top - b.top));
}

test('a tab search puts the input and its first result at the top, under the ⊞', async ({ page }, info) => {
  await openGlobalTabList(page);
  const vp = page.viewportSize()!;
  const btn = await page.locator('.tab-customize-wrap button[onclick*="toggleTabCustomizer"]').boundingBox();
  const input = page.locator('#tab-cust-search');
  await expect(input).toBeVisible();
  await input.fill('metr');

  const ib = (await input.boundingBox())!;
  const rows = await visibleRows(page);
  expect(rows.length, 'no tab matched "metr"').toBeGreaterThan(0);
  const first = rows[0];
  expect(first.label.toLowerCase(), 'the first result does not match the query').toContain('metr');
  // The first result sits directly under the filter header (the input and its
  // All toggle): nothing else (Your view…, a preset) is between them.
  const hb = (await page.locator('#tab-customizer-menu .tab-cust-search-wrap').boundingBox())!;
  expect(first.top, 'the first result is above the input').toBeGreaterThanOrEqual(hb.y + hb.height - 1);
  expect(first.top - (hb.y + hb.height), 'something sits between the filter and the first result').toBeLessThan(24);

  if (vp.width <= 600) {
    // The owner's case: the upper part of the screen, below the ⊞ that opened it.
    expect(ib.y, `the search input is in the lower part of the screen (y=${ib.y}, vh=${vp.height})`).toBeLessThan(vp.height * 0.4);
    expect(first.bottom, `the first result is in the lower part of the screen (bottom=${first.bottom}, vh=${vp.height})`).toBeLessThan(vp.height * 0.5);
    expect(ib.y, 'the sheet covers the ⊞ that opened it').toBeGreaterThanOrEqual(btn!.y + btn!.height - 1);
  }
  await page.screenshot({ path: `../test-results/tab-search-top-${info.project.name}.png` });
});

test('matching tabs lead, and a label that starts with the query leads one that only contains it', async ({ page }) => {
  await openGlobalTabList(page);
  // Pick a letter that gives both kinds of match from the tabs this build has.
  const labels: string[] = await page.locator('#tab-customizer-menu .tab-customizer-item[data-tab-id]')
    .evaluateAll(els => els.map(el => (el.textContent || '').trim().toLowerCase()));
  const q = 'abcdefghilmnoprstuw'.split('').find(c =>
    labels.some(l => l.startsWith(c)) && labels.some(l => !l.startsWith(c) && l.includes(c)));
  expect(q, `no letter gives both a prefix and a contains match among ${labels.join(', ')}`).toBeTruthy();
  await page.locator('#tab-cust-search').fill(q!);
  const rows = await visibleRows(page);
  expect(rows.every(r => r.label.toLowerCase().includes(q!)), 'a non-matching tab is still listed').toBe(true);
  const kinds = rows.map(r => r.label.toLowerCase().startsWith(q!) ? 'prefix' : 'contains');
  const firstContains = kinds.indexOf('contains');
  expect(kinds.lastIndexOf('prefix') < firstContains || firstContains === -1,
    `a contains-only match is listed above a prefix match for "${q}": ${rows.map(r => r.label).join(', ')}`).toBe(true);
  // Clearing the query brings every tab back in its saved order.
  await page.locator('#tab-cust-search').fill('');
  expect((await visibleRows(page)).length).toBe(labels.length);
  await expect(page.locator('#tab-customizer-menu .tab-cust-view')).toBeVisible();
});
