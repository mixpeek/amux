// Owner, 2026-12-13: the board is the centralized view; active issues are
// emphasized, statuses read as words, and a card id anywhere is a link.
import { test, expect } from './fixtures';

test('active cards stand out, Needs you is a named column beside In Progress, and card ids link', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  const stamp = Date.now();
  const doingTitle = 'zz active doing ' + stamp, askTitle = 'zz active needsyou ' + stamp;
  // The statuses come from the board's reads, so the server's own move gates
  // (an owner ask, a claim) do not decide what this test renders. EVERY read
  // that carries cards is rewritten, from before the page loads: the page also
  // reads /api/sync 2.5 s after it starts and copies those cards over the
  // board, so on a slow host the real "todo" replaced the status below and
  // stayed (CI run 51983524711, mobile).
  const want: Record<string, string> = { [doingTitle]: 'doing', [askTitle]: 'needsyou' };
  const fix = (x: any) => (x && want[x.title] ? { ...x, status: want[x.title] } : x);
  await page.route(/\/api\/(board(\/[A-Z0-9]+-\d+)?|sync)(\?|$)/, async route => {
    if (route.request().method() !== 'GET') return route.continue();
    // Unconditional: a 304 has no body to rewrite, and the page would keep the
    // board it already had, without these statuses.
    const { 'if-none-match': _tag, ...headers } = route.request().headers();
    const r = await route.fetch({ headers });
    let body: any;
    try { body = await r.json(); } catch { return route.fulfill({ response: r }); }
    if (Array.isArray(body)) body = body.map(fix);
    else if (Array.isArray(body?.issues)) body = { ...body, issues: body.issues.map(fix) };
    else body = fix(body);
    return route.fulfill({ response: r, json: body });
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openBoardDetail === 'function');
  const headers = { 'Content-Type': 'application/json' };
  const mk = (title: string, status: string) => page.evaluate(async ([t, s, h]) => {
    const r = await fetch('/api/board', { method: 'POST', headers: h as any, body: JSON.stringify({ title: t, status: s }) });
    return (await r.json()).id as string;
  }, [title, status, headers] as const);
  const doing = await mk(doingTitle, 'todo');
  const ask = await mk(askTitle, 'todo');
  await page.evaluate(() => (window as any).switchView('board'));
  await page.evaluate(() => (window as any).fetchBoard());
  await page.waitForFunction(([a, b]) => {
    const items = (window as any).eval('boardItems');
    return items.some((x: any) => x.id === a && x.status === 'doing') && items.some((x: any) => x.id === b && x.status === 'needsyou');
  }, [doing, ask]);
  await page.evaluate(() => (window as any).renderBoard && (window as any).renderBoard());

  // An In progress card carries its status as a class and as its glyph.
  const card = page.locator('#board-view .board-card[data-id="' + doing + '"]');
  await expect(card).toHaveClass(/board-card--doing/);
  await expect(card.locator('.bc-status')).toHaveAccessibleName('Status: In Progress. Change');

  // Needs you is a named column, right after In Progress, with no stray flag.
  const labels = await page.locator('#board-view .board-col-label').allTextContents();
  const at = labels.indexOf('In Progress');
  expect(at, labels.join('|')).toBeGreaterThanOrEqual(0);
  expect(labels[at + 1]).toBe('Needs you');
  await expect(page.locator('#board-view .col-stray-flag')).toHaveCount(0);

  // Its detail keeps the card's own status selected, not the first column.
  await page.evaluate(i => (window as any).openBoardDetail(i), ask);
  await expect(page.locator('#bd-status-select')).toHaveValue('needsyou');
  await expect(page.locator('#bd-status-select option:checked')).toHaveText('Needs you');

  // A card id links even when that card is outside the loaded set, as long
  // as its prefix is a board's; inside code or an existing link it stays text.
  const prefix = doing.replace(/-\d+$/, '');
  const html = await page.evaluate(p => (window as any)._linkifyCardIds(
    'see ' + p + '-999999 and <code>' + p + '-1</code> and <a href="x">' + p + '-2</a> and ZZQ-5'), prefix);
  expect(html).toContain('class="card-id-link"');
  expect(html).toContain(prefix + '-999999</a>');
  expect(html).toContain('<code>' + prefix + '-1</code>');
  expect(html).toContain('<a href="x">' + prefix + '-2</a>');
  expect(html).toContain('ZZQ-5');
  expect(html).not.toContain('ZZQ-5</a>');
  // A board poll can still be in the route when the test ends.
  await page.unrouteAll({ behavior: 'ignoreErrors' });
});
