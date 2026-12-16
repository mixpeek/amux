// The Bluetooth tab (owner, 2026-12-15): connect a heart-rate strap, stream it
// to the server in real time, record sessions, and keep the screen on.
//
// The radio is the only fake here: navigator.bluetooth is replaced by a
// simulated strap that sends real Heart Rate Measurement packets. Parsing,
// the 1 s uploads, the server's store, its live stream (/api/bluetooth/live)
// and session grouping are the shipping code against the harness server.
// A real-hardware run is scripts/bluetooth-real-device.mjs.
import { test, expect, Page } from './fixtures';

async function fakeStrap(page: Page) {
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1');
    const w = window as any;
    w.__btChars = [];
    w.__wake = { requested: 0, released: 0 };
    class Char extends EventTarget {
      uuid: string; value: DataView | null = null;
      constructor(uuid: string) { super(); this.uuid = uuid; }
      async startNotifications() { w.__btChars.push(this); return this; }
      async readValue() { return new DataView(new Uint8Array([88]).buffer); }
    }
    const hr = new Char('00002a37-0000-1000-8000-00805f9b34fb');
    const bat = new Char('00002a19-0000-1000-8000-00805f9b34fb');
    const services = [
      { uuid: '0000180d-0000-1000-8000-00805f9b34fb', getCharacteristic: async () => hr },
      { uuid: '0000180f-0000-1000-8000-00805f9b34fb', getCharacteristic: async () => bat },
    ];
    const dev: any = new EventTarget();
    Object.assign(dev, {
      id: 'fake-strap-1', name: 'Fake HRM',
      gatt: {
        connected: false,
        connect: async () => { dev.gatt.connected = true; return { getPrimaryServices: async () => services }; },
        disconnect: () => { dev.gatt.connected = false; dev.dispatchEvent(new Event('gattserverdisconnected')); },
      },
    });
    Object.defineProperty(navigator, 'bluetooth', {
      configurable: true,
      value: { requestDevice: async (o: any) => { w.__btRequest = o; return dev; }, getDevices: async () => [] },
    });
    // flags 0x16: 8-bit bpm, contact detected, RR intervals present.
    w.__btEmit = (bpm: number, rrRaw: number) => {
      hr.value = new DataView(new Uint8Array([0x16, bpm, rrRaw & 0xff, rrRaw >> 8]).buffer);
      hr.dispatchEvent(new Event('characteristicvaluechanged'));
    };
    Object.defineProperty(navigator, 'wakeLock', {
      configurable: true,
      value: {
        request: async () => {
          w.__wake.requested++;
          const l: any = new EventTarget();
          l.release = async () => { w.__wake.released++; l.dispatchEvent(new Event('release')); };
          return l;
        },
      },
    });
  });
}

// GET through the page, which carries the owner bearer (the harness server
// does not auth-bypass loopback, so the bare request fixture gets a 401).
async function api(page: Page, path: string, text = false): Promise<any> {
  return page.evaluate(async ([p, t]) => { const r = await fetch(p as string); return t ? r.text() : r.json(); }, [path, text] as const);
}

async function openTab(page: Page) {
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).switchView === 'function' && typeof (window as any)._btInit === 'function');
  await page.evaluate(() => (window as any).switchView('bluetooth'));
  await expect(page.locator('#bluetooth-view')).toBeVisible();
}

test('Bluetooth: connect a strap, stream live, record a session, export CSV', async ({ page }) => {
  await fakeStrap(page);
  await openTab(page);
  await page.locator('#bt-record').evaluate((cb: HTMLInputElement) => { cb.checked = true; cb.dispatchEvent(new Event('change')); });
  await page.locator('#bt-scan-hr').click();
  const row = page.locator('.bt-dev[data-bt-id="fake-strap-1"]');
  await expect(row).toHaveAttribute('data-bt-state', 'connected');
  await expect(row).toContainText('Heart rate');
  expect(await page.evaluate(() => (window as any).__btRequest.filters[0].services)).toEqual(['heart_rate']);

  // 15 readings, 1024/1024 s RR each.
  for (let i = 0; i < 15; i++) {
    await page.evaluate(b => (window as any).__btEmit(b, 1024), 120 + i);
    await page.waitForTimeout(80);
  }
  await expect(row.locator('.bt-bpm')).toContainText('134');

  // Real time: the reading comes back through the server's live stream.
  await expect(page.locator('#bt-live .bt-live-bpm').first()).toContainText('134', { timeout: 10000 });
  await expect(page.locator('#bt-live')).toContainText('recording');

  // Stored, with RR intervals parsed to milliseconds.
  await expect.poll(async () => {
    const j = await api(page, '/api/bluetooth/samples?kind=heart_rate&device=fake-strap-1');
    return j.samples.length;
  }, { timeout: 10000 }).toBe(15);
  const j = await api(page, '/api/bluetooth/samples?kind=heart_rate&device=fake-strap-1');
  expect(j.samples[0].rr).toEqual([1000]);
  expect(j.samples[0].source).toMatch(/chrome|edge/);
  const bat = await api(page, '/api/bluetooth/samples?kind=battery');
  expect(bat.samples[0].value).toBe(88);

  // A session, listed in the tab, with a CSV export.
  await page.evaluate(() => (window as any)._btLoadSessions());
  const sess = page.locator('.bt-session').first();
  await expect(sess).toContainText('max 134 bpm');
  const href = await sess.locator('a').getAttribute('href');
  const csv = await api(page, href!, true);
  expect(csv.split('\n')[0]).toBe('ts,iso,device,device_name,source,kind,value,rr_ms');
  expect(csv).toContain('"Fake HRM"');

  // Disconnect is clean.
  await row.locator('button').click();
  await expect(row).toHaveAttribute('data-bt-state', 'disconnected');
});

test('Bluetooth: live only streams without storing', async ({ page }) => {
  await fakeStrap(page);
  await page.addInitScript(() => localStorage.setItem('amux_bt_record', '0'));
  await openTab(page);
  await page.evaluate(() => { const g = window as any; g.__btLive = []; const es = new EventSource(g._authUrl('/api/bluetooth/live')); es.onmessage = (e: MessageEvent) => g.__btLive.push(JSON.parse(e.data)); });
  await page.locator('#bt-scan-hr').click();
  await expect(page.locator('.bt-dev[data-bt-id="fake-strap-1"]')).toHaveAttribute('data-bt-state', 'connected');
  for (let i = 0; i < 5; i++) await page.evaluate(b => (window as any).__btEmit(b, 900), 70 + i);
  await expect.poll(() => page.evaluate(() => (window as any).__btLive.filter((m: any) => m.type === 'reading' && m.kind === 'heart_rate' && m.device === 'fake-strap-1').length), { timeout: 10000 }).toBe(5);
  const first = await page.evaluate(() => (window as any).__btLive.find((m: any) => m.type === 'reading' && m.kind === 'heart_rate'));
  expect(first.stored).toBe(false);
  const latest = await api(page, '/api/bluetooth/live/latest');
  expect(latest.readings.some((r: any) => r.device === 'fake-strap-1' && r.value === 74)).toBe(true);
  const stored = await api(page, '/api/bluetooth/samples?device=fake-strap-1&kind=heart_rate');
  expect(stored.samples.filter((s: any) => s.value < 80).length).toBe(0);
});

test('Keep screen on: per tab, from the Bluetooth tab and Settings', async ({ page }) => {
  await fakeStrap(page);
  await page.addInitScript(() => localStorage.removeItem('amux_keep_awake'));
  await openTab(page);
  // Default: the Bluetooth tab keeps the screen on.
  await expect(page.locator('#bt-awake')).toBeChecked();
  await expect.poll(() => page.evaluate(() => (window as any).__wake.requested)).toBe(1);
  await page.evaluate(() => (window as any).switchView('sessions'));
  await expect.poll(() => page.evaluate(() => (window as any).__wake.released)).toBe(1);

  // Turned off from the tab: no lock next time.
  await page.evaluate(() => (window as any).switchView('bluetooth'));
  await expect.poll(() => page.evaluate(() => (window as any).__wake.requested)).toBe(2);
  await page.locator('#bt-awake').evaluate((cb: HTMLInputElement) => { cb.checked = false; cb.dispatchEvent(new Event('change')); });
  await expect.poll(() => page.evaluate(() => (window as any).__wake.released)).toBe(2);

  // Settings: another tab, then "always".
  await page.evaluate(() => (window as any)._keepAwakeRenderSettings());
  await expect(page.locator('#keep-awake-select')).toHaveValue('tabs');
  await page.locator('input[data-keep-awake="board"]').evaluate((cb: HTMLInputElement) => { cb.checked = true; cb.dispatchEvent(new Event('change')); });
  await page.evaluate(() => (window as any).switchView('board'));
  await expect.poll(() => page.evaluate(() => (window as any).__wake.requested)).toBe(3);
  // The select lives in the closed Settings dialog; drive it as its onchange does.
  await page.locator('#keep-awake-select').evaluate((el: HTMLSelectElement) => { el.value = 'never'; el.dispatchEvent(new Event('change')); });
  await expect.poll(() => page.evaluate(() => (window as any).__wake.released)).toBe(3);
  const cfg = await page.evaluate(() => JSON.parse(localStorage.getItem('amux_keep_awake') || '{}'));
  expect(cfg.mode).toBe('never');
  expect(cfg.tabs).toEqual(['board']);
});

test('Bluetooth: the live panel falls back to polling when the stream is blocked', async ({ page }) => {
  // A proxy that blocks event streams: the live stream never opens.
  await page.route(/\/api\/bluetooth\/live(\?|$)/, route => route.abort());
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await openTab(page);
  const sample = { id: 'poll-' + Date.now(), device: 'poll-strap', device_name: 'Poll HRM', kind: 'heart_rate', ts: Date.now() / 1000, value: 142 };
  const r = await page.evaluate(async (s) => (await fetch('/api/bluetooth/samples', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ source: 'chrome', store: false, samples: [s] }) })).json(), sample);
  expect(r.ok).toBe(true);
  // Silence for 25 s means polling; the reading shows up within the next poll.
  await expect(page.locator('#bt-live')).toContainText('142', { timeout: 40000 });
  await expect(page.locator('#bt-live-state')).toContainText('polling');
});
