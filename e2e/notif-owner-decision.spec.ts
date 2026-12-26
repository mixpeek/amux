// The owner, 2026-12-26, on the iPhone app: "for concierge i'm getting a
// notification for converse every turn", "a notification every time voice
// happens", an "amux events replied in #general" notification circled as
// unwanted, and "i changed my apps notifications in settings it wasn't
// respected".
//
// 1. The Settings kind list writes the pref the server's push decision reads
//    (push/decision.rs PREF_KEY = "notif_kinds").
// 2. In the iOS app, a Messages notification obeys this device's switch, and
//    the server's per-post decision (owner_notify, from ?notify=1).
import { test, expect } from './fixtures';

async function openNotifSettings(page) {
  await page.evaluate(() => { (window as any).toggleSettings(); (window as any)._settingsTab('notifications'); });
  await expect(page.locator('#notif-kinds-list input').first()).toBeAttached();
}

test('the Settings kind list writes notif_kinds on the server, which the push decision reads', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await openNotifSettings(page);
  const events = page.locator('#notif-kinds-list input[data-notif-kind="events"]');
  const voice = page.locator('#notif-kinds-list input[data-notif-kind="voice"]');
  // Quiet by default: a voice call's lines and the events bot's posts.
  await expect(events).not.toBeChecked();
  await expect(voice).not.toBeChecked();
  await events.click();
  // Read back through the server, as the push decision does (owner_kinds).
  const serverKinds = () => page.evaluate(async () => {
    const d = await (await fetch('/api/prefs?key=notif_kinds')).json();
    return d.value ? JSON.parse(d.value) : {};
  });
  await expect.poll(async () => (await serverKinds()).events, { message: 'the server holds the choice' }).toBe(true);
  // Another device (a fresh page with no local copy) takes the server's choice.
  await page.evaluate(() => localStorage.removeItem('amux_notif_kinds'));
  await page.reload();
  await openNotifSettings(page);
  await expect(page.locator('#notif-kinds-list input[data-notif-kind="events"]')).toBeChecked();
  // After a reload the phone layout can leave the reopened sheet mid-scroll;
  // the input's own click runs the same onchange.
  await page.locator('#notif-kinds-list input[data-notif-kind="events"]').evaluate((el: HTMLInputElement) => el.click());
  await expect.poll(async () => (await serverKinds()).events).toBe(false);
});

// The iOS app: amuxNotify and no amuxNotifyPrefs, and an AmuxApp user agent.
const iosApp = () => {
  const w = window as any;
  w._posted = [];
  w._front = false;
  Object.defineProperty(Navigator.prototype, 'userAgent', { configurable: true,
    get: () => 'Mozilla/5.0 (iPhone; CPU iPhone OS 18_7 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148 AmuxApp/11755' });
  w.webkit = { messageHandlers: { amuxNotify: { postMessage: (m: any) => w._posted.push(m) } } };
  Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => (w._front ? 'visible' : 'hidden') });
  Object.defineProperty(document, 'hidden', { configurable: true, get: () => !w._front });
  document.hasFocus = () => w._front;
  localStorage.setItem('amux_walkthrough_done', '1');
};

test('iOS app: a Messages notification obeys the device switch and the server decision', async ({ page }) => {
  await page.addInitScript(iosApp);
  const answers: Record<number, any> = {
    1: { send: true, reason: 'needs_owner', kind: 'message' },
    2: { send: false, reason: 'routine_kind', kind: 'voice' },
    3: { send: true, reason: 'needs_owner', kind: 'message' },
    4: { send: false, reason: 'routine_kind', kind: 'events' },
  };
  const asked: string[] = [];
  await page.route(/\/api\/conversations\/[^/]+\/posts\?/, async (r) => {
    const u = new URL(r.request().url());
    asked.push(u.search);
    const id = Number(u.searchParams.get('after')) + 1;
    await r.fulfill({ json: { posts: [{ id, conv: 'd:concierge|owner', author_key: 'worker:concierge',
      author_name: id === 2 ? 'concierge (voice)' : 'concierge', body: 'line ' + id, mentions: [], owner_notify: answers[id] }] } });
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._cvMaybeNotify === 'function');
  const notify = (id: number) => page.evaluate((i) => (window as any)._cvMaybeNotify({ conv: 'd:concierge|owner', id: i, op: 'created' }), id);
  const posted = () => page.evaluate(() => (window as any)._posted.length);

  // This device's switch is off (the default): nothing reaches iOS.
  await page.evaluate('_notifsNative = false');
  await notify(1);
  expect(await posted(), 'device switch off: no iOS notification').toBe(0);

  await page.evaluate('_notifsNative = true');
  // A voice call's line: the server says quiet, the app stays quiet.
  await notify(2);
  expect(await posted(), 'a voice line is quiet').toBe(0);
  // A worker writing to the owner: notified, and the page asked the server.
  await notify(3);
  await expect.poll(posted).toBe(1);
  expect(asked.every((q) => q.includes('notify=1')), asked.join(' ')).toBe(true);
  // The events bot: quiet.
  await notify(4);
  expect(await posted()).toBe(1);
});
