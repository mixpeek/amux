// Use case 1: "Remind me to call the camp director about Rafi's waitlist" becomes a
// reminder, shown in the conversation that set it and in no other.
import { test, expect } from '@playwright/test';
import { seed, deliveredSends, openHome, ask, reply, noJargon, until } from './lib';

test('a reminder shows in the conversation that set it', async ({ page, request }, info) => {
  await seed(request, info);
  const sends = await deliveredSends(request);
  await openHome(page);
  await noJargon(page);
  await ask(page, "Remind me to call the camp director about Rafi's waitlist");
  await reply(page, /remind/i);
  const schedules = await until(async () => (await (await request.get('/api/schedules')).json()),
    (v) => (Array.isArray(v) ? v : v.schedules || []).some((s: { title: string }) => /camp|rafi/i.test(s.title)));
  expect((Array.isArray(schedules) ? schedules : schedules.schedules || []).some((s: { title: string }) => /camp|rafi/i.test(s.title)),
    'the reminder is a schedule').toBeTruthy();
  // The conversation shows the reminder it set, and only that one: a reminder
  // the same helper sets later, for something else, stays out of it.
  await expect(page.locator('.home-reminder').filter({ hasText: /camp/i })).toBeVisible({ timeout: 30_000 });
  if (!process.env.AMUX_INTENT_URL) {
    const outcomes = (await (await request.get('/api/intent/outcomes')).json()).outcomes || [];
    const worker = outcomes.find((o: { title: string }) => /camp/i.test(o.title))?.worker;
    expect(worker, 'the camp request has a helper').toBeTruthy();
    // Set by the same helper inside this turn, but for ANOTHER conversation
    // (its prompt names that one): it stays out of this one.
    const soon = new Date(Date.now() + 2 * 86400000).toISOString().slice(0, 16);
    expect((await request.post('/api/schedules', { data: { title: 'Reminder: Hudson Prep statement', session: worker,
      kind: 'tmux', once: soon, command: "Post the reminder here with amux post 'o:oelsewhere1'" } })).ok()).toBeTruthy();
    await page.waitForTimeout(16_000);
    const when = new Date(Date.now() + 3 * 86400000).toISOString().slice(0, 16);
    expect((await request.post('/api/schedules', { data: { title: 'Reminder: renew the car registration', session: worker,
      kind: 'tmux', once: when, command: 'Post the reminder' } })).ok(), 'an unrelated reminder by the same helper').toBeTruthy();
    await until(async () => (await (await request.get('/api/intent/reminders')).json()).reminders || [],
      (v) => v.some((x: { title: string }) => /registration/i.test(x.title)), 30_000);
    // A repeating reminder (amux wake --every) is a reminder too; amux's own
    // shell checks are not.
    expect((await request.post('/api/schedules', { data: { title: 'Reminder: put the bins out', session: worker,
      schedule_expr: 'weekly on Sunday at 18:00', command: 'Post the reminder' } })).ok(), 'a repeating reminder').toBeTruthy();
    expect((await request.post('/api/schedules', { data: { title: 'check: goal inputs', session: worker, kind: 'shell',
      schedule_expr: 'every 2h', command: 'true' } })).ok(), 'a check').toBeTruthy();
    // The same reminder set twice is listed once.
    expect((await request.post('/api/schedules', { data: { title: 'Reminder: put the bins out', session: worker,
      schedule_expr: 'weekly on Sunday at 18:00', command: 'Post the reminder' } })).ok(), 'the same again').toBeTruthy();
    const remBody = await (await request.get('/api/intent/reminders')).json();
    const rem = remBody.reminders || [];
    expect(rem.filter((x: { title: string }) => /bins/i.test(x.title)).length, 'one row per reminder').toBe(1);
    expect(remBody.folded, 'and the repeat is counted').toBeGreaterThan(0);
    const bins = rem.find((x: { title: string }) => /bins/i.test(x.title));
    expect(bins?.every, 'listed, with how often it repeats').toBeTruthy();
    expect(rem.some((x: { title: string }) => /goal inputs/i.test(x.title)), 'a shell check is not a reminder').toBeFalsy();
    // A fresh render of the conversation, so the check reads current data.
    const id = outcomes.find((o: { title: string }) => /camp/i.test(o.title))?.id;
    // A reload with a saved view and no remembered choice: the server's answer
    // alone has to bring simple mode back (her helpers do not count as a fleet).
    await page.evaluate(() => localStorage.removeItem('amux_home_choice'));
    await openHome(page);
    // The list shows the newest three; an older request is behind "See all".
    const row = page.locator(`.home-row[data-outcome="${id}"]`);
    await expect(page.locator('#home-list .home-row').first()).toBeVisible({ timeout: 20_000 });
    if (!(await row.isVisible())) await page.locator('#home-chat .home-link', { hasText: /see all|show all/i }).click();
    await row.click();
    await expect(page.locator('.home-reminder').filter({ hasText: /camp/i })).toBeVisible({ timeout: 30_000 });
    await expect(page.locator('.home-reminder').filter({ hasText: /registration/i })).toHaveCount(0);
    await expect(page.locator('.home-reminder').filter({ hasText: /hudson/i }), 'another conversation\'s reminder').toHaveCount(0);
  }
  await noJargon(page);
  expect(await deliveredSends(request), 'nothing was sent outside').toBe(sends);
});
