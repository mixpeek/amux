#!/usr/bin/env node
// Real-hardware end-to-end test of the Bluetooth tab (owner, 2026-12-15:
// "there are plenty of bluetooth devices near my computer so test it").
//
// e2e/bluetooth-tab.spec.ts fakes the radio so CI can run it. This one does
// not: it launches the installed Google Chrome (Chromium builds ship without
// a working Bluetooth stack on macOS), opens the Bluetooth tab on a real amux
// server, presses Scan, and answers Chrome's device chooser over the DevTools
// protocol (DeviceAccess), so the devices are whatever is actually in range.
//
//   node scripts/bluetooth-real-device.mjs --url https://localhost:8824 \
//        [--token <owner token>] [--pick "<name substring>"] [--hr] [--seconds 20]
//
// Prints every device the chooser listed, which one it connected to, the
// services it read, and (for a heart-rate sensor) the readings that came back
// through the server's live stream. Exit 0 when a real device connected and,
// with --hr, when a live reading round-tripped through the server.
import { chromium } from '@playwright/test';

const arg = (k, d) => { const i = process.argv.indexOf('--' + k); return i > 0 ? (process.argv[i + 1] ?? true) : d; };
const url = arg('url', 'https://localhost:8824');
const token = arg('token', '');
const pick = String(arg('pick', '') || '').toLowerCase();
const hrOnly = process.argv.includes('--hr');
const seconds = Number(arg('seconds', 20));

const browser = await chromium.launch({ channel: 'chrome', headless: false, args: ['--enable-features=WebBluetooth'] });
const ctx = await browser.newContext({ ignoreHTTPSErrors: true });
const page = await ctx.newPage();
const out = { url, devices: [], picked: null, state: null, services: [], live: [], errors: [] };
page.on('pageerror', e => out.errors.push(String(e)));

// A fresh profile would open the first-run walkthrough over the tab.
await ctx.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
const cdp = await ctx.newCDPSession(page);
await cdp.send('DeviceAccess.enable');
let prompt = null;
cdp.on('DeviceAccess.deviceRequestPrompted', ev => { prompt = ev; });

await page.goto(url + (token ? '/?_token=' + encodeURIComponent(token) : '/'), { waitUntil: 'domcontentloaded', timeout: 60000 });
await page.waitForFunction(() => typeof window.switchView === 'function' && typeof window._btInit === 'function', null, { timeout: 60000 });
await page.evaluate(() => { localStorage.setItem('amux_bt_record', '0'); window.switchView('bluetooth'); });
const supported = await page.evaluate(() => window._btTransport && window._btTransport());
if (supported !== 'web') {
  console.log(JSON.stringify({ ...out, error: 'this Chrome has no Web Bluetooth (transport=' + supported + ')' }, null, 2));
  await browser.close();
  process.exit(2);
}
await page.evaluate(() => { window.__live = []; const es = new EventSource(window._authUrl('/api/bluetooth/live')); es.onmessage = e => window.__live.push(JSON.parse(e.data)); });

// The chooser keeps adding devices as it scans; collect for `seconds`.
// Not awaited: the click stays pending while Chrome's chooser is open.
page.click(hrOnly ? '#bt-scan-hr' : '#bt-scan-all', { timeout: (seconds + 60) * 1000 }).catch(() => {});
const deadline = Date.now() + seconds * 1000;
while (Date.now() < deadline) {
  await page.waitForTimeout(1000);
  if (prompt) {
    for (const d of prompt.devices) if (!out.devices.find(x => x.id === d.id)) out.devices.push({ id: d.id, name: d.name });
    if (pick && out.devices.some(d => (d.name || '').toLowerCase().includes(pick))) break;
  }
}
if (!prompt || !out.devices.length) {
  const status = await page.locator('#bt-status').textContent();
  console.log(JSON.stringify({ ...out, error: 'the chooser listed no devices', status }, null, 2));
  if (prompt) await cdp.send('DeviceAccess.cancelPrompt', { id: prompt.id }).catch(() => {});
  await browser.close();
  process.exit(1);
}
const named = out.devices.filter(d => d.name && !/^Unknown or Unsupported/i.test(d.name));
const choice = (pick && out.devices.find(d => (d.name || '').toLowerCase().includes(pick))) || named[0] || out.devices[0];
out.picked = choice;
await cdp.send('DeviceAccess.selectPrompt', { id: prompt.id, deviceId: choice.id });

// Connected, failed, or still trying after 30 s.
const t0 = Date.now();
while (Date.now() - t0 < 30000) {
  out.state = await page.evaluate(() => { const d = Object.values(window._bt.devices)[0]; return d ? d.state : null; });
  if (out.state === 'connected' || out.state === 'failed') break;
  await page.waitForTimeout(500);
}
out.services = await page.evaluate(() => { const d = Object.values(window._bt.devices)[0]; return d ? d.services : []; });
out.status = await page.locator('#bt-status').textContent();
if (out.state === 'connected' && out.services.includes('Heart rate')) {
  await page.waitForTimeout(10000);
  out.live = await page.evaluate(() => window.__live.filter(m => m.type === 'reading').map(m => ({ kind: m.kind, value: m.value, rr: m.rr, ts: m.ts })));
}
await page.screenshot({ path: arg('shot', '/tmp/bluetooth-real-device.png'), fullPage: false }).catch(() => {});
console.log(JSON.stringify(out, null, 2));
await browser.close();
const ok = out.state === 'connected' && (!hrOnly || out.live.some(r => r.kind === 'heart_rate'));
process.exit(ok ? 0 : 1);
