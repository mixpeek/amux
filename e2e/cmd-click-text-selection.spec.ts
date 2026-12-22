import { test, expect } from './fixtures';

// Owner, 2026-12-22: "When I select text and press cmd c it opens a new tab
// that a bug." A Cmd/Ctrl click on a worker card opens the worker in a new tab
// (owner, 2026-12-16). The click that ends a text selection over a card was
// read the same way. Now a press that dragged, or a click that leaves text
// selected, keeps the selection and opens nothing.
const WORKERS = [
  { name: 'has-output', running: true, status: 'idle', dir: '/tmp', preview_lines: ['$ make test', 'all forty tests passed'] },
];

async function boot(page: import('@playwright/test').Page) {
  await page.context().route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: WORKERS }));
  await page.goto('/#view=sessions');
  await page.waitForFunction(() => typeof (window as any)._openHashInNewTab === 'function');
  await expect(page.locator('.card[data-session="has-output"]')).toBeVisible({ timeout: 15_000 });
  await page.evaluate(() => {
    (window as any).toggle('has-output');
    (window as any).__opened = [];
    (window as any)._openHashInNewTab = (h: string) => { (window as any).__opened.push(h); return 'test'; };
  });
  await expect(page.locator('.card[data-session="has-output"] .card-preview-lines')).toContainText('forty');
}

// One gesture on the card's preview text: press at `from`, optionally select
// the text, release and click at `to`, with Cmd held at the click.
async function gesture(page: import('@playwright/test').Page, opts: { moved: boolean; select: boolean }) {
  return page.locator('.card[data-session="has-output"] .card-preview-lines').evaluate((el, o) => {
    window.getSelection()!.removeAllRanges();
    const r = el.getBoundingClientRect();
    const x = r.left + 8, y = r.top + 6;
    el.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, button: 0, clientX: x, clientY: y }));
    if (o.select) { const range = document.createRange(); range.selectNodeContents(el); window.getSelection()!.addRange(range); }
    const cx = o.moved ? x + 60 : x;
    el.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, button: 0, metaKey: true, clientX: cx, clientY: y }));
    const out = { opened: [...(window as any).__opened], selected: String(window.getSelection()).length > 0 };
    (window as any).__opened = [];
    return out;
  }, opts);
}

test('a Cmd-click that ends a text selection keeps the text and opens no tab', async ({ page }) => {
  await boot(page);
  expect(await gesture(page, { moved: true, select: true })).toEqual({ opened: [], selected: true });
  expect(await gesture(page, { moved: false, select: true }), 'a double-click selection, no movement').toEqual({ opened: [], selected: true });
  expect(await gesture(page, { moved: true, select: false }), 'a drag that selected nothing').toEqual({ opened: [], selected: false });
});

test('a plain Cmd-click on the card still opens the worker in a new tab', async ({ page }) => {
  await boot(page);
  expect(await gesture(page, { moved: false, select: false })).toEqual({ opened: ['#peek=has-output'], selected: false });
});
