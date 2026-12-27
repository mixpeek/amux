// A worker's terminal under a finger (owner, 2026-12-26: "on phone when I switch
// to terminal view I cant scroll and do all the shit as if its a native terminal").
//
// Chromium gets real touch input over CDP, because the fault was the browser
// taking a real drag away from the page: events made by a script never lose it.
// WebKit has no such door, so there the same gestures are dispatched as events.
// The terminal is a real shell on the test server, as in worker-terminal-input.
import { test, expect, type Page } from './fixtures';

const A = 'wt-touch';
declare const _wt: any;
test.describe.configure({ timeout: 150_000 });
// The mobile project is a narrow window with a mouse; this one has a finger.
test.use({ hasTouch: true });
test.skip(({ page }) => page.viewportSize()!.width > 600, 'a finger is a phone');

type P = { x: number; y: number };
async function finger(page: Page) {
  const cdp = page.context().browser()?.browserType().name() === 'chromium' ? await page.context().newCDPSession(page) : null;
  // The finger's own clock. A loaded machine delays each step by more than a flick
  // lasts, and the page reads speed from the events' times, as it does on a phone.
  let clock = 0;
  const send = (type: 'Start' | 'Move' | 'End', points: P[], after = 16) => {
    clock = type === 'Start' ? Date.now() / 1000 : clock + after / 1000;
    if (cdp) return cdp.send('Input.dispatchTouchEvent', { type: ('touch' + type) as any, touchPoints: points.map((p, id) => ({ ...p, id })), timestamp: clock });
    return page.evaluate(([type, points, stamp]) => {
      const w = window as any, list = (points as P[]).map((p, i) => ({ identifier: i, clientX: p.x, clientY: p.y }));
      if (type === 'Start') w._touchOn = document.elementFromPoint(list[0].clientX, list[0].clientY);
      const ev = Object.assign(new Event('touch' + (type as string).toLowerCase(), { bubbles: true, cancelable: true }), { touches: list });
      Object.defineProperty(ev, 'timeStamp', { value: stamp });
      w._touchOn.dispatchEvent(ev);
    }, [type, points, clock * 1000] as const);
  };
  return {
    /** Down at `from`, to `to` over `ms`, and up. */
    async drag(from: P, to: P, ms = 200, holdFirst = 0) {
      const steps = Math.max(4, Math.round(ms / 16));
      await send('Start', [from]);
      if (holdFirst) await page.waitForTimeout(holdFirst);
      for (let i = 1; i <= steps; i++) { await send('Move', [{ x: from.x + (to.x - from.x) * i / steps, y: from.y + (to.y - from.y) * i / steps }], i === 1 ? 16 + holdFirst : 16); await page.waitForTimeout(16); }
      await send('End', [], ms > 500 ? 120 : 16);   // set down, or flicked
    },
    async pinch(c: P, from: number, to: number) {
      const two = (d: number) => [{ x: c.x - d / 2, y: c.y }, { x: c.x + d / 2, y: c.y }];
      await send('Start', two(from));
      for (let i = 1; i <= 8; i++) { await send('Move', two(from + (to - from) * i / 8)); await page.waitForTimeout(16); }
      await send('End', []);
    },
  };
}

const at = (page: Page) => page.evaluate(() => { const b = _wt.term.buffer.active; return { top: b.viewportY, base: b.baseY, cell: _wt.term.element.querySelector('.xterm-screen').clientHeight / _wt.term.rows }; });

async function open(page: Page) {
  const typed: string[] = [];
  await page.addInitScript(n => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.setItem('amux_worker_input:' + n, 'terminal'); }, A);
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: [{ name: A, dir: '/tmp/wt', running: true, status: 'idle', renderer: 'terminal', flags: '', steering: [] }] }));
  await page.route(/\/api\/sessions\/wt-touch\/peek\?/, r => r.fulfill({ json: { name: A, output: '', history: '', pane_cols: 100 } }));
  await page.route(/\/api\/terminal\/create$/, r => { const b = r.request().postDataJSON(); return r.continue({ postData: JSON.stringify({ cols: b.cols, rows: b.rows }) }); });
  await page.goto('/');
  await page.waitForFunction(n => typeof (window as any).openPeek === 'function' && (globalThis as any).eval('sessions').some((s: any) => s.name === n), A);
  await page.evaluate(n => (window as any).openPeek(n), A);
  await page.waitForFunction(() => _wt.state === 'open' && _wt.id, null, { timeout: 60_000 });
  await page.evaluate(() => { const send = _wt.send; (window as any)._sent = []; _wt.send = (d: string) => { (window as any)._sent.push(d); send(d); }; _wt.send("clear; for i in $(seq 1 400); do echo row-$i word-$i; done\r"); });
  await expect.poll(async () => (await at(page)).base, { timeout: 20_000 }).toBeGreaterThan(300);
  await page.waitForTimeout(400);
  const box = (await page.locator('#peek-term').boundingBox())!;
  return { typed, box, mid: { x: box.x + box.width * 0.4, y: box.y + box.height / 2 } };
}

test('a drag scrolls with the finger, line for line', async ({ page }) => {
  const { box } = await open(page), hand = await finger(page), was = await at(page);
  const from = { x: box.x + box.width / 2, y: box.y + box.height * 0.2 }, px = box.height * 0.6;
  await hand.drag(from, { x: from.x, y: from.y + px }, 700);
  await page.waitForTimeout(300);
  const now = await at(page), want = px / was.cell;
  expect(was.top - now.top, `a ${Math.round(px)} px drag is ${want.toFixed(1)} lines`).toBeGreaterThan(want - 2);
  expect(was.top - now.top).toBeLessThan(want + 2);
  // And back down, the way it came.
  await hand.drag({ x: from.x, y: from.y + px }, from, 700);
  await page.waitForTimeout(300);
  expect(Math.abs((await at(page)).top - was.top)).toBeLessThanOrEqual(2);
});

test('a flick glides on after the finger lifts, a touch stops it, and one tap returns to the latest', async ({ page }) => {
  const { box } = await open(page), hand = await finger(page), was = await at(page);
  const from = { x: box.x + box.width / 2, y: box.y + box.height * 0.3 };
  await hand.drag(from, { x: from.x, y: from.y + 160 }, 110);
  const lifted = (await at(page)).top;
  await page.waitForTimeout(250);
  const gliding = (await at(page)).top;
  expect(gliding, 'it goes on by itself').toBeLessThan(lifted - 3);
  await hand.drag(from, from, 16);
  const stopped = (await at(page)).top;
  await page.waitForTimeout(400);
  expect((await at(page)).top, 'the touch stopped it').toBe(stopped);
  expect(await page.evaluate(() => document.activeElement === _wt.term.textarea), 'scrolling does not raise the keyboard').toBe(false);
  await page.locator('.term-latest').click();
  await expect.poll(async () => { const n = await at(page); return n.base - n.top; }).toBe(0);
  await expect(page.locator('.term-latest')).toBeHidden();
  expect(was.top).toBeGreaterThan(300);
});

test('output that arrives while reading back does not pull the page down', async ({ page }) => {
  const { box } = await open(page), hand = await finger(page);
  const from = { x: box.x + box.width / 2, y: box.y + box.height * 0.2 };
  await hand.drag(from, { x: from.x, y: from.y + 200 }, 700);
  await page.waitForTimeout(200);
  const was = await at(page);
  await page.evaluate(() => _wt.send('for i in 1 2 3 4 5; do echo later-$i; done\r'));
  await expect.poll(async () => (await at(page)).base).toBeGreaterThan(was.base + 3);
  expect((await at(page)).top).toBe(was.top);
  await expect(page.locator('.term-latest')).toBeVisible();
});

test('hold selects a word, dragging on extends it, and Copy copies it', async ({ page, browserName }, info) => {
  if (browserName === 'chromium') await page.context().grantPermissions(['clipboard-read', 'clipboard-write']);
  const { box } = await open(page), hand = await finger(page), { cell } = await at(page);
  const left = box.x + 30, y = box.y + cell * 6;
  await hand.drag({ x: left, y }, { x: left, y }, 16, 550);
  const word = await page.evaluate(() => _wt.term.getSelection());
  expect(word).toMatch(/^row-\d+$/);
  await expect(page.locator('.term-select-bar')).toBeVisible();
  await page.screenshot({ path: info.outputPath('select.png') });
  await hand.drag({ x: left, y }, { x: left + 60, y: y + cell * 2 }, 200, 550);
  const more = await page.evaluate(() => _wt.term.getSelection());
  expect(more.split('\n').length, more).toBe(3);
  if (browserName === 'chromium') {
    await page.locator('.term-select-bar button', { hasText: 'Copy' }).click();
    await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toBe(more);
    await expect(page.locator('.term-select-bar')).toBeHidden();
    await page.evaluate(() => navigator.clipboard.writeText('echo pasted-here'));
    await page.locator('#peek-term-keys button[aria-label="Paste"]').click();
    await expect.poll(() => page.evaluate(() => (window as any)._sent.join(''))).toContain('echo pasted-here');
  }
});

test('two fingers change the text size, and it is kept', async ({ page }) => {
  const { mid } = await open(page), hand = await finger(page);
  const size = () => page.evaluate(() => [_wt.term.options.fontSize, _wt.term.cols]);
  const [was, cols] = await size();
  await hand.pinch(mid, 100, 170);
  await expect.poll(async () => (await size())[0]).toBeGreaterThan(was + 3);
  await expect.poll(async () => (await size())[1], 'bigger text, fewer columns').toBeLessThan(cols);
  expect(await page.evaluate(() => Number(localStorage.getItem('amux_term_fontsize')))).toBe((await size())[0]);
});

test('a full-screen program that takes the mouse scrolls itself', async ({ page }) => {
  const { box } = await open(page), hand = await finger(page);
  await page.evaluate(() => { _wt.term.write('\x1b[?1000h\x1b[?1006h'); });
  await page.waitForTimeout(100);
  await page.evaluate(() => { (window as any)._sent.length = 0; });
  const from = { x: box.x + box.width / 2, y: box.y + box.height * 0.3 };
  await hand.drag(from, { x: from.x, y: from.y + 120 }, 700);
  const sent = await page.evaluate(() => (window as any)._sent.join(''));
  expect(sent.match(/\x1b\[<64;/g)?.length, 'wheel-up reports, one a line').toBeGreaterThan(4);
});

test('the key bar: an arrow does not raise the keyboard, a held one repeats, and one key shows or hides it', async ({ page }) => {
  await open(page);
  const focused = () => page.evaluate(() => document.activeElement === _wt.term.textarea);
  await page.evaluate(() => { _wt.term.blur(); (window as any)._sent.length = 0; });
  const up = page.locator('#peek-term-keys button[aria-label="Up arrow"]');
  const count = () => page.evaluate(() => (window as any)._sent.filter((s: string) => /^\x1b[[O]A$/.test(s)).length);
  await up.tap(); await expect.poll(count).toBe(1);
  expect(await focused()).toBe(false);
  await up.dispatchEvent('pointerdown', { pointerType: 'touch' });
  await expect.poll(count, 'it repeats while held').toBeGreaterThan(4);
  await up.dispatchEvent('pointerup');
  const ups = await count();
  await page.waitForTimeout(300);
  expect(await count(), 'it stops when let go').toBe(ups);
  const keyboard = page.locator('#peek-term-keys button[aria-label="Show or hide the keyboard"]');
  await keyboard.tap(); await expect.poll(focused).toBe(true);
  await keyboard.tap(); await expect.poll(focused).toBe(false);
  // Safari holds a tap back to see whether a second one makes it a zoom.
  expect(await keyboard.evaluate(b => getComputedStyle(b).touchAction)).toBe('manipulation');
  // A mouse on the same bar goes on typing.
  await up.click(); expect(await focused()).toBe(true);
});
