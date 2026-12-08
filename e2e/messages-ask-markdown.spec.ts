// AF-1652 (owner, 12-07: "markdown responses that are rich and viewable and
// clickable, and improve the real estate"). The Ask answer renders Markdown,
// each MSG-<id> in it is a button that opens the message, and the suggestion
// chips give their room to the answer once a thread runs (New brings them back).
// The answer is stubbed: this pins the rendering, not the model.
import { test, expect } from './fixtures';

test('an Ask answer renders Markdown with clickable MSG ids, and the chips step aside', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.route('**/api/history/ask', route => route.fulfill({
    status: 200, contentType: 'application/json',
    body: JSON.stringify({
      measured: true, n_considered: 2, n_available: 2, window_days: 14, elapsed_ms: 10,
      answer: '## Who owns cold start\n\n- **backend** owns batch cold start [MSG-128974]\n- serve too, see MSG-129071\n\n`MSG-1 in code stays text`\n\n<img src=x onerror="window.__xss=1">',
      cited: ['128974'], best_matches: [], matches: [],
    }),
  }));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).switchView === 'function');
  // Ask sits on the message log (All messages), not on a channel.
  await page.waitForFunction("typeof switchView === 'function' && typeof _cvSelect === 'function'");
  await page.evaluate("switchView('messages')");
  await page.evaluate("_cvSelect('@all')");
  await expect(page.locator('#msgs-log-pane')).toBeVisible();
  await page.click('#msgmode-ask');
  const chips = page.locator('#ask-suggestions');
  await expect(chips.locator('button').first()).toBeVisible();
  await page.fill('#ask-q', 'which worker owns cold start');
  await page.click('#ask-go');
  const ans = page.locator('#ask-answer .ask-md');
  await expect(ans.locator('h2')).toHaveText('Who owns cold start');
  await expect(ans.locator('li strong')).toHaveText('backend');
  const links = ans.locator('button.ask-msg-link');
  await expect(links).toHaveText(['MSG-128974', 'MSG-129071']);
  await expect(ans.locator('code')).toHaveText('MSG-1 in code stays text');
  expect(await page.evaluate(() => (window as any).__xss)).toBeUndefined();
  await expect(chips).toBeHidden();
  // A click opens the message through the same path as the citation buttons.
  const opened = page.waitForRequest(r => /\/api\/history\/(MSG-)?129071\b/.test(r.url()));
  await links.nth(1).click();
  await opened;
  await page.click('#ask-new');
  await expect(chips).toBeVisible();
});
