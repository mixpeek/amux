// Messages looks like the other tabs (owner, 2026-12-26: "Improve the messages ui to be more
// consistent with the rest of the ui"). It had its own blue switch, coloured pills, a tinted box
// per message and a tinted sidebar, because none of its class names were in the page system's
// lists (app.css, THE PAGE SYSTEM). Each look is compared with the shared control it should match.
import { test, expect, type Page } from './fixtures';

const now = Date.now();
const KINDS = ['human', 'session', 'schedule', 'chat', 'unknown'];
const ROWS = Array.from({ length: 10 }, (_, i) => ({ id: 900 + i, session: 'zz-lane', type: 'user', kind: KINDS[i % 5], sender: 'owner', origin: '',
  text: 'message ' + i, ts: now - i * 60_000, delivery: ['direct', 'queued', 'lost', 'direct', 'direct'][i % 5] }));

async function openLog(page: Page) {
  await page.route(/\/api\/history(\?.*)?$/, r => r.fulfill({ json: ROWS }));
  await page.goto('/');
  await page.waitForFunction("typeof switchView === 'function' && typeof _cvSelect === 'function'");
  await page.evaluate("switchView('messages'); _cvSelect('@all'); _msgsSetKind('all')");
  await expect(page.locator('#msgs-list .msg-item')).toHaveCount(10);
}
const css = (page: Page, sel: string, prop: string) => page.locator(sel).first().evaluate((e, p) => getComputedStyle(e).getPropertyValue(p), prop);
const CLEAR = 'rgba(0, 0, 0, 0)';

test('messages are rows on the page, whatever their kind, and only trouble is coloured', async ({ page }) => {
  await openLog(page);
  await page.mouse.move(0, 0);
  const rows = await page.locator('#msgs-list .msg-item').evaluateAll(es => es.map(e => { const s = getComputedStyle(e); return [s.backgroundColor, s.borderLeftWidth, s.borderBottomWidth].join(' '); }));
  expect([...new Set(rows)]).toEqual([`${CLEAR} 0px 1px`]);
  const chips = (cls: string) => page.locator('#msgs-list .msg-chip' + cls).allTextContents();
  expect([...new Set(await chips('.warn'))].sort()).toEqual(['Unclassified', 'queued']);
  expect([...new Set(await chips('.err'))]).toEqual(['not delivered']);
  expect([...new Set(await chips(':not(.warn):not(.err)'))].sort()).toEqual(['Chat', 'Human', 'Scheduled', 'Session', 'direct']);
});

test('the view switch and the kind filters are the shared ones', async ({ page }) => {
  await openLog(page);
  await expect(page.locator('.tasks-seg > #msgmode-messages')).toHaveAttribute('aria-pressed', 'true');
  await expect(page.locator('#msgs-kind-filter .msg-kind-chip[aria-pressed="true"]')).toHaveText(/^All /);
  // The same fill as another tab's filter that is on.
  const same = await page.evaluate(() => {
    const ref = document.createElement('button'); ref.className = 'tag-filter on'; document.body.append(ref);
    const look = (e: Element) => { const s = getComputedStyle(e); return [s.backgroundColor, s.color, s.borderTopColor, s.borderRadius].join(' '); };
    const r = [look(document.querySelector('#msgs-kind-filter .msg-kind-chip[aria-pressed="true"]')!), look(ref)]; ref.remove(); return r;
  });
  expect(same[0]).toBe(same[1]);
});

test('Trends hides the message controls, and coming back lays them out as before', async ({ page }) => {
  await openLog(page);
  const at = () => page.evaluate(() => ['msgs-search', 'msgs-session-filter', 'msgs-sender-filter', 'msgs-list', 'msgs-pager'].map(i => { const b = document.getElementById(i)!.getBoundingClientRect(); return [i, Math.round(b.x), Math.round(b.y), Math.round(b.width)].join(' '); }));
  // The view is still being sized just after it opens (58 px on an iPhone), so read it once it has stopped moving.
  const settled = async () => {
    let last = '';
    await expect.poll(async () => { const now = (await at()).join(); const same = now === last; last = now; return same; }, { intervals: [300] }).toBe(true);
    return at();
  };
  const before = await settled();
  await page.locator('#msgmode-trends').click();
  for (const id of ['#msgs-search', '#msgs-kind-filter', '#msgs-list', '#msgs-pager']) await expect(page.locator(id)).toBeHidden();
  await page.locator('#msgmode-messages').click();
  await expect(page.locator('#msgs-list')).toBeVisible();
  await page.locator('#msgs-topbar').evaluate(e => { e.scrollLeft = 0; });
  expect(await settled()).toEqual(before);
});

test('selecting a message puts one bar above the list and leaves the search field alone', async ({ page }) => {
  await openLog(page);
  const width = async () => Math.round((await page.locator('#msgs-search').boundingBox())!.width);
  const before = await width();
  await page.locator('#msgs-list .pm-check').first().click();
  await expect(page.locator('#msgs-selbar')).toContainText('1 selected');
  expect(await width()).toBe(before);
  const bar = (await page.locator('#msgs-selbar').boundingBox())!, list = (await page.locator('#msgs-list').boundingBox())!;
  expect(bar.y + bar.height).toBeLessThanOrEqual(list.y);
  await expect(page.locator('#msgs-list .msg-item').first()).toHaveClass(/\bsel\b/);
});

test('the sidebar sits on the page ground, and the search filters show icons, not markup', async ({ page }) => {
  await openLog(page);
  if (page.viewportSize()!.width <= 600) await page.locator('#msgs-topbar .cv-back').click();
  const ground = await page.evaluate(() => { const p = document.createElement('i'); p.style.background = 'var(--bg)'; document.body.append(p); const c = getComputedStyle(p).backgroundColor; p.remove(); return c; });
  expect(await css(page, '#cv-side', 'background-color')).toBe(ground);
  await page.locator('#cv-search').click();
  const chips = page.locator('#cv-sq .cv-sq-chip');
  await expect(chips).toHaveCount(4);
  expect((await chips.allTextContents()).map(t => t.trim())).toEqual(['From', 'In', 'Time', 'Has']);
  await expect(chips.locator('svg')).toHaveCount(4);
});
