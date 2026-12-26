// The Screens tab (docs/design/screens.md): see and use a computer from here.
//
// The computer is the only fake: a second page plays the Mac app's part, over
// the same two sockets the app opens, and sends JPEG pictures because the
// browsers these tests run in cannot decode H.264. The list, the relay, the
// engine in its worker, the gestures and the keys are the shipping code. The
// H.264 path and real hosts are proven by scripts/screens-bench.mjs and
// crates/amux-screens/tests/x11_live.rs.
import { test, expect, Page, BrowserContext } from './fixtures';

const W = 960, H = 600;
const phone = (name: string) => name !== 'desktop';

async function ready(page: Page) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).switchView === 'function' && typeof (window as any)._screensEnter === 'function');
}

/** A computer that draws a page of colour and writes down everything it is told. */
async function computer(page: Page, context: BrowserContext, id: string, hello: Record<string, unknown> = {}): Promise<Page> {
  // A bare page on the same origin is enough for two sockets, and loads at once.
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN || '');
  const p = await context.newPage();
  await p.goto('/manifest.json');
  await p.evaluate(([hostId, w, h, extra, tok]) => {
    const win = window as any, url = (path: string) => 'wss://' + location.host + path + (path.includes('?') ? '&' : '?') + '_token=' + encodeURIComponent(tok as string);
    win.__got = []; win.__sessions = [];
    const frame = async (n: number, key: boolean) => {
      const c = document.createElement('canvas'); c.width = w as number; c.height = h as number;
      const g = c.getContext('2d')!; g.fillStyle = '#2050c0'; g.fillRect(0, 0, c.width, c.height); g.fillStyle = '#fff'; g.fillRect((n * 7) % c.width, 40, 60, 60);
      const jpg = await (await new Promise<Blob>((r) => c.toBlob((b) => r(b!), 'image/jpeg', .7))).arrayBuffer();
      const out = new Uint8Array(16 + jpg.byteLength), v = new DataView(out.buffer);
      v.setUint8(0, 1); v.setUint8(1, key ? 1 : 0); v.setUint32(4, n); v.setFloat64(8, performance.now()); out.set(new Uint8Array(jpg), 16);
      return out;
    };
    const control = new WebSocket(url('/api/screens/host'));
    control.onopen = () => control.send(JSON.stringify({ t: 'hello', id: hostId, name: 'Studio Mac', os: 'mac', enabled: true, capture: true, control: true, ...(extra as object) }));
    control.onmessage = (e) => {
      const m = JSON.parse(e.data); if (m.t !== 'open') return;
      const s = new WebSocket(url('/api/screens/host/session?id=' + m.session)); win.__sessions.push(s);
      let seq = 0, acked = 0, timer: any = 0;
      s.onmessage = (ev) => {
        const x = JSON.parse(ev.data);
        if (x.t === 'ping') { s.send(JSON.stringify({ t: 'pong', at: x.at, host: performance.now() })); return; }
        if (x.t === 'ack') { acked = x.seq; return; }
        win.__got.push(x);
        if (x.t !== 'start') return;
        s.send(JSON.stringify({ t: 'displays', current: '1', displays: [{ id: '1', name: 'Built-in', w, h, main: true }, { id: '2', name: 'Side', w, h }] }));
        s.send(JSON.stringify({ t: 'config', codec: 'jpeg', w, h }));
        s.send(JSON.stringify({ t: 'cursor', rgba: btoa(String.fromCharCode(...new Array(16 * 16 * 4).fill(255))), w: 16, h: 16, hx: 0, hy: 0 }));
        s.send(JSON.stringify({ t: 'pos', x: .5, y: .5 }));
        clearInterval(timer);
        timer = setInterval(async () => {
          if (s.readyState !== 1) { clearInterval(timer); return; }
          if (seq - acked < 3) { const f = await frame(++seq, seq === 1); if (s.readyState === 1) s.send(f); }
        }, 40);
      };
    };
  }, [id, W, H, hello, token] as const);
  return p;
}
const got = (host: Page, t: string) => host.evaluate((k) => (window as any).__got.filter((m: any) => m.t === k), t);
const clear = (host: Page) => host.evaluate(() => { (window as any).__got.length = 0; });

async function open(page: Page, id: string) {
  await page.evaluate(() => (window as any).switchView('screens'));
  await page.waitForTimeout(500);   // a place enters the history 350 ms after it opens
  await page.locator(`.scr-card[data-id="${id}"]`).click();
  await expect(page.locator('.scr-live')).toHaveAttribute('data-status', 'live', { timeout: 15000 });
  await page.waitForFunction(() => parseFloat((document.querySelector('.scr-pic') as HTMLElement).style.width) > 0);
}
type Point = [number, number];
/** Fingers down, along `path`, and up. Each step is the list of fingers at that moment. */
async function fingers(page: Page, path: Point[][], hold = 0) {
  await page.evaluate(async ([steps, ms]) => {
    const el = document.querySelector('.scr-stage')!;
    const fire = (type: string, l: any) => {
      const e = new Event(type, { bubbles: true, cancelable: true });
      Object.defineProperty(e, 'touches', { value: l.map(([x, y]: number[]) => ({ clientX: x, clientY: y })) });
      el.dispatchEvent(e);
    };
    fire('touchstart', steps[0]);
    if (ms) await new Promise((r) => setTimeout(r, ms));
    for (const s of steps.slice(1)) { fire('touchmove', s); await new Promise((r) => setTimeout(r, 10)); }
    fire('touchend', []);
  }, [path, hold] as [Point[][], number]);
}

test('a computer is listed, opened, used and closed', async ({ page, context }, info) => {
  const id = 'mac-open-' + info.project.name;
  await ready(page);
  const host = await computer(page, context, id);
  await open(page, id);
  const small = phone(info.project.name);

  // A phone gives the picture every pixel; a desktop keeps amux around it.
  const live = (await page.locator('.scr-live').boundingBox())!, view = page.viewportSize()!;
  if (small) expect(live).toEqual({ x: 0, y: 0, width: view.width, height: view.height });
  else expect(live.x + live.width).toBeLessThanOrEqual(view.width);
  // The whole computer is in sight, in its own shape.
  const pic = (await page.locator('.scr-pic').boundingBox())!;
  expect(pic.width / pic.height).toBeCloseTo(W / H, 1);
  expect(pic.width).toBeLessThanOrEqual(live.width + 1);
  // One row of controls, each big enough for a finger, inside the screen.
  const buttons = await page.locator('.scr-bar .scr-btn:visible').evaluateAll((l) => l.map((b) => b.getBoundingClientRect().toJSON()));
  expect(new Set(buttons.map((b) => Math.round(b.top))).size).toBe(1);
  for (const b of buttons) {
    expect(b.width).toBeGreaterThanOrEqual(44); expect(b.height).toBeGreaterThanOrEqual(44);
    expect(b.left).toBeGreaterThanOrEqual(0); expect(b.right).toBeLessThanOrEqual(view.width);
  }
  await info.attach('live', { body: await page.screenshot(), contentType: 'image/png' });

  // It asks for pictures at the size they are shown.
  const start = (await got(host, 'start'))[0];
  const dpr = await page.evaluate(() => Math.min(devicePixelRatio, 3));
  expect(Math.abs(start.w - live.width * dpr)).toBeLessThan(4 * dpr);

  if (!small) {
    await clear(host);
    await page.mouse.move(pic.x + pic.width * .25, pic.y + pic.height * .75);
    await page.mouse.click(pic.x + pic.width * .25, pic.y + pic.height * .75);
    await expect.poll(async () => (await got(host, 'b')).length).toBe(2);
    const [down, up] = await got(host, 'b');
    expect([down.d, up.d, down.b]).toEqual([1, 0, 0]);
    expect(down.x).toBeCloseTo(.25, 1); expect(down.y).toBeCloseTo(.75, 1);
    await page.keyboard.press('Shift+A');
    await expect.poll(async () => (await got(host, 'k')).map((k: any) => k.k + k.d)).toEqual(['Shift1', 'A1', 'A0', 'Shift0']);
  }
  // Back is Close: the list again, and the far end is told.
  await page.waitForTimeout(500);
  await page.goBack();
  await expect(page.locator('.scr-live')).toHaveCount(0);
  await expect(page.locator('.scr-card').first()).toBeVisible();
  await expect.poll(() => host.evaluate(() => (window as any).__sessions[0].readyState)).toBe(3);
  await info.attach('list', { body: await page.screenshot(), contentType: 'image/png' });
});

test('fingers: move, click, right click, scroll, drag, zoom, and the missing keys', async ({ page, context }, info) => {
  test.skip(!phone(info.project.name), 'a phone');
  const id = 'mac-touch-' + info.project.name;
  await ready(page);
  const host = await computer(page, context, id);
  await open(page, id);
  const { width, height } = page.viewportSize()!, cx = width / 2, cy = height / 2;
  const buttons = async () => (await got(host, 'b')).map((b: any) => [b.b, b.d]);

  await clear(host);
  await fingers(page, [[[cx, cy]], [[cx + 12, cy]], [[cx + 24, cy]], [[cx + 40, cy]]]);
  await expect.poll(async () => ((await got(host, 'm')).at(-1) || {}).x).toBeGreaterThan(.55);
  expect(await buttons()).toEqual([]);                          // moving does not click

  const at = await page.evaluate(() => (window as any).AmuxScreens.live.x);
  await fingers(page, [[[40, 300]]]);                           // a tap clicks where the pointer is
  await expect.poll(buttons).toEqual([[0, 1], [0, 0]]);
  expect((await got(host, 'b'))[0].x).toBeCloseTo(at, 2);

  await clear(host);
  await fingers(page, [[[cx, cy], [cx + 60, cy]]]);              // two fingers: a right click
  await expect.poll(buttons).toEqual([[2, 1], [2, 0]]);

  await clear(host);
  await fingers(page, [0, 12, 30, 50, 70].map((d) => [[cx, cy + d], [cx + 60, cy + d]] as Point[]));
  // It begins, moves, ends, then glides to a stop.
  await expect.poll(async () => (await got(host, 'w')).map((w: any) => w.p)).toContain('mend');
  const wheel = await got(host, 'w');
  expect(wheel[0].p).toBe('begin');
  expect(wheel.reduce((n: number, w: any) => n + w.dy, 0)).toBeLessThan(-60);

  await clear(host);
  await page.waitForTimeout(420);
  await fingers(page, [[[cx, cy]], [[cx + 20, cy]], [[cx + 40, cy]]], 520);   // hold, then drag
  await expect.poll(async () => (await got(host, 'b')).map((b: any) => b.d)).toEqual([1, 0]);

  await fingers(page, [30, 40, 60, 80].map((d) => [[cx - d, cy], [cx + d, cy]] as Point[]));
  await expect.poll(() => page.evaluate(() => (window as any).AmuxScreens.live.z)).toBeGreaterThan(1.8);
  // Sharper pictures are asked for once the pinch settles.
  await expect.poll(async () => ((await got(host, 'rate')).at(-1) || { w: 0 }).w).toBeGreaterThan(width * 1.4);

  await clear(host);
  await page.evaluate(() => (window as any).AmuxScreens.live.typing(true));
  expect((await page.locator('.scr-keys').boundingBox())!.height).toBeLessThanOrEqual(48);
  const type = (text: string) => page.evaluate((s) => {
    const t = document.querySelector('.scr-type') as HTMLTextAreaElement;
    t.value = '  ' + s; t.dispatchEvent(new InputEvent('input', { inputType: 'insertText', data: s }));
  }, text);
  await page.locator('.scr-keys [data-key=Meta]').click();
  await expect(page.locator('.scr-keys [data-key=Meta]')).toHaveAttribute('aria-pressed', 'true');
  await type('c');                                               // ⌘ from the row, C from the keyboard
  await expect.poll(async () => (await got(host, 'k')).map((k: any) => k.k + k.d + ':' + k.m)).toEqual(['Meta1:8', 'c1:8', 'c0:8', 'Meta0:0']);
  await expect(page.locator('.scr-keys [data-key=Meta]')).toHaveAttribute('aria-pressed', 'false');
  await type('hé');
  await expect.poll(async () => (await got(host, 'text')).map((k: any) => k.s)).toEqual(['hé']);
  await info.attach('typing', { body: await page.screenshot(), contentType: 'image/png' });
});

test('a dropped connection comes back by itself, with the last picture still up', async ({ page, context }, info) => {
  const id = 'mac-drop-' + info.project.name;
  await ready(page);
  const host = await computer(page, context, id);
  await open(page, id);
  await page.evaluate(() => {
    const w = window as any; w.__seen = [];
    new MutationObserver(() => w.__seen.push([w.AmuxScreens.live.el.dataset.status, getComputedStyle(document.querySelector('.scr-wait')!).display]))
      .observe(document.querySelector('.scr-live')!, { attributes: true, attributeFilter: ['data-status'] });
  });
  await host.evaluate(() => (window as any).__sessions[0].close());
  await expect.poll(() => host.evaluate(() => (window as any).__sessions.length)).toBe(2);
  await expect(page.locator('.scr-live')).toHaveAttribute('data-status', 'live', { timeout: 5000 });
  // Coming back to the page (another app, a locked phone) after the connection
  // died unseen takes its own way in, and must end live as well.
  await page.evaluate(() => (window as any).AmuxScreens.live.engine({ t: 'pause' }));
  await host.evaluate(() => (window as any).__sessions[1].close());
  await page.evaluate(() => (window as any).AmuxScreens.live.engine({ t: 'resume' }));
  await expect.poll(() => host.evaluate(() => (window as any).__sessions.length)).toBeGreaterThan(2);
  await expect(page.locator('.scr-live')).toHaveAttribute('data-status', 'live', { timeout: 10000 });
  // It said so, and never covered the picture with the connecting screen.
  const seen = await page.evaluate(() => (window as any).__seen);
  expect(seen.map((s: string[]) => s[0])).toContain('reconnecting');
  expect(new Set(seen.map((s: string[]) => s[1]))).toEqual(new Set(['none']));
});

test('only the owner opens a computer, and one that is not ready says why', async ({ page, context }, info) => {
  const id = 'mac-off-' + info.project.name;
  await ready(page);
  await computer(page, context, id, { capture: false, why: 'Allow Amux under Screen Recording in System Settings on that Mac' });
  await page.evaluate(() => (window as any).switchView('screens'));
  const card = page.locator(`.scr-card[data-id="${id}"]`);
  await expect(card).toContainText('Screen Recording');
  await card.click({ force: true });   // aria-disabled, and it still says why
  await expect(page.locator('.scr-live')).toHaveCount(0);
  const asWorker = await page.evaluate(async () => (await fetch('/api/screens', { headers: { 'X-Amux-Session': 'some-worker' } })).status);
  expect(asWorker).toBe(403);
});
