// A campaign's send hours, saved, then redrawn with the old value by a refresh that
// left before the save landed: saving the next field must not send the old hours
// back (red on main's CI in crm-instantly-parity, 2026-12-19: 9-16 became 8-17).
import { test, expect } from './fixtures';

test('a stale redraw between two schedule fields does not undo the first', async ({ page }) => {
  const R = Math.random().toString(36).slice(2, 7);
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._crmOpen === 'function');
  const api = (m: string, p: string, b?: any) => page.evaluate(async ([m, p, b]) => {
    const r = await fetch('/api/crm' + p, { method: m, headers: (window as any)._authHeaders(b ? { 'Content-Type': 'application/json' } : {}), body: b ? JSON.stringify(b) : undefined });
    return r.json();
  }, [m, p, b] as const);
  const camp = (await api('POST', '/campaigns', { name: 'Stale ' + R, schedule: { hours: '8-17', days: '1,2,3,4,5', tz: 'America/New_York' } })).id;
  await page.locator('#tab-crm').click();
  await page.evaluate(id => (window as any)._crmOpen('campaign', id), camp);
  const hours = page.locator('#crmf-sched-hours'), days = page.locator('#crmf-sched-days');
  await expect(hours).toHaveValue('8-17');
  await hours.fill('9-16');
  await hours.blur();
  await expect.poll(async () => (await api('GET', '/campaigns/' + camp)).schedule.hours).toBe('9-16');
  // The refresh that follows the save is over, or it would draw the new hours
  // over the stale ones below.
  await page.waitForLoadState('networkidle');
  await page.waitForTimeout(1000);
  // What a redraw from data read before that save puts back on screen.
  await hours.evaluate((el: HTMLInputElement) => { el.value = '8-17'; });
  await days.fill('1-4');
  await days.blur();
  await expect.poll(async () => (await api('GET', '/campaigns/' + camp)).schedule).toEqual({ hours: '9-16', days: '1,2,3,4', tz: 'America/New_York' });
});
