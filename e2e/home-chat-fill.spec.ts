// Home's open chat fills the screen (owner, 2026-12-24 "Fix on home chat"):
// the composer sits at the bottom, the thread scrolls inside itself, and the
// page never scrolls.
import { test, expect, Page, allowUnusedRoute } from './fixtures';

const now = Date.now();
const base = { dir: '/tmp/zz', flags: '', steering: [], tags: [] };
const SESSIONS = [{ ...base, name: 'zz-crm', running: true, status: 'idle' }];
const LONG = Array.from({ length: 40 }, (_, i) => ({ id: i + 1, author_key: i % 2 ? 'worker:zz-crm' : 'person:owner', author_name: i % 2 ? 'zz-crm' : 'You',
  body: 'Message ' + (i + 1) + '. ' + 'A line long enough to wrap once or twice on a phone screen. '.repeat(3), ts: now - (40 - i) * 60_000 }));

async function boot(page: Page) {
  await page.route(/\/api\/chats(\?.*)?$/, r => r.request().method() === 'GET' ? r.fulfill({ json: { chats: [], measured: true, n_considered: 0 } }) : r.fallback());
  allowUnusedRoute(page, /\/api\/chats(\?.*)?$/);
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: SESSIONS }));
  await page.route(/\/api\/intent\/outcomes(?:\?.*)?$/, r => r.fulfill({ json: { outcomes: [
    { id: 'c-long', worker: 'zz-crm', title: 'A long talk', status: 'ready', latest_reply: 'Done.', updated_ms: now }] } }));
  await page.route(/\/api\/intent\/outcomes\/c-long$/, r => r.fulfill({ json: { id: 'c-long', worker: 'zz-crm', title: 'A long talk', status: 'ready', thread: LONG } }));
  allowUnusedRoute(page, /\/api\/intent\/outcomes\/c-long$/);
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.setItem('amux_home_mode', 'chats'); });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._homeSetMode === 'function' && (window as any).eval('sessions').length === 1);
  await page.evaluate(() => (window as any).switchView('home'));
  await expect(page.locator('#home-view')).toBeVisible();
}

async function fills(page: Page, thread: string) {
  const vh = page.viewportSize()!.height;
  await expect.poll(() => page.locator(thread).evaluate(e => e.scrollHeight > e.clientHeight + 50), { message: 'the thread overflows' }).toBe(true);
  // Home measures itself again in the frame after something above it changes size.
  const below = async () => { const box = (await page.locator('#home-composer #peek-cmd-row').boundingBox())!; return Math.round(vh - (box.y + box.height)); };
  await expect.poll(below, { message: 'the composer is on screen' }).toBeGreaterThanOrEqual(-1);
  expect(await below(), 'the composer sits at the bottom of the screen').toBeLessThanOrEqual(24);
  await page.waitForTimeout(300);
  const pageScroll = await page.evaluate(() => document.scrollingElement!.scrollTop);
  expect(pageScroll, 'the page itself does not scroll').toBe(0);
  const scrolls = await page.locator(thread).evaluate(e => { const s = getComputedStyle(e).overflowY; e.scrollTop = 0; const top = e.scrollTop; e.scrollTop = e.scrollHeight; return { s, moved: e.scrollTop - top }; });
  expect(['auto', 'scroll'], 'the thread scrolls').toContain(scrolls.s);
  expect(scrolls.moved, 'the thread is the element that scrolls').toBeGreaterThan(50);
  expect(await page.evaluate(() => document.scrollingElement!.scrollTop), 'and the page still does not').toBe(0);
}

test('an open conversation keeps its composer at the bottom and scrolls inside itself', async ({ page }, info) => {
  await boot(page);
  await page.locator('#home-list [data-outcome="c-long"]').first().click();
  await expect(page.locator('#home-chat-body')).toContainText('Message 40');
  await fills(page, '.home-main');
  await page.screenshot({ path: info.outputPath('home-outcome.png') });
});

test('an open chat keeps its composer at the bottom and scrolls inside itself', async ({ page }, info) => {
  await boot(page);
  await page.route(/\/api\/chats\/zz-t(\?.*)?$/, r => r.fulfill({ json: { id: 'zz-t', title: 'A chat', updated: now / 1000, messages: [] } }));
  allowUnusedRoute(page, /\/api\/chats\/zz-t(\?.*)?$/);
  await page.evaluate(() => { const w = window as any; w.eval('_chatx').list = [{ id: 'zz-t', title: 'A chat', updated: Date.now() / 1000 }]; w._chatxOpen('zz-t'); });
  // The thread's own rendering is the chat spec's; here only its height matters.
  // Unmounted first: the empty chat drew itself again over these messages.
  await page.locator('#chatx-body').evaluate(b => { (window as any)._chatUnmount('chatx-body'); b.innerHTML = Array.from({ length: 40 }, (_, i) => '<div class="chat-msg"><div class="chat-bubble">Message ' + (i + 1) + ' with enough words to take a line or two.</div></div>').join(''); });
  await fills(page, '#chatx-body');
  await page.screenshot({ path: info.outputPath('home-chatx.png') });
});

test('a banner above Home that closes or opens leaves the composer at the bottom', async ({ page }, info) => {
  await boot(page);
  await page.locator('#home-list [data-outcome="c-long"]').first().click();
  await expect(page.locator('#home-chat-body')).toContainText('Message 40');
  // Home opened while a banner above it was tall (an expanded approvals list),
  // then the banner closed: the view's top moved up by its height.
  await page.evaluate(() => { const b = document.createElement('div'); b.id = 'zz-banner'; b.style.height = '300px'; document.getElementById('home-view')!.before(b); (window as any)._homeFit(); });
  await expect.poll(() => page.evaluate(() => getComputedStyle(document.getElementById('home-view')!).getPropertyValue('--mv-top'))).not.toBe('');
  await page.waitForTimeout(300);
  await page.evaluate(() => document.getElementById('zz-banner')!.remove());
  await fills(page, '.home-main');
  await page.screenshot({ path: info.outputPath('home-banner-closed.png') });
  // And one that opens after Home did pushes nothing off the screen.
  await page.evaluate(() => { const b = document.createElement('div'); b.id = 'zz-banner'; b.style.height = '120px'; document.getElementById('home-view')!.before(b); });
  await fills(page, '.home-main');
});
