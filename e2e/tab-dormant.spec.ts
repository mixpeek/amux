// The owner, 2026-12-09: "tabs should be more light weight". A tab hidden past
// _DORMANT_AFTER_MS closes its event stream and its periodic timers skip their
// ticks; timers marked _amuxWakeful keep running; showing the tab reopens the
// stream. The delay is shortened through localStorage for the test.
import { test, expect } from './fixtures';

const setHidden = (hidden: boolean) => {
  Object.defineProperty(document, 'hidden', { get: () => hidden, configurable: true });
  Object.defineProperty(document, 'visibilityState', { get: () => (hidden ? 'hidden' : 'visible'), configurable: true });
  document.dispatchEvent(new Event('visibilitychange'));
};

test('a hidden tab goes dormant, keeps wakeful timers, and wakes with its stream', async ({ page }) => {
  test.setTimeout(60_000);
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1');
    localStorage.setItem('amux_dormant_after_ms', '500');
  });
  await page.goto('/');
  await page.waitForFunction(() => (globalThis as any).eval('typeof _sse !== "undefined" && !!_sse'), null, { timeout: 30_000 });
  await page.evaluate(() => {
    const w = window as any;
    w.__ticks = 0; w.__wakeful = 0;
    setInterval(() => { w.__ticks++; }, 50);
    setInterval(w._amuxWakeful(() => { w.__wakeful++; }), 50);
  });
  await page.evaluate(setHidden, true);
  await page.waitForFunction(() => (window as any)._amuxDormant === true, null, { timeout: 5_000 });
  expect(await page.evaluate(() => (globalThis as any).eval('_sse'))).toBeNull();
  const before = await page.evaluate(() => ({ t: (window as any).__ticks, w: (window as any).__wakeful }));
  await page.waitForTimeout(600);
  const after = await page.evaluate(() => ({ t: (window as any).__ticks, w: (window as any).__wakeful }));
  expect(after.t).toBe(before.t);
  expect(after.w).toBeGreaterThan(before.w);

  await page.evaluate(setHidden, false);
  expect(await page.evaluate(() => (window as any)._amuxDormant)).toBe(false);
  await page.waitForFunction(() => (globalThis as any).eval('!!_sse'), null, { timeout: 10_000 });
  const woke = await page.evaluate(() => (window as any).__ticks);
  await page.waitForTimeout(300);
  expect(await page.evaluate(() => (window as any).__ticks)).toBeGreaterThan(woke);
});
