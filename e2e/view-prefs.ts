// A page's own copy of what its screen shows. These prefs are server-wide for the owner and a
// project's specs share one server: a spec that shortens the bar or changes the theme there broke
// whichever spec loaded next (settings and themes, 2026-12-16). Everything else reaches the server.
import { allowUnusedRoute } from './fixtures';
import type { APIResponse, Page } from '@playwright/test';

export const VIEW_KEYS = ['home', 'tabs_shown', 'view_home', 'view_dark_mode', 'ui_theme'];

// A reply's JSON, or null when the page left while it was being read (a refresh disposes it: "Response has been
// disposed", 2026-12-26). A reply that is not JSON still throws.
async function bodyOf(res: APIResponse) {
  try { return await res.json(); } catch (e) { if (/disposed/.test(String(e))) return null; throw e; }
}

export async function ownView(page: Page, start: Record<string, string> = {}) {
  const mine: Record<string, string> = { home: '', tabs_shown: '', view_home: '', view_dark_mode: '', ui_theme: '', ...start };
  const prefs = /\/api\/prefs(\?.*)?$/, home = '**/api/intent/home';
  await page.route(prefs, async r => {
    const q = r.request();
    if (q.method() === 'POST') {
      const b = q.postDataJSON() || {};
      if (!VIEW_KEYS.includes(b.key)) return r.continue();
      mine[b.key] = b.value;
      return r.fulfill({ json: { ok: true, key: b.key, value: b.value } });
    }
    const key = new URL(q.url()).searchParams.get('key');
    if (key) return VIEW_KEYS.includes(key) ? r.fulfill({ json: { key, value: mine[key] || null } }) : r.continue();
    const res = await r.fetch().catch(() => null);
    const d = res && await bodyOf(res);
    if (!res || !d) return r.abort().catch(() => {});   // the page went away mid-request
    return r.fulfill({ response: res, json: { ...d, ...mine } });
  });
  await page.route(home, async r => {
    const res = await r.fetch().catch(() => null);
    const d = res && await bodyOf(res);
    if (!res || !d) return r.abort().catch(() => {});   // the page went away mid-request
    return r.fulfill({ response: res, json: { ...d, home: mine.home || d.home, workers_counted: 0 } });
  });
  for (const u of [prefs, home]) allowUnusedRoute(page, u as any);   // a page that never boots the bar asks neither
  return mine;
}
