// The "X is typing" line on a worker's composer (owner, 2026-12-15): "there
// shouldn't be an X is typing if it's me typing ... also the X is typing should
// be above the input not beside it". Real server, real typing endpoint.
import { test, expect } from './fixtures';

test('your own typing from another tab never shows; someone else\'s shows above the input', async ({ page, request }) => {
  const worker = 'e2e-probe';
  await page.goto('/');
  await page.waitForFunction(() => !!(window as any)._AMUX_AUTH_TOKEN && typeof (window as any).openPeek === 'function', { timeout: 20000 });
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  await page.evaluate(w => (window as any).openPeek(w), worker);
  await page.waitForSelector('#peek-cmd-input', { state: 'visible', timeout: 15000 });
  const typing = (who: string | null, active = true) => request.post(`/api/sessions/${worker}/typing`, {
    headers: { Authorization: 'Bearer ' + token, ...(who ? { 'X-Amux-Session': who } : {}) }, data: { active },
  });

  // You, typing in another tab or on your phone; this tab has not typed at all.
  expect((await typing(null)).ok()).toBeTruthy();
  await page.waitForTimeout(1500);
  await expect(page.locator('#typing-peek')).toHaveCount(0);

  // Someone else: shown, on its own line above the input.
  expect((await typing('peer-lane')).ok()).toBeTruthy();
  const line = page.locator('#typing-peek');
  await expect(line).toHaveText(/peer-lane is typing/, { timeout: 10000 });
  const l = (await line.boundingBox())!, i = (await page.locator('#peek-cmd-input').boundingBox())!;
  expect(l.y + l.height, 'the line ends above the input').toBeLessThanOrEqual(i.y + 1);
  expect(l.width, 'a line of its own, not squeezed beside the input').toBeGreaterThan(i.width * 0.8);

  // They stop: it goes.
  await typing('peer-lane', false);
  await expect(line).toHaveCount(0, { timeout: 10000 });
});

// AF-2050: Home > Work's composer typed under the pseudo-session __home__:work, and every
// typing ping for it got 400 'invalid session name' (161 in a day from the owner's Mac app).
test('typing in a Home composer sends no typing ping for the __home__ pseudo-session', async ({ page }) => {
  const sent: string[] = [];
  page.on('request', r => { if (r.url().includes('/typing')) sent.push(decodeURIComponent(r.url())); });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._typingPing === 'function', { timeout: 20000 });
  await page.evaluate(async () => {
    const w = window as any;
    w._typingPing('__home__:work', true);
    w._typingPing('__home__:work', false);
    await w._typingLearnSelf('__home__:chats');
    w._typingPing('e2e-probe', true);
  });
  // The real worker's ping goes out, so a pass is not a page that sends nothing at all.
  await expect.poll(() => sent.some(u => u.includes('/api/sessions/e2e-probe/typing')), { timeout: 10000 }).toBe(true);
  expect(sent.filter(u => u.includes('__home__')), 'no typing ping names a __home__ pseudo-session').toEqual([]);
});
