// 2026-12-18: the last worker was deleted and its card came back. The page keeps
// a copy of the worker list for offline use and put it back whenever its own list
// was empty, also when the server had just said there are no workers. The next
// reads answered "unchanged", so the card stayed.
import { test, expect } from './fixtures';

test('the saved worker list does not come back over an empty answer from the server', async ({ page, browserName }) => {
  const NAME = 'gone-last-worker';
  let left = [{ name: NAME, running: false, status: 'idle', dir: '/tmp' }] as any[];
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => {
    const tag = '"n' + left.length + '"';
    if (r.request().headers()['if-none-match'] !== tag) return r.fulfill({ json: left, headers: { ETag: tag } });
    // Nothing new to say. WebKit cannot be handed a 304 here; no answer leaves the page's list alone too.
    return browserName === 'webkit' ? r.abort() : r.fulfill({ status: 304, headers: { ETag: tag } });
  });
  // The saved copy is read slowly, so the server answers first.
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1');
    const get = IDBObjectStore.prototype.get;
    IDBObjectStore.prototype.get = function (key: any) {
      const r = get.call(this, key);
      if (key === 'sessions_cache') Object.defineProperty(r, 'onsuccess', { set(fn) {
        r.addEventListener('success', (e: Event) => setTimeout(() => { (window as any).__savedRead = (r.result || []).length; fn.call(r, e); }, 1500));
      } });
      return r;
    };
  });
  const card = page.locator(`.card[data-session="${NAME}"]`);
  await page.goto('/');
  await expect(card).toHaveCount(1);
  // Deleted elsewhere, with this page's quick copy gone (a full store drops it).
  left = [];
  await page.addInitScript(() => localStorage.removeItem('amux_sessions_cache'));
  await page.reload();
  await page.waitForFunction(() => (window as any).__savedRead === 1);   // the old list was there to restore
  await page.evaluate('fetchSessions()');
  await expect(card).toHaveCount(0);
});
