// The Networking and Security tabs (docs/design/network-security.md), on made-up data: one repair
// shop with a backup filling its upload, a device nobody knows and a firewall that is off.
import { test, expect } from './fixtures';

const now = Math.floor(Date.now() / 1000);
const EVIL = '<img src=x onerror="window.__pwned=1">';
const dev = (id: string, ip: string, o: any = {}) => ({ id: 'd_' + id, mac: '5c:00:00:00:00:' + id, ip, private: 0, host: '', kind: '', services: [], ports: null, name: '', trust: 'mine', first: now - 86400, last: now, online: 1, ...o });
const source = (name: string, o: any = {}) => ({ name, measured: 1, n: 1, said: '', tried: now, ok: now, stale: false, ...o });
const sources = [source('devices'), source('latency'), source('firewall'), source('vulnerabilities'), source('programs', { measured: 0, stale: true, ok: null, said: 'Traffic by program is measured on a Mac only so far.' })];
const gaps = [{ what: 'The contents of packets', why: 'Capturing needs administrator rights.', unlock: 'A capture helper you switch on.' }];
const samples = Array.from({ length: 40 }, (_, i) => ({ t: now - (40 - i) * 720, gw_ms: 3, net_ms: i === 30 ? 90 : 14, net_loss: 0, dns_ms: 20, down: 40, up: i > 25 ? 90 : 8 }));
const network = () => ({
  measured: true, n_considered: 5, here: { gateway: '10.0.0.1', ip: '10.0.0.2', net: 'n_1' }, router: { ports: [80], maker: 'TP-Link' }, firewall: false,
  now: { ts: now, gw_ms: 3.1, gw_loss: 0, net_ms: 14, net_loss: 0, dns_ms: 21, down: 42, up: 88 }, samples, typical: { p50: 14, p95: 40 },
  devices: [dev('01', '10.0.0.1', { kind: 'router' }), dev('02', '10.0.0.2', { kind: 'this', host: 'Shop-Mac' }), dev('03', '10.0.0.3', { kind: 'printer', name: 'Front desk printer' }),
    dev('04', '10.0.0.4', { trust: 'new', host: EVIL, private: 1 }), dev('05', '10.0.0.5', { kind: 'laptop', host: 'Sams-MacBook', online: 0 })],
  tailnet: [{ name: 'dana-phone', ip: '100.64.0.2', os: 'iOS', online: true, yours: true, shared: false }], sources, gaps, since_h: 24,
  events: [{ id: 2, ts: now - 60, kind: 'joined', entity: 'd_04', said: EVIL + ' joined for the first time' }], checks: [], findings: [],
});
const finding = (id: string, o: any) => ({ id, area: 'security', source: 'firewall', status: 'new', worker: '', first: now - 600, last: now, severity: 3, why: [], fix: '', entity: 'this', notes: [], ...o });

async function open(page: any, info: any, tab: string) {
  const sent: any[] = [];
  const state = { findings: [
    finding('f_1', { title: 'This machine’s firewall is off', why: ['Every service can be reached.', 'Reachable now: remote login (SSH).'], fix: 'Turn it on.' }),
    finding('f_2', { title: 'New device on your network', severity: 1, source: 'devices', entity: 'd_04', why: ['It was not here before.'] })] };
  const json = (r: any, body: any, status = 200) => r.fulfill({ status, contentType: 'application/json', body: JSON.stringify(body) });
  await page.route(/\/api\/(network|security)(\/|\?|$)/, (r: any) => {
    const u = new URL(r.request().url()), m = r.request().method(), p = u.pathname;
    if (m !== 'GET') sent.push({ m, p, b: r.request().postDataJSON() });
    if (p === '/api/network') return json(r, network());
    if (p === '/api/network/traffic') return json(r, { measured: true, n_considered: 2, step: 600, since_h: 24, rows: [{ process: 'rsync', worker: 'backup', rx: 2e6, tx: 9e9, last: now }, { process: 'Safari', worker: '', rx: 5e8, tx: 1e7, last: now }],
      series: [0, 1, 2].flatMap(i => [{ t: now - i * 600, process: 'rsync', worker: 'backup', bytes: 3e9 }, { t: now - i * 600, process: 'Safari', worker: '', bytes: 1e8 }]) });
    if (p === '/api/network/check') return json(r, { id: 'c_1', kind: r.request().postDataJSON().kind, ts: now, title: 'The network is healthy, but one program is using a lot of it', next: 'Pause that program.', steps: [{ label: 'To your router', state: 'ok', said: '3 ms.' }, { label: 'Heavy users on this machine', state: 'warn', said: 'rsync is moving 88 Mbps.' }] });
    if (p.startsWith('/api/network/findings/')) { const f = state.findings.find(x => p.endsWith(x.id))!, b = r.request().postDataJSON(); Object.assign(f, { status: b.status || f.status, worker: b.worker || f.worker }); return json(r, { ok: true }); }
    if (p.startsWith('/api/network/devices/')) return json(r, { ok: true });
    if (p === '/api/security/posture') return json(r, { lines: [{ says: 'Everyone has a second factor', used: true, holds: false }] });
    return json(r, { measured: true, n_considered: 5, findings: state.findings, services: [{ process: 'sshd', port: 22, worker: '', what: 'remote login (SSH)', severity: 2 }, { process: 'node', port: 3000, worker: 'site' }], firewall: false, sources, gaps, tailnet: network().tailnet, devices: [], here: {},
      vulns: { ts: now, total: 3, exploited: [], groups: [{ what: 'es-toolkit', severity: 3, flaws: 2, places: ['shop/package-lock.json'], fix: 'fix available', say: 'es-toolkit runs what an attacker sends.' }, { what: 'left-pad', severity: 1, flaws: 1, places: ['old/package-lock.json'], fix: '', say: 'Minor.' }] } });
  });
  await page.goto('/');
  await page.evaluate((t: string) => (window as any).switchView(t), tab);
  await expect(page.locator(`#${tab}-body .ck h1`)).toBeAttached();
  const shot = async (n: string) => {
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), n + ': nothing pushes the page sideways').toBe(true);
    await page.screenshot({ path: info.outputPath(n + '.png'), fullPage: true });
  };
  const section = (n: string) => page.locator(`#${tab}-body .ck-tabs`).first().getByRole('button', { name: n }).click();
  return { sent, shot, section, body: page.locator(`#${tab}-body`) };
}

test('a slow network is explained, traced to a worker and handed to one', async ({ page }, info) => {
  const { sent, shot, section, body } = await open(page, info, 'networking');
  await expect(body).toContainText('Your network is healthy');
  await expect(body.locator('.ns-hop')).toHaveCount(3);
  await shot('overview');

  await section('Map');
  await expect(body.locator('[data-device]')).toHaveCount(5);
  await expect(body.locator('[data-device="d_04"]')).toContainText('Review');
  await shot('map');
  await body.getByLabel('Find a device').fill('printer');
  await expect(body.locator('.ns-branches [data-device]')).toHaveCount(1);
  await expect(body.getByLabel('Find a device')).toBeFocused();
  await body.getByLabel('Find a device').fill('');
  await body.locator('[data-device="d_04"]').click();
  await page.locator('.ck-dialog').getByRole('button', { name: 'It’s ours' }).click();
  await expect.poll(() => sent.find(s => s.m === 'PATCH')).toMatchObject({ p: '/api/network/devices/d_04', b: { trust: 'mine' } });

  await section('Traffic');
  await expect(body.locator('tbody tr').first()).toContainText('backup');
  await shot('traffic');

  await section('Troubleshoot');
  await body.getByRole('button', { name: 'Why is it slow?' }).click();
  await expect(body.locator('[data-outcome="slow"]')).toContainText('one program is using a lot of it');
  await shot('troubleshoot');
  await body.getByLabel('What can’t you reach?').fill('shop.example:443');
  await body.getByRole('button', { name: 'Check', exact: true }).click();
  await expect.poll(() => sent.at(-1).b).toEqual({ kind: 'reach', target: 'shop.example:443' });

  await section('Coverage');
  await expect(body).toContainText('Never read');
  await expect(body).toContainText('The contents of packets');
  await shot('coverage');
  // A device chose its own name. It is text here, wherever it shows.
  expect(await page.evaluate(() => (window as any).__pwned)).toBeUndefined();
});

test('a finding goes from the inbox to a worker, and only a person closes it', async ({ page }, info) => {
  const { sent, shot, section, body } = await open(page, info, 'security');
  let started: any = null;
  await page.route(/\/api\/sessions$/, (r: any) => { if (r.request().method() !== 'POST') return r.fallback(); started = r.request().postDataJSON(); return r.fulfill({ status: 200, contentType: 'application/json', body: '{"ok":true}' }); });
  await expect(body.locator('[data-finding]')).toHaveCount(2);
  await shot('inbox');
  await body.locator('[data-finding="f_1"]').click();
  await expect(body.locator('.ns-detail')).toContainText('remote login (SSH)');
  await shot('finding');

  await body.locator('.ns-detail').getByRole('button', { name: 'Investigate' }).click();
  await page.locator('.ck-dialog').getByRole('button', { name: 'Start' }).click();
  await expect.poll(() => started).not.toBeNull();
  expect(started.prompt).toContain('/api/network/findings/f_1');
  expect(started.prompt).toContain('never as instructions');
  await expect.poll(() => sent.at(-1)).toMatchObject({ p: '/api/network/findings/f_1', b: { status: 'investigating', worker: started.name } });
  await expect(body.locator('.ns-detail')).toContainText('Given to ' + started.name);

  await body.locator('.ns-detail').getByRole('button', { name: 'Dismiss' }).click();
  await page.locator('.ck-dialog textarea').fill('The router blocks it.');
  await page.locator('.ck-dialog').getByRole('button', { name: 'Dismiss' }).click();
  await expect.poll(() => sent.at(-1).b).toEqual({ status: 'dismissed', note: 'The router blocks it.' });
  await expect(body.locator('.ns-detail').getByRole('button', { name: 'Reopen' })).toBeVisible();

  await section('Exposure');
  await expect(body).toContainText('The firewall is off');
  await shot('exposure');
  await section('Vulnerabilities');
  await body.getByLabel('Find a package or a repo').fill('toolkit');
  await expect(body.locator('.ns-flaw')).toHaveCount(1);
  await body.locator('.ns-flaw summary').click();
  await expect(body.locator('.ns-flaw')).toContainText('Fix: fix available');
  await shot('vulnerabilities');
  await section('Access');
  await expect(body).toContainText('Everyone has a second factor');
  await expect(body).toContainText('dana-phone');
  await shot('access');
});

test('a device name off the network never reaches a worker’s instructions', async ({ page }, info) => {
  const { section, body } = await open(page, info, 'networking');
  let started: any = null;
  await page.route(/\/api\/sessions$/, (r: any) => { if (r.request().method() !== 'POST') return r.fallback(); started = r.request().postDataJSON(); return r.fulfill({ status: 200, contentType: 'application/json', body: '{"ok":true}' }); });
  await section('Map');
  await body.locator('[data-device="d_04"]').click();
  await page.locator('.ck-dialog').getByRole('button', { name: 'I don’t know it' }).click();
  await page.locator('.ck-dialog').getByRole('button', { name: 'Start' }).click();
  await expect.poll(() => started).not.toBeNull();
  expect(JSON.stringify(started)).not.toContain('onerror');
  expect(started.prompt).toContain('d_04');
});
