// UI font picker (owner, 2026-10-14: "allow me to swap between: Geist, inter and
// IBM plex sans"). IBM Plex Sans became amux's default face with the brand
// (amux.io/brand, 2026-12-12), so the picker's first option is Plex and System
// joined Geist and Inter as choices. Settings > Device > Appearance > Font. The
// face must actually load (a silent fallback reads as a setting that does
// nothing), apply to controls as well as text, and survive a reload.
import { test, expect } from './fixtures';

const face = (page, family: string) => page.evaluate(async (family) => {
  await document.fonts.load('400 14px "' + family + '"');
  return {
    loaded: document.fonts.check('400 14px "' + family + '"') && [...document.fonts].some(f => f.family.replace(/"/g, '') === family && f.status === 'loaded'),
    body: getComputedStyle(document.body).fontFamily,
    control: getComputedStyle(document.querySelector('#settings-font-select')!).fontFamily,
  };
}, family);

test('the font picker loads each face, applies it to controls, and persists', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).saveUiFont === 'function');
  await page.locator('#settings-btn').click();
  await page.locator('#settings-menu [data-stab="device"]:visible').first().click();
  const select = page.locator('#settings-font-select');
  await expect(select).toBeVisible();
  await expect(select).toHaveValue('');
  const def = await face(page, 'Inter');
  expect(def.loaded, 'Inter loaded by default').toBe(true);
  expect(def.body.replace(/"/g, '')).toMatch(/^Inter/);
  for (const [value, family] of [['geist', 'Geist'], ['plex', 'IBM Plex Sans']]) {
    await select.selectOption(value);
    const r = await face(page, family);
    expect(r.loaded, family + ' loaded').toBe(true);
    expect(r.body.replace(/"/g, '')).toMatch(new RegExp('^' + family));
    expect(r.control.replace(/"/g, ''), 'controls inherit the font').toMatch(new RegExp('^' + family));
  }
  await select.selectOption('system');
  expect((await face(page, 'Inter')).body.replace(/"/g, '')).not.toMatch(/^Inter/);
  await select.selectOption('plex');
  // Settings puts its address on the page a moment after it opens; the reload needs it there.
  await expect.poll(() => page.evaluate(() => location.hash)).toBe('#settings=device');
  await page.reload();
  await page.waitForFunction(() => typeof (window as any).saveUiFont === 'function');
  expect(await page.evaluate(() => document.documentElement.dataset.font)).toBe('plex');
  // Settings is a place with an address, so the reload is back on this pane.
  await expect(page.locator('#settings-font-select')).toBeVisible();
  await expect(page.locator('#settings-font-select')).toHaveValue('plex');
  await page.locator('#settings-font-select').selectOption('');
  expect(await page.evaluate(() => [document.documentElement.dataset.font ?? null, localStorage.getItem('amux_font')])).toEqual([null, null]);
  expect((await face(page, 'Inter')).body.replace(/"/g, '')).toMatch(/^Inter/);
});

test('a device that chose Plex keeps Plex now that Inter is the default', async ({ page }) => {
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); if (!sessionStorage.getItem('seeded')) { localStorage.setItem('amux_font', 'plex'); sessionStorage.setItem('seeded', '1'); } });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).saveUiFont === 'function');
  expect(await page.evaluate(() => [document.documentElement.dataset.font ?? null, localStorage.getItem('amux_font')])).toEqual(['plex', 'plex']);
  expect(await page.evaluate(() => getComputedStyle(document.body).fontFamily.replace(/"/g, ''))).toMatch(/^IBM Plex Sans/);
});
