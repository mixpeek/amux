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
//        --pick "<name substring>" [--token <owner token>] [--seconds 20]
//
// Connects only to the device --pick names (without it, it lists what is in
// range and connects to nothing), and only reads: it switches on each standard
// characteristic the device sends by itself and reads each readable one. Exit 0
// when a real value came back through the server's live stream AND is a line in
// the file the server names (/api/bluetooth/file; this machine's server only).
// The Mac app's own radio is tested by desktop/test/bluetooth-e2e.py --real.
import { readFileSync } from 'node:fs';
import { chromium } from '@playwright/test';

const arg = (k, d) => { const i = process.argv.indexOf('--' + k); return i > 0 ? (process.argv[i + 1] ?? true) : d; };
const url = arg('url', 'https://localhost:8824');
const token = arg('token', '');
const pick = String(arg('pick', '') || '').toLowerCase();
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
await page.evaluate(() => { window.switchView('bluetooth'); });
const supported = await page.evaluate(() => window._btTransport && window._btTransport());
if (supported !== 'web') {
  console.log(JSON.stringify({ ...out, error: 'this Chrome has no Web Bluetooth (transport=' + supported + ')' }, null, 2));
  await browser.close();
  process.exit(2);
}
await page.evaluate(() => { window.__live = []; const es = new EventSource(window._authUrl('/api/bluetooth/live')); es.onmessage = e => window.__live.push(JSON.parse(e.data)); });

// The chooser keeps adding devices as it scans; collect for `seconds`.
// Not awaited: the click stays pending while Chrome's chooser is open.
page.click('#bt-add', { timeout: (seconds + 60) * 1000 }).catch(() => {});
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
const choice = pick && out.devices.find(d => (d.name || '').toLowerCase().includes(pick));
if (!choice) {
  console.log(JSON.stringify({ ...out, error: pick ? 'no device in range has that name' : 'name one with --pick' }, null, 2));
  await cdp.send('DeviceAccess.cancelPrompt', { id: prompt.id }).catch(() => {});
  await browser.close();
  process.exit(1);
}
out.picked = choice;
await cdp.send('DeviceAccess.selectPrompt', { id: prompt.id, deviceId: choice.id });

// Connected, failed, or still trying after 30 s.
const t0 = Date.now();
while (Date.now() - t0 < 30000) {
  out.state = await page.evaluate(() => { const d = Object.values(window._bt.devices)[0]; return d ? d.state : null; });
  if (out.state === 'connected' || out.state === 'failed') break;
  await page.waitForTimeout(500);
}
out.status = await page.locator('#bt-status').textContent();
out.services = await page.evaluate(async () => {
  const d = Object.values(window._bt.devices)[0];
  if (!d || d.state !== 'connected') return [];
  const standard = c => /^0000[0-9a-f]{4}-0000-1000-8000-00805f9b34fb$/.test(c.uuid);
  const list = [];
  for (const s of d.services) for (const c of s.chars) {
    list.push({ service: window._btShort(s.uuid), characteristic: window._btShort(c.uuid), props: c.props });
    if (!standard(c)) continue;
    if (c.props.includes('notify') || c.props.includes('indicate')) await window._btStream(d.id, s.uuid, c.uuid, true);
    if (c.props.includes('read')) await window._btRead(d.id, s.uuid, c.uuid);
  }
  return list;
});
if (out.state === 'connected') await page.waitForTimeout(5000);
const name = choice.name;
out.live = await page.evaluate(n => window.__live.filter(m => m.type === 'reading' && m.device_name === n), name);
const file = await page.evaluate(() => fetch('/api/bluetooth/file').then(r => r.json()));
out.file = file.path;
const lines = readFileSync(file.path, 'utf8').split('\n').filter(l => l.trim()).map(l => JSON.parse(l));
out.in_file = out.live.filter(r => lines.some(l => l.device === r.device && l.ts === r.ts && l.characteristic === r.characteristic)).length;
if (arg('shot', '')) await page.screenshot({ path: arg('shot', ''), fullPage: false }).catch(() => {});
console.log(JSON.stringify(out, null, 2));
await browser.close();
process.exit(out.state === 'connected' && out.live.length > 0 && out.in_file === out.live.length ? 0 : 1);
