import { test, expect } from './fixtures';

// Owner, 2026-12-11, a phone screenshot: the bottom audio player ("Building
// Ind...", 8:13 / 21:22) sat over the end of a worker's chat in peek, with the
// note "this should push everything above it so that doesn't overlap". The
// bar is fixed to the bottom edge; while it shows it publishes its height as
// --audio-bar-h and the page, the peek overlay and the full-height views stop
// above it (app.js _abPublishHeight, app.css).

test('the audio player pushes the peek and the page up instead of covering them', async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 667 });
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function', { timeout: 20000 });
  await page.evaluate(() => (window as any).openPeek('e2e-probe'));
  await page.waitForSelector('#peek-overlay', { state: 'visible', timeout: 15000 });

  const geo = () => page.evaluate(() => {
    const bar = document.getElementById('amux-audio-bar')!.getBoundingClientRect();
    const peek = document.getElementById('peek-overlay')!.getBoundingClientRect();
    return {
      barTop: bar.top, barH: bar.height, peekBottom: peek.bottom,
      varH: getComputedStyle(document.documentElement).getPropertyValue('--audio-bar-h').trim(),
      on: document.documentElement.classList.contains('audio-bar-on'),
      bodyPad: parseFloat(getComputedStyle(document.body).paddingBottom),
    };
  });
  const before = await geo();
  expect(before.on).toBe(false);

  // Show the bar the way the player does (its class), without needing audio.
  await page.evaluate(() => document.getElementById('amux-audio-bar')!.classList.add('visible'));
  await expect.poll(async () => (await geo()).on).toBe(true);
  const shown = await geo();
  expect(shown.barH).toBeGreaterThan(30);
  expect(shown.varH).toBe(Math.ceil(shown.barH) + 'px');
  expect(shown.peekBottom, 'the peek ends where the bar begins').toBeLessThanOrEqual(shown.barTop + 1);
  expect(shown.bodyPad).toBeGreaterThanOrEqual(before.bodyPad + shown.barH - 1);

  // Closed: the room is given back.
  await page.evaluate(() => document.getElementById('amux-audio-bar')!.classList.remove('visible'));
  await expect.poll(async () => (await geo()).varH).toBe('0px');
  const closed = await geo();
  expect(closed.on).toBe(false);
  expect(closed.peekBottom).toBeGreaterThan(shown.peekBottom);
});
