// Mark a message unread, and set a reminder to come back to it (Doron,
// 2026-12-22: "I want to be able to mark messages unread and also set a
// reminder that sends a push notification to return to that message"). The
// real server: Mark unread from a post's actions makes the conversation count
// it again and it stays unread while you are still looking; Remind me sets a
// reminder that shows on the post, survives a reload and can be cancelled.
// The push itself is sent by the reminders job, covered by its Rust tests
// (api/conversations/reminders.rs); e2e servers run with jobs off.
import { test, expect } from './fixtures';

async function act(page, row, name: string) {
  if (page.viewportSize()!.width <= 600) {
    await row.locator('.cv-more').click();
    await page.locator('.cv-sheet-item', { hasText: name }).click();
  } else {
    await row.hover();
    await row.getByRole('button', { name, exact: true }).click();
  }
}

test('a message is marked unread and a reminder is set, shown and cancelled', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction("typeof switchView === 'function' && typeof _cvSelect === 'function'");
  const tag = Math.random().toString(36).slice(2, 8);
  const conv = 'g:general';
  const post = async (body: string) => page.evaluate(async ([c, b]) => {
    const r = await fetch(API + '/api/conversations/' + encodeURIComponent(c) + '/posts', {
      method: 'POST', headers: _authHeaders({ 'Content-Type': 'application/json' }), body: JSON.stringify({ body: b }) });
    return (await r.json()).id as number;
  }, [conv, body]);
  // Your read marker in the conversation. Unread counts skip your own posts,
  // and every post here is the owner's, so the marker is what to check (and it
  // stays right while the other projects post into the same channel).
  const lastRead = () => page.evaluate(async (c) => {
    const d = await (await fetch(API + '/api/conversations/' + encodeURIComponent(c) + '/posts?limit=1')).json();
    return Number(d.last_read || 0);
  }, conv);

  const first = await post('come back to this ' + tag);
  const second = await post('later chatter ' + tag);
  await page.evaluate("switchView('messages')");
  await page.evaluate((c) => _cvSelect(c), conv);
  const row = page.locator('#cv-posts .cv-post[data-id="' + first + '"]');
  await expect(row).toBeVisible();
  // Opening it reads it.
  await expect.poll(lastRead).toBeGreaterThanOrEqual(second);

  // Mark unread: the marker goes back to just before the post, and stays
  // there while the conversation is still open.
  await act(page, row, 'Mark unread');
  await expect(page.locator('#toast, .toast').filter({ hasText: 'Marked unread' }).first()).toBeVisible();
  await expect.poll(lastRead).toBe(first - 1);
  if (page.viewportSize()!.width > 600) {
    await page.evaluate('_cvPoll(true)');
    await page.waitForTimeout(500);
    expect(await lastRead()).toBe(first - 1);
  }
  // Coming back to it reads it again.
  await page.evaluate((c) => { _cvSelect('@mentions'); _cvSelect(c); }, conv);
  await expect.poll(lastRead).toBeGreaterThanOrEqual(second);

  // Remind me: pick "In 1 hour"; the post shows when.
  const again = page.locator('#cv-posts .cv-post[data-id="' + first + '"]');
  await expect(again).toBeVisible();
  await act(page, again, 'Remind me');
  await page.locator('.cv-remind-pick', { hasText: 'In 1 hour' }).click();
  await expect(page.locator('#toast, .toast').filter({ hasText: 'Reminder set for' }).first()).toBeVisible();
  const chip = page.locator('#cv-posts .cv-post[data-id="' + first + '"] .cv-post-remind');
  await expect(chip).toBeVisible();
  const due = await page.evaluate(async (id) => {
    const d = await (await fetch(API + '/api/conversations/reminders')).json();
    return ((d.reminders || []).find((r: any) => r.post_id === id) || {}).due_at || 0;
  }, first);
  expect(due - Date.now()).toBeGreaterThan(55 * 60000);
  expect(due - Date.now()).toBeLessThan(65 * 60000);

  // Survives a reload of the conversation.
  await page.evaluate((c) => _cvSelect(c), conv);
  await expect(chip).toBeVisible();

  // The chip opens the picker, which can cancel it.
  await chip.click();
  await page.locator('.cv-remind-pick', { hasText: 'Cancel the reminder' }).click();
  await expect(page.locator('#cv-posts .cv-post[data-id="' + first + '"] .cv-post-remind')).toHaveCount(0);
  const left = await page.evaluate(async (id) => {
    const d = await (await fetch(API + '/api/conversations/reminders')).json();
    return (d.reminders || []).filter((r: any) => r.post_id === id).length;
  }, first);
  expect(left).toBe(0);

  // A time in the past is refused by name.
  const refused = await page.evaluate(async (id) => {
    const r = await fetch(API + '/api/conversations/posts/' + id + '/remind', {
      method: 'POST', headers: _authHeaders({ 'Content-Type': 'application/json' }), body: JSON.stringify({ at: Date.now() - 3600000 }) });
    return [r.status, (await r.json()).error];
  }, first);
  expect(refused).toEqual([400, 'that time has passed']);
});
