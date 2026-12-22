// Cost > "Outside amux" (api/outside_sessions.rs): Claude Code and Codex
// sessions amux did not start, listed for usage and audit once the owner turns
// it on. Off, the Cost view is unchanged; on, the switch reads on, the unowned
// bar says "outside amux" and cannot open a worker, and a section lists each
// outside conversation with its provider and folder. The rollup and listing are
// routed, so the spec runs against any server build; the switch's write goes to
// the real /api/prefs and is put back afterwards.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

let reset: (() => Promise<unknown>) | null = null;
test.afterEach(async ({}, info) => {
  if (!reset) return;
  const f = reset; reset = null;
  await cleanup('reset outside_sessions pref', f, info);
});

test('the Outside amux switch shows sessions amux did not start, marked as such', async ({ page, request }) => {
  let on = false;
  await page.route(/\/api\/observability\?/, r => r.fulfill({ json: {
    days: 7, total_cost: 3.5, total_tokens: 1000, total_turns: 4, cache_hit_pct: 50,
    by_session: [
      { session: 'lane-a', cost: 2, tokens: 600, turns: 2, ...(on ? { outside: false } : {}) },
      { session: '', cost: 1.5, tokens: 400, turns: 2, ...(on ? { outside: true } : {}) },
      // Titled by the owner in their own terminal: still not a worker to open.
      { session: 'my-own-title', cost: 0.5, tokens: 100, turns: 1, ...(on ? { outside: true } : {}) },
    ],
    outside_sessions: on, by_task: [], by_model: [], by_day: [], ledger_stale_s: 10,
  } }));
  await page.route(/\/api\/usage\/outside\?/, r => r.fulfill({ json: {
    enabled: true, measured: true, n_considered: 5, outside_conversations: 1, total_cost: 1.5,
    items: [{ conversation: 'abcd', provider: 'codex', title: null, folder: '/Users/me/side-project',
      first: 1, last: Math.floor(Date.now() / 1000) - 120, turns: 2, tokens: 400, cost: 1.5, origin: 'outside amux' }],
  } }));
  const prefs: string[] = [];
  page.on('request', q => { if (q.method() === 'POST' && q.url().endsWith('/api/prefs')) prefs.push(q.postData() || ''); });

  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).switchView === 'function');
  const auth = { Authorization: `Bearer ${await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN)}`, 'Content-Type': 'application/json' };
  reset = () => request.post('/api/prefs', { headers: auth, data: { key: 'outside_sessions', value: '0' } });
  await page.evaluate(() => (window as any).switchView('cost'));
  const sw = page.locator('#cost-outside');
  await expect(sw).toHaveAttribute('aria-checked', 'false');
  await expect(page.locator('#cost-body')).toContainText('(ad-hoc)');
  await expect(page.locator('#cost-body')).not.toContainText('Outside amux');

  on = true;
  await sw.click();
  await expect(sw).toHaveAttribute('aria-checked', 'true');
  await expect.poll(() => prefs.some(p => p.includes('"outside_sessions"') && p.includes('"1"'))).toBe(true);
  const body = page.locator('#cost-body');
  await expect(body).toContainText('untitled outside amux');
  await expect(body).toContainText('Outside amux \u00B7 1 of 5 conversations');
  await expect(body).toContainText('/Users/me/side-project');
  await expect(body).toContainText('codex');
  // An outside bar opens nothing: there is no worker behind it.
  const titled = body.locator('.cost-row', { hasText: 'my-own-title' });
  await expect(titled).toContainText('outside amux');
  await titled.click();
  await page.waitForTimeout(600);
  await expect(page.locator('#cost-view')).toBeVisible();
});
