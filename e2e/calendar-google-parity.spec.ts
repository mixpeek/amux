// The amux calendar as the source of truth (docs/design/calendar-source-of-
// truth.md; owner, 2026-12-16: "mirror everything in Google Calendar ... the
// amux calendar becomes the source of truth for calendars across all of the
// calendars that I have").
//
// The browser is given a Google read with two accounts, a repeating event this
// account may edit and an invite from someone else; every write the real
// dashboard makes is captured and checked for exactly what it sends: an edit
// sends only the changed field and asks This event / All events, an RSVP
// answers the invite, a delete removes it, a create lands in the calendar
// picked, and Google's layout (Create, mini month, calendar list with Only,
// search, the six views and the keyboard) is all there. The server's half
// (Google's request shapes, series shifting, the owner gate on guest email) is
// covered by its own tests in integrations/gcal_sync.rs and api/gcal.rs.
import { test, expect } from './fixtures';

const today = new Date();
const at = (h: number, m = 0) => { const d = new Date(today); d.setHours(h, m, 0, 0); return d.toISOString(); };

const calendars = [
  { account_id: 'me@work.test', id: 'me@work.test', name: 'Work', color: '#039be5', fg_color: '#fff', selected: true, primary: true, access_role: 'owner' },
  { account_id: 'me@home.test', id: 'me@home.test', name: 'Home', color: '#33b679', fg_color: '#fff', selected: true, primary: true, access_role: 'owner' },
];
const events = [
  { id: 'me@work.test:me@work.test:std_1', event_id: 'std_1', account_id: 'me@work.test', calendar_id: 'me@work.test', source: 'google',
    title: 'Team standup', description: '<b>Agenda</b> in the doc', start_time: at(10), end_time: at(10, 30), all_day: false,
    status: 'confirmed', synced_at: '', recurring_event_id: 'std', can_edit: true, self_response: null,
    calendar_name: 'Work', color: '#039be5', fg_color: '#fff', attendees: JSON.stringify([{ email: 'pat@work.test', responseStatus: 'accepted' }]) },
  { id: 'me@home.test:me@home.test:inv_1', event_id: 'inv_1', account_id: 'me@home.test', calendar_id: 'me@home.test', source: 'google',
    title: 'Dinner with Sam', start_time: at(15), end_time: at(16), all_day: false, status: 'confirmed', synced_at: '',
    can_edit: false, self_response: 'needsAction', organizer: 'sam@else.test', calendar_name: 'Home', color: '#33b679', fg_color: '#fff',
    attendees: JSON.stringify([{ email: 'sam@else.test', organizer: true, responseStatus: 'accepted' }, { email: 'me@home.test', self: true, responseStatus: 'needsAction' }]) },
];

test('the calendar reads, edits, answers, deletes and creates Google events the way Google Calendar does', async ({ page }, info) => {
  const writes: { method: string; url: string; body: any }[] = [];
  await page.route('**/api/gcal/events?**', r => r.fulfill({ json: { events, calendars, accounts: calendars.map(c => ({ account: c.account_id, ok: true })), measured: true, n_considered: 2 } }));
  await page.route(/\/api\/gcal\/events(\/|$)(?!\?)/, async r => {
    const req = r.request();
    if (req.method() === 'GET') return r.fallback();
    writes.push({ method: req.method(), url: req.url(), body: req.postDataJSON?.() ?? null });
    await r.fulfill({ json: { ok: true, event_id: 'new_1' } });
  });
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.setItem('amux_cal_view', 'timeGridDay'); });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).switchView === 'function', null, { timeout: 30_000 });
  await page.evaluate(() => (window as any).switchView('calendar'));
  const ev = (title: string) => page.locator('.fc-event', { hasText: title }).first();
  await expect(ev('Team standup')).toBeVisible({ timeout: 20_000 });
  await expect(ev('Dinner with Sam')).toBeVisible();

  const mobile = info.project.name !== 'desktop';   // ios-safari is a phone too
  if (!mobile) {
    // LAYOUT: Google's left side and its views.
    const side = page.locator('#cal-side');
    await expect(side).toBeVisible();
    await expect(side.getByRole('button', { name: '+ Create' })).toBeVisible();
    await expect(side.locator('.cal-mini-day.today')).toHaveCount(1);
    await expect(side.locator('.cal-group', { hasText: 'me@work.test' })).toBeVisible();
    await expect(side.locator('.cal-only')).toHaveCount(2);
    for (const v of ['Day', 'Week', 'Month', 'Year', 'Schedule', '4 days']) await expect(page.locator('.fc-toolbar').getByRole('button', { name: v, exact: true })).toBeVisible();
    // Keyboard: m is month, d is day, as in Google Calendar.
    await page.locator('body').press('m');
    await expect(page.locator('.fc-dayGridMonth-view')).toBeVisible();
    await page.locator('body').press('d');
    await expect(page.locator('.fc-timeGridDay-view')).toBeVisible();
    // Search finds an event across accounts.
    await side.locator('#cal-search').fill('dinner');
    await side.locator('#cal-search').press('Enter');
    await expect(page.locator('#cal-side .cal-result', { hasText: 'Dinner with Sam' })).toBeVisible();
    await page.locator('#cal-side').getByRole('button', { name: '‹ Calendars' }).click();
  }

  // EDIT a repeating event: only the title is sent, for this occurrence.
  await ev('Team standup').click();
  const card = page.locator('#gcal-event-modal');
  await expect(card.getByRole('button', { name: 'Edit' })).toBeVisible();
  await card.getByRole('button', { name: 'Edit' }).click();
  await page.locator('#ce-title').fill('Team standup (moved room)');
  await page.locator('#ce-save').click();
  await page.locator('#modal-btns').getByRole('button', { name: 'This event' }).click();
  await expect.poll(() => writes.length).toBe(1);
  expect(writes[0].method).toBe('PATCH');
  expect(writes[0].url).toContain('/api/gcal/events/me%40work.test/me%40work.test/std_1?scope=this');
  expect(writes[0].body).toEqual({ title: 'Team standup (moved room)' });

  // ANSWER an invite from someone else: no Edit, and Yes is sent.
  await ev('Dinner with Sam').click();
  await expect(card.getByRole('button', { name: 'Edit' })).toHaveCount(0);
  await card.getByRole('button', { name: 'Yes' }).click();
  await expect.poll(() => writes.length).toBe(2);
  expect(writes[1].url).toContain('/inv_1/rsvp');
  expect(writes[1].body).toEqual({ response: 'accepted' });
  await card.getByRole('button', { name: 'Close' }).click();

  // DELETE all occurrences of the repeating event.
  await ev('Team standup').click();
  await card.getByRole('button', { name: 'Delete' }).click();
  await page.locator('#modal-btns').getByRole('button', { name: 'All events' }).click();
  await expect.poll(() => writes.length).toBe(3);
  expect(writes[2].method).toBe('DELETE');
  expect(writes[2].url).toContain('/std_1?scope=all');

  // CREATE in the calendar picked, with a Meet link and a reminder.
  if (mobile) await page.locator('.fc-addEvent-button').click();
  else await page.locator('#cal-side').getByRole('button', { name: '+ Create' }).click();
  await page.locator('#ce-title').fill('Dentist');
  await page.locator('#ce-cal').selectOption('me@home.test|me@home.test');
  await page.locator('#ce-meet').check();
  await page.locator('#ce-rem').selectOption('30');
  await page.locator('#ce-save').click();
  await expect.poll(() => writes.length).toBe(4);
  expect(writes[3].method).toBe('POST');
  expect(writes[3].body).toMatchObject({ account_id: 'me@home.test', calendar_id: 'me@home.test', title: 'Dentist', add_meet: true,
    send_invites: false, reminders: { use_default: false, overrides: [{ method: 'popup', minutes: 30 }] } });

  await page.screenshot({ path: info.outputPath('calendar.png') });
});
