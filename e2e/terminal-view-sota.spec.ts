// The top-level Terminal view against a real shell (owner, 2026-12-25: "Test and
// fix amux terminal make sure its sota"). Each test pins one fix from
// docs/perf/terminal-hillclimb-2026-12-25.md; scripts/terminal-bench.mjs has the
// numbers. The shell is a real PTY on the e2e server (/api/terminal), so what is
// asserted is what the shell received, not what the page meant to send.
import { test, expect, type Page } from './fixtures';
import crypto from 'node:crypto';

async function connect(page: Page, host = '', transport = '') {
  await page.addInitScript(t => {
    localStorage.setItem('amux_walkthrough_done', '1');
    if (t) localStorage.setItem('amux_term_transport', t); else localStorage.removeItem('amux_term_transport');
  }, transport);
  await page.goto('/#view=terminal');
  await page.waitForFunction("typeof _termConnect === 'function' && typeof Terminal === 'function'");
  await expect(page.locator('#term-connect-btn')).toBeVisible();
  await page.fill('#term-host', host);
  await page.click('#term-connect-btn');
  await page.waitForFunction('typeof _term !== "undefined" && _term && _termId', null, { timeout: 30_000 });
}

// Lines of the terminal's buffer, newest last.
const lines = (page: Page) => page.evaluate(() => {
  const b = _term.buffer.active, out: string[] = [];
  for (let i = 0; i < b.length; i++) out.push(b.getLine(i)!.translateToString(true));
  return out;
});
async function waitLine(page: Page, prefix: string, timeout = 20_000) {
  await expect.poll(async () => (await lines(page)).find(l => l.startsWith(prefix)) || '', { timeout }).not.toBe('');
  return (await lines(page)).reverse().find(l => l.startsWith(prefix))!;
}
const type = (page: Page, s: string) => page.evaluate(t => _term.input(t, true), s);

declare const _term: any;

// A real shell on a loaded CI box can take a while to print its first prompt.
test.describe.configure({ timeout: 90_000 });

// Both transports: the socket (the default) and the long-poll with its HTTP
// input sender, which a page falls back to when the socket cannot open.
for (const transport of ['websocket', 'poll']) {
  test(`fast keys reach the shell in order, in a handful of requests (${transport})`, async ({ page }) => {
    await connect(page, '', transport === 'poll' ? 'poll' : '');
    await page.waitForTimeout(500);
    let inputs = 0;
    page.on('request', r => { if (/\/api\/terminal\/[^/]+\/input$/.test(r.url())) inputs++; });
    const F = '/tmp/amux-e2e-burst-' + Date.now();
    await type(page, `stty -echo; head -c 200 > ${F}; stty echo; echo BURST_OK $(shasum < ${F} | cut -c1-12); rm -f ${F}\r`);
    await page.waitForTimeout(400);
    const sent = Array.from({ length: 200 }, (_, i) => String.fromCharCode(33 + (i * 7) % 90)).join('');
    const before = inputs;
    await page.evaluate(s => { for (const ch of s) _term.input(ch, true); _term.input('\r', true); }, sent);
    const line = await waitLine(page, 'BURST_OK');
    const want = crypto.createHash('sha1').update(sent).digest('hex').slice(0, 12);
    expect(line.split(/\s+/)[1], 'the shell read the 200 keys in the order they were typed').toBe(want);
    // One request per key was 200 here, and they overtook each other.
    expect(inputs - before, 'keys are coalesced while a request is in flight').toBeLessThan(60);
    if (transport === 'poll') expect(inputs - before, 'the poll page sent its keys over HTTP').toBeGreaterThan(0);
    else expect(inputs - before, 'the socket page sent its keys over the socket').toBe(0);
  });
}

test('the prompt row fits inside the terminal box', async ({ page }) => {
  await connect(page);
  await page.waitForTimeout(800);
  const m = await page.evaluate(() => {
    const box = document.getElementById('term-container')!.getBoundingClientRect();
    const rows = document.querySelector('#term-container .xterm-screen')!.getBoundingClientRect();
    return { box_bottom: box.bottom, rows_bottom: rows.bottom };
  });
  // Container padding counted as room for a row: the last row (the prompt) was cut off.
  expect(m.rows_bottom, JSON.stringify(m)).toBeLessThanOrEqual(m.box_bottom + 1);
});

test('Find searches the scrollback and counts matches', async ({ page }) => {
  await connect(page);
  await type(page, `seq -f "ROW_%g" 1 400; echo SEQ_''END\r`);
  await waitLine(page, 'SEQ_END');
  await page.getByRole('button', { name: 'Find in scrollback' }).click();
  const q = page.locator('#term-search-q');
  await expect(q).toBeVisible();
  await q.fill('ROW_37');
  // ROW_37 and ROW_370..379: eleven rows.
  await expect(page.locator('#term-search-n')).toHaveText(/of 11$/);
  await q.press('Escape');
  await expect(page.locator('#term-search')).toBeHidden();
});

test('a host runs ssh in the shell, and the status names what ran', async ({ page }) => {
  await connect(page, 'nobody@amux-e2e.invalid');
  await expect(page.locator('#term-status-text')).toHaveText(/ssh nobody@amux-e2e\.invalid|Disconnected/);
  // The host used to be sent, ignored by the server, and claimed by the status.
  await expect.poll(async () => (await lines(page)).join('\n'), { timeout: 20_000 })
    .toMatch(/ssh -- nobody@amux-e2e\.invalid|Could not resolve hostname|ssh: /);
});

test('a reload reattaches the same shell', async ({ page }) => {
  await connect(page);
  const mark = 'K' + Date.now();
  await type(page, `export AMUX_E2E_MARK=${mark}; echo SET_''OK\r`);
  await waitLine(page, 'SET_OK');
  const id = await page.evaluate('_termId');
  await page.reload();
  await page.waitForFunction('typeof _term !== "undefined" && _term && _termId', null, { timeout: 30_000 });
  expect(await page.evaluate('_termId')).toBe(id);
  await type(page, 'echo GOT_$AMUX_E2E_MARK\r');
  await waitLine(page, 'GOT_' + mark);
});

test('phone: one toolbar row, a key bar, and the terminal keeps most of the screen', async ({ page }) => {
  await connect(page);
  const vw = page.viewportSize()!.width;
  const m = await page.evaluate(() => {
    const tb = document.querySelector('#terminal-view .term-toolbar')!.getBoundingClientRect();
    const keys = document.getElementById('term-keys')!;
    const box = document.getElementById('term-container')!.getBoundingClientRect();
    return { toolbar_h: tb.height, keys_shown: getComputedStyle(keys).display !== 'none',
      keys_h: keys.getBoundingClientRect().height, term_h: box.height, inner_h: innerHeight,
      overflow_x: document.documentElement.scrollWidth > innerWidth + 1 };
  });
  if (vw > 600) {
    expect(m.keys_shown, 'no key bar on a desktop').toBe(false);
    return;
  }
  expect(m.overflow_x, JSON.stringify(m)).toBe(false);
  expect(m.toolbar_h, 'one row of controls above the terminal: ' + JSON.stringify(m)).toBeLessThan(60);
  expect(m.keys_shown).toBe(true);
  expect(m.keys_h, 'one row of keys below it').toBeLessThan(60);
  expect(m.term_h / m.inner_h, JSON.stringify(m)).toBeGreaterThanOrEqual(0.5);
  // The up arrow recalls the last command, through the bar.
  await type(page, `echo ARROW_''ONE\r`);
  await waitLine(page, 'ARROW_ONE');
  await page.getByRole('button', { name: 'Up arrow' }).click();
  await type(page, '\r');
  await expect.poll(async () => (await lines(page)).filter(l => l.startsWith('ARROW_ONE')).length).toBe(2);
  // Ctrl, then c, is an interrupt.
  await type(page, 'sleep 30\r');
  await page.getByRole('button', { name: 'Control, applies to the next key' }).click();
  await type(page, 'c');
  await type(page, `echo AFTER_''CTRL\r`);
  await waitLine(page, 'AFTER_CTRL', 10_000);
});

test('font size follows the keyboard shortcut', async ({ page }) => {
  await connect(page);
  await page.evaluate(() => localStorage.removeItem('amux_term_fontsize'));
  const before = await page.evaluate('_term.options.fontSize') as number;
  await page.locator('#term-container .xterm-helper-textarea').focus();
  const mod = await page.evaluate('_HK_IS_MAC') ? 'Meta' : 'Control';
  await page.keyboard.press(mod + '+Equal');
  await expect.poll(() => page.evaluate('_term.options.fontSize')).toBe(before + 1);
  await page.keyboard.press(mod + '+Minus');
  await expect.poll(() => page.evaluate('_term.options.fontSize')).toBe(before);
});
