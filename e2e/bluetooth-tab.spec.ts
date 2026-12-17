// The Bluetooth tab (owner, 2026-12-16: "It should just be a way to connect
// bluetooth devices and stream their shit locally ... no recorded session,
// just a place to send the feed in real time").
//
// The radio is the only fake here: navigator.bluetooth is replaced by one
// device with a Heart Rate service, a Battery service and a vendor (Nordic
// UART style) service the server has no decoder for. Discovery, the stream
// switches, the posts to /api/bluetooth/readings, the server's relay and
// decoding, and the live feed read back from /api/bluetooth/live are the
// shipping code against the harness server. A real-hardware run is
// scripts/bluetooth-real-device.mjs.
import { readFileSync } from 'fs';
import { test, expect, Page } from './fixtures';

const VENDOR_SVC = '6e400001-b5a3-f393-e0a9-e50e24dcca9e';
const VENDOR_CHR = '6e400003-b5a3-f393-e0a9-e50e24dcca9e';
const full = (h: string) => '0000' + h + '-0000-1000-8000-00805f9b34fb';

async function fakeDevice(page: Page, id: string) {
  await page.addInitScript(([devId, vSvc, vChr]) => {
    localStorage.setItem('amux_walkthrough_done', '1');
    const w = window as any;
    w.__bt = { started: [], stopped: [] };
    class Char extends EventTarget {
      uuid: string; value: DataView | null = null; properties: any;
      constructor(uuid: string, props: any) { super(); this.uuid = uuid; this.properties = props; }
      async startNotifications() { w.__bt.started.push(this.uuid); return this; }
      async stopNotifications() { w.__bt.stopped.push(this.uuid); return this; }
      async readValue() { return new DataView(new Uint8Array([88]).buffer); }
    }
    const f = (h: string) => '0000' + h + '-0000-1000-8000-00805f9b34fb';
    const chars: Record<string, Char> = {
      hr: new Char(f('2a37'), { notify: true }),
      bat: new Char(f('2a19'), { read: true, notify: true }),
      uart: new Char(vChr, { notify: true }),
      rx: new Char('6e400002-b5a3-f393-e0a9-e50e24dcca9e', { write: true, writeWithoutResponse: true }),
    };
    const services = [
      { uuid: f('180d'), getCharacteristics: async () => [chars.hr] },
      { uuid: f('180f'), getCharacteristics: async () => [chars.bat] },
      { uuid: vSvc, getCharacteristics: async () => [chars.uart, chars.rx] },
    ];
    const dev: any = new EventTarget();
    Object.assign(dev, {
      id: devId, name: 'Fake sensor',
      gatt: {
        connected: false,
        connect: async () => { dev.gatt.connected = true; return { getPrimaryServices: async () => services }; },
        disconnect: () => { dev.gatt.connected = false; dev.dispatchEvent(new Event('gattserverdisconnected')); },
      },
    });
    Object.defineProperty(navigator, 'bluetooth', {
      configurable: true,
      value: { requestDevice: async (o: any) => { w.__bt.request = o; return dev; }, getDevices: async () => [] },
    });
    w.__btEmit = (which: string, bytes: number[]) => {
      const c = chars[which];
      c.value = new DataView(new Uint8Array(bytes).buffer);
      c.dispatchEvent(new Event('characteristicvaluechanged'));
    };
  }, [id, VENDOR_SVC, VENDOR_CHR] as const);
}

// Through the page, which carries the owner bearer (the harness server does
// not auth-bypass loopback, so the bare request fixture gets a 401).
async function api(page: Page, path: string, body?: unknown): Promise<{ status: number; json: any }> {
  return page.evaluate(async ([p, b]) => {
    const r = await fetch(p as string, b === undefined ? {} : { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(b) });
    let json: any = null;
    try { json = await r.json(); } catch (e) { json = null; }
    return { status: r.status, json };
  }, [path, body] as const);
}

async function openTab(page: Page) {
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).switchView === 'function' && typeof (window as any)._btInit === 'function');
  await page.evaluate(() => (window as any).switchView('bluetooth'));
  await expect(page.locator('#bluetooth-view')).toBeVisible();
}

const devId = (name: string) => 'fake-dev-' + name;

test('Bluetooth: any device, any characteristic, streamed raw with decoding beside it', async ({ page }, info) => {
  const id = devId(info.project.name);
  await fakeDevice(page, id);
  await openTab(page);

  // Nothing recorded, nothing kept awake: those controls are gone everywhere.
  for (const sel of ['#bt-record', '#bt-awake', '#bt-sessions', '#keep-awake-select', '#keep-awake-tabs', '#bt-scan-hr']) {
    await expect(page.locator(sel)).toHaveCount(0);
  }
  await expect(page.locator('#bluetooth-view')).not.toContainText(/record|session|keep screen/i);

  await page.locator('#bt-add').click();
  const row = page.locator(`.bt-dev[data-bt-id="${id}"]`);
  await expect(row).toHaveAttribute('data-bt-state', 'connected');
  // Any device: the chooser is not filtered to a kind, and every standard
  // service (0x180D among them) is requested so the page can see it.
  const req = await page.evaluate(() => (window as any).__bt.request);
  expect(req.acceptAllDevices).toBe(true);
  expect(req.filters).toBeUndefined();
  expect(req.optionalServices).toContain(0x180d);

  // Every service and characteristic is listed, known ones by name.
  await expect(row).toContainText('Heart Rate Measurement');
  await expect(row).toContainText('Battery Level');
  await expect(row.locator(`[data-bt-char="${VENDOR_CHR}"]`)).toContainText('notify');
  await expect(row.locator('[data-bt-char="6e400002-b5a3-f393-e0a9-e50e24dcca9e"] .bt-stream')).toHaveCount(0);

  // An unknown characteristic streams raw.
  const uart = row.locator(`[data-bt-char="${VENDOR_CHR}"] .bt-stream`);
  await uart.click();
  await expect(uart).toHaveAttribute('aria-checked', 'true');
  expect(await page.evaluate(() => (window as any).__bt.started)).toContain(VENDOR_CHR);
  await page.evaluate(() => (window as any).__btEmit('uart', [0xde, 0xad, 0xbe, 0xef]));
  const feed = page.locator('#bt-feed');
  await expect(feed).toContainText('deadbeef', { timeout: 10000 });
  await expect(row.locator(`[data-bt-char="${VENDOR_CHR}"] .bt-hex`)).toHaveText('deadbeef');

  // A known one streams raw with the decoded value beside it.
  await row.locator(`[data-bt-char="${full('2a37')}"] .bt-stream`).click();
  await page.evaluate(() => (window as any).__btEmit('hr', [0x16, 72, 0x00, 0x04]));
  // The feed shows every client's readings (projects run concurrently), so
  // pick this device's row.
  const hrRow = feed.locator('.bt-feed-row', { hasText: 'bpm 72' }).filter({ hasText: 'Fake sensor' }).first();
  await expect(hrRow).toContainText('16480004', { timeout: 10000 });

  // Read a readable one once.
  await row.locator(`[data-bt-char="${full('2a19')}"] button`, { hasText: 'Read' }).click();
  await expect(feed).toContainText('percent 88', { timeout: 10000 });

  // Switch one off.
  await uart.click();
  await expect(uart).toHaveAttribute('aria-checked', 'false');
  expect(await page.evaluate(() => (window as any).__bt.stopped)).toContain(VENDOR_CHR);

  // No recordings: the recording endpoints are gone, and the only
  // server-side memory is the newest value of each characteristic.
  for (const p of ['/api/bluetooth/samples', '/api/bluetooth/sessions', '/api/bluetooth/export']) {
    expect((await api(page, p)).status, p).toBe(404);
  }
  const latest = await api(page, '/api/bluetooth/live/latest?device=' + encodeURIComponent(id));
  expect(latest.json.file).toMatch(/bluetooth\/live\.jsonl$/);
  expect(latest.json.readings.map((r: any) => r.characteristic).sort()).toEqual([full('2a19'), full('2a37'), VENDOR_CHR].sort());

  // Disconnect is clean.
  await row.locator('.bt-dev-head button.btn').click();
  await expect(row).toHaveAttribute('data-bt-state', 'disconnected');
});

test('Bluetooth: a worker reads the feed filtered by device and characteristic; bad readings are refused', async ({ page }, info) => {
  const id = devId(info.project.name) + '-api';
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await openTab(page);
  await page.evaluate((dev) => {
    const g = window as any;
    g.__got = [];
    const es = new EventSource(g._authUrl('/api/bluetooth/live?device=' + encodeURIComponent(dev) + '&characteristic=0x2A37'));
    es.onmessage = (e: MessageEvent) => { const m = JSON.parse(e.data); if (m.type === 'reading') g.__got.push(m); };
    g.__es = es;
  }, id);
  await page.waitForTimeout(500);
  const r = await api(page, '/api/bluetooth/readings', { source: 'e2e', readings: [
    { device: id, device_name: id, service: '180d', characteristic: '2a37', hex: '0050' },
    { device: id, service: VENDOR_SVC, characteristic: VENDOR_CHR, base64: 'AQI=' },
    { device: id, service: '180d', characteristic: 'heart rate', hex: '00' },
  ] });
  expect(r.status).toBe(200);
  expect(r.json.relayed).toBe(2);
  expect(r.json.in_file).toBe(true);
  expect(r.json.rejected[0].why).toContain('not a Bluetooth UUID');
  // Only the heart-rate reading passes the filter, decoded.
  await expect.poll(() => page.evaluate(() => (window as any).__got.length), { timeout: 10000 }).toBe(1);
  const got = await page.evaluate(() => (window as any).__got[0]);
  expect(got.decoded.bpm).toBe(80);
  expect(got.hex).toBe('0050');
  // All malformed: a 400 that says why.
  const bad = await api(page, '/api/bluetooth/readings', { readings: [{ device: id, service: '180d', characteristic: '2a37' }] });
  expect(bad.status).toBe(400);
  expect(bad.json.error).toContain('value missing');
  // The page shows readings from other clients too.
  // Two readings were relayed and the feed is newest first, so find the
  // heart-rate row by its decoded value rather than taking the first row.
  await expect(page.locator('#bt-feed .bt-feed-row', { hasText: id }).filter({ hasText: 'bpm 80' })).toHaveCount(1, { timeout: 10000 });
  // Forwards accept only this machine.
  const fw = await api(page, '/api/bluetooth/forwards', { url: 'https://example.com/hook' });
  expect(fw.status).toBe(400);
  await page.evaluate(() => (window as any).__es.close());
});

test('Bluetooth: a window with no Bluetooth says which clients can scan', async ({ page }) => {
  await page.addInitScript(() => {
    localStorage.setItem('amux_walkthrough_done', '1');
    Object.defineProperty(navigator, 'bluetooth', { configurable: true, value: undefined });
  });
  await openTab(page);
  await expect(page.locator('#bt-add')).toBeDisabled();
  await expect(page.locator('#bt-how')).toContainText('Chrome or Edge');
  await expect(page.locator('#bt-how')).toContainText('iPhone app');
  await expect(page.locator('#bt-how')).toContainText('Mac');
});

// Owner, 2026-12-17: "Ideally the stream just goes into a file and amux reads
// it in real time". The tab names the file, and the file holds each reading.
test('Bluetooth: every reading is a line in one file, and the tab opens it', async ({ page }, info) => {
  const id = devId(info.project.name) + '-file';
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await openTab(page);
  const r = await api(page, '/api/bluetooth/readings', { source: 'e2e', readings: [
    { device: id, device_name: id, service: '180f', characteristic: '2a19', hex: '2a' },
    { device: id + '-2', device_name: id, service: '180f', characteristic: '2a19', hex: '2b' },
  ] });
  expect(r.json.in_file).toBe(true);
  const f = (await api(page, '/api/bluetooth/file')).json;
  expect(f.ok).toBe(true);
  expect(f.measured).toBe(true);
  expect(f.path).toBe(r.json.file);
  const mine = readFileSync(f.path, 'utf8').trim().split('\n').map(l => JSON.parse(l)).filter(x => x.device.startsWith(id));
  expect(mine.map(x => [x.device, x.hex])).toEqual([[id, '2a'], [id + '-2', '2b']]);
  const link = page.locator('#bt-file .bt-path');
  await expect(link).toHaveText(f.path);
  await page.locator('.bt-api-box summary').click();
  await expect(page.locator('#bt-api')).toContainText('tail -F ' + f.path);
  await link.click();
  await expect(page.locator('body')).toContainText(id + '-2', { timeout: 15000 });
});

// The amux apps hold the radio and the page drives them. One bridge, told
// apart by the Mac app's own settings handler.
async function fakeApp(page: Page, kind: 'mac' | 'ios') {
  await page.addInitScript((k) => {
    localStorage.setItem('amux_walkthrough_done', '1');
    const w = window as any;
    w.__ops = [];
    const none = { postMessage() { /* the app's other handlers are not under test */ } };
    w.webkit = { messageHandlers: Object.assign({ amuxBluetooth: { postMessage: (m: any) => w.__ops.push(m) } }, k === 'mac' ? { amuxSettings: none } : {}) };
  }, kind);
  await page.route('**/api/bluetooth/system', r => r.fulfill({ json: { ok: true, measured: true, hosts: [
    { host: 'mac', measured: true, power: true, devices: [
      { id: 'AA', name: 'Desk Keyboard', kind: 'Keyboard', connected: true, battery: {}, no_stream: 'Used by the system itself, which gives apps no data from it.' },
      { id: 'BB', name: 'Earbuds', kind: 'Headphones', connected: true, battery: {}, no_stream: 'Plays sound only: Bluetooth audio gives apps no data to read.' },
      { id: 'CC', name: 'LE Mouse', kind: 'Mouse', connected: true, battery: {}, no_stream: 'Used by the system itself, which gives apps no data from it.' }] },
    { host: 'iphone', measured: true, at: Date.now() / 1000, devices: [
      { id: 'S1', name: 'Chest strap', kind: 'Heart rate', connected: true, le: true },
      { id: 'S2', name: 'Car', kind: 'Car', connected: true, le: false, no_stream: 'Plays sound only: Bluetooth audio gives apps no data to read.' }] },
  ] } }));
}

test('Bluetooth: in the Mac app a connected device streams in one press, and the rest say why not', async ({ page }) => {
  await fakeApp(page, 'mac');
  await openTab(page);
  await expect(page.locator('#bt-how')).toContainText('This Mac connects');
  await expect(page.locator('#bt-add')).toBeEnabled();
  const row = (name: string) => page.locator('.bt-sys-row', { hasText: name });
  await expect(row('Desk Keyboard').locator('[data-bt-why]')).toContainText('gives apps no data');
  await expect(row('Desk Keyboard').locator('button')).toHaveCount(0);
  await expect(row('Earbuds').locator('[data-bt-why]')).toContainText('sound only');
  // The phone's strap is streamed from the phone, not from here.
  await expect(row('Chest strap').locator('[data-bt-why]')).toContainText('on your iPhone');
  await expect(row('Chest strap').locator('button')).toHaveCount(0);
  // What Core Bluetooth says is connected to this Mac: a sensor macOS does not
  // list, and a mouse that also reports its battery.
  await page.evaluate(() => (window as any)._btNativeState({ scanning: false, devices: [
    { id: 'ADV', name: 'Beacon', state: 'found', services: [], connectable: false }], connected: [
    { id: 'LE1', name: 'Ring', kind: 'Ring', connected: true, le: true },
    { id: 'LE2', name: 'LE Mouse', kind: '', connected: true, le: true }] }));
  await expect(page.locator('.bt-dev[data-bt-id="ADV"]')).toContainText('Only broadcasts');
  await expect(page.locator('.bt-dev[data-bt-id="ADV"] .bt-dev-head button.btn')).toHaveCount(0);
  await expect(row('LE Mouse').locator('[data-bt-why]')).toHaveCount(0);
  await expect(row('LE Mouse').locator('button')).toHaveText('Stream its data');
  await row('Ring').locator('button').click();
  expect(await page.evaluate(() => (window as any).__ops.filter((m: any) => m.op === 'connect'))).toEqual([{ op: 'connect', id: 'LE1', all: true }]);
  await expect(row('Ring').locator('button')).toHaveCount(0);
  await expect(page.locator('.bt-dev[data-bt-id="LE1"]')).toHaveAttribute('data-bt-state', 'connecting');
});

// The button did nothing: the page ignored a device it had not scanned for.
test('Bluetooth: in the iPhone app Stream its data reaches the app', async ({ page }) => {
  await fakeApp(page, 'ios');
  await openTab(page);
  const strap = page.locator('.bt-sys[data-bt-host="iphone"] .bt-sys-row', { hasText: 'Chest strap' });
  await strap.locator('button').click();
  expect(await page.evaluate(() => (window as any).__ops.filter((m: any) => m.op === 'connect'))).toEqual([{ op: 'connect', id: 'S1', all: true }]);
  await expect(page.locator('.bt-sys-row', { hasText: 'Car' }).locator('[data-bt-why]')).toContainText('sound only');
});

test('Bluetooth: the live feed falls back to polling when the stream is blocked', async ({ page }, info) => {
  const id = devId(info.project.name) + '-poll';
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.route(/\/api\/bluetooth\/live(\?|$)/, route => route.abort());
  await openTab(page);
  const r = await api(page, '/api/bluetooth/readings', { source: 'e2e', readings: [{ device: id, device_name: id, service: '180f', characteristic: '2a19', hex: '2a' }] });
  expect(r.status).toBe(200);
  await expect(page.locator('#bt-feed .bt-feed-row', { hasText: id }).first()).toContainText('percent 42', { timeout: 40000 });
  await expect(page.locator('#bt-live-state')).toContainText('polling');
});

test('Bluetooth: one row of controls on a phone, nothing wider than the screen', async ({ page }, info) => {
  const id = devId(info.project.name) + '-fit';
  await fakeDevice(page, id);
  await openTab(page);
  await page.locator('#bt-add').click();
  await expect(page.locator(`.bt-dev[data-bt-id="${id}"]`)).toHaveAttribute('data-bt-state', 'connected');
  const m = await page.evaluate(() => {
    const view = document.getElementById('bluetooth-view')!;
    const head = view.querySelector('.rec-head') as HTMLElement;
    const tops = Array.from(head.querySelectorAll('button')).filter(b => (b as HTMLElement).offsetParent).map(b => Math.round(b.getBoundingClientRect().top));
    let widest = 0;
    for (const el of Array.from(view.querySelectorAll('*'))) widest = Math.max(widest, el.getBoundingClientRect().right);
    const small = Array.from(view.querySelectorAll('button')).filter(b => (b as HTMLElement).offsetParent).map(b => b.getBoundingClientRect()).filter(r => r.height < 44).length;
    return { tops, widest, vw: window.innerWidth, small };
  });
  expect(new Set(m.tops).size).toBeLessThanOrEqual(1);
  expect(m.widest).toBeLessThanOrEqual(m.vw + 1);
  if (m.vw <= 600) expect(m.small).toBe(0);
});

// Owner, 2026-12-17: "my iphone or mac bluetooth connections should be what my
// amux app showcases". The tab opens on the paired devices, connected first,
// the Mac's and the phone's, before anything is scanned for.
test('Bluetooth: the tab opens on the devices of your Mac and iPhone', async ({ page }, info) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  let phone = false;
  await page.route('**/api/bluetooth/system', r => r.fulfill({ json: { ok: true, measured: true, hosts: [
    { host: 'mac', measured: true, power: true, devices: [
      { id: 'K', name: 'Speaker', kind: 'Speaker', connected: false, battery: {} },
      { id: 'P', name: 'Earbuds Pro', kind: 'Headphones', connected: true, battery: { left: 80, right: 79, case: 53 } }] },
    ...(phone ? [{ host: 'iphone', measured: true, at: Date.now() / 1000, devices: [{ id: 'S', name: '<b>Strap</b>', kind: 'Heart rate', connected: true, le: true }] }] : []),
  ] } }));
  await openTab(page);
  const mac = page.locator('.bt-sys[data-bt-host="mac"] .bt-sys-row');
  await expect(mac).toHaveCount(2);
  await expect(mac.first()).toContainText('Earbuds Pro');
  await expect(mac.first()).toContainText('Headphones · L 80% · R 79% · Case 53%');
  await expect(mac.first().locator('.bt-sys-state')).toHaveText('Connected');
  await expect(mac.nth(1).locator('.bt-sys-state')).toHaveText('Not connected');
  await expect(page.locator('#bt-system')).toContainText('Open this tab in the amux iPhone app');
  phone = true;   // the phone reports; the open tab picks it up by itself
  await expect(page.locator('.bt-sys[data-bt-host="iphone"] .bt-dev-name')).toHaveText('<b>Strap</b>', { timeout: 10_000 });
  const w = await page.evaluate(() => document.documentElement.scrollWidth - innerWidth);
  expect(w, 'nothing runs off the side').toBeLessThanOrEqual(0);
  await page.screenshot({ path: info.outputPath('bluetooth-devices.png') });
});
