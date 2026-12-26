// Owner, 2026-12-08: amux box needs "a global tab that has groups and workers scoped using
// existing primitives ... a way to clearly monitor and interact, and then maybe even a way to
// SSH and verify this all". Box records seeded into this project's AMUX_HOME (the shape
// scripts/amux-box.py writes) must show under their owner's group with time left, cost so
// far, the connect command and the actions; ended boxes and receipts must read as ended; the
// actions must be the owner's alone.
import { test, expect } from './fixtures';
import fs from 'fs';
import path from 'path';
import * as crypto from 'crypto';
import * as http from 'http';
import * as https from 'https';
import type { AddressInfo } from 'net';

type Page = import('@playwright/test').Page;

function seed(home: string, lane: string) {
  const now = Math.floor(Date.now() / 1000);
  const group = `${lane}-grp`;
  fs.mkdirSync(path.join(home, 'sessions'), { recursive: true });
  fs.writeFileSync(path.join(home, 'sessions', `${lane}.env`), `CC_TAGS=${group}\n`);
  const dir = path.join(home, 'boxes');
  fs.mkdirSync(dir, { recursive: true });
  const live = `box-${lane}-aaaaaa`, ended = `box-${lane}-bbbbbb`;
  fs.writeFileSync(path.join(dir, `${live}.json`), JSON.stringify({
    id: live, owner: lane, goal: 'run the bench', state: 'running', machine: 'n2-standard-8', spot: true, zone: 'us-east1-b',
    created: now - 7200, expires: now + 5400, ttl_s: 12600, transport: 'iap', check: 'test -f done', quote: { measured: true, usd_hour: 0.5 },
    place: { name: 'acme', title: 'Acme (their AWS)', provider: 'aws', ours: false, keys: {}, settings: { AMUX_BOX_AWS_EXTERNAL_ID: 'not-for-the-page' } },
    last_seen: { at: now - 60, status: 'RUNNING' },
    grants: [{ kind: 'secret', secret: 'hf-token' }, { kind: 'github', repo: 'mixpeek/mixpeek', mode: 'push' }],
    last_verify: { ok: false, at: now - 300, checks: [
      { name: 'door ready over the tunnel (/_door/status, the amux.io/start check)', ok: true, detail: '' },
      { name: 'no public IP', ok: true, detail: '' },
      { name: 'claude CLI installed', ok: true, detail: 'installed' },
      { name: 'Claude accounts signed in', ok: true, detail: '8 of 8' },
      { name: 'gemini CLI installed', ok: true, detail: 'installed' },
      { name: 'gemini signed in as it is here', ok: false, detail: 'box: no; here: signed in' }],
      providers: { claude_accounts: { signed_on_box: 8, local: 8 } } },
  }));
  const receipt = { id: ended, owner: lane, goal: 'old bench', why: 'goal_met', machine: 'e2-standard-2', spot: true, hours: 1.5, usd: 0.12,
    started: now - 9000, ended: now - 3600, cleanup_errors: [] };
  fs.writeFileSync(path.join(dir, `${ended}.json`), JSON.stringify({
    id: ended, owner: lane, goal: 'old bench', state: 'deleted', machine: 'e2-standard-2', spot: true, zone: 'us-east1-b',
    created: now - 9000, expires: now - 1800, quote: { measured: true, usd_hour: 0.08 }, receipt,
  }));
  fs.appendFileSync(path.join(dir, 'receipts.jsonl'), JSON.stringify(receipt) + '\n');
  return { group, live, ended, files: [path.join(dir, `${live}.json`), path.join(dir, `${ended}.json`), path.join(home, 'sessions', `${lane}.env`)] };
}

async function boot(page: Page) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._boxEnter === 'function', { timeout: 20000 });
}
async function openTab(page: Page) {
  const tab = page.locator('#tab-boxes');
  await tab.scrollIntoViewIfNeeded();
  await tab.click();
  await expect(page.locator('#boxes-view')).toBeVisible();
}
const call = (page: Page, method: string, p: string, body?: any, worker?: string) =>
  page.evaluate(async ([m, url, b, w]) => {
    const headers: Record<string, string> = { 'Content-Type': 'application/json' };
    if (w) headers['X-Amux-Session'] = w as string;
    const tok = (window as any)._AMUX_AUTH_TOKEN;
    if (tok && !w) headers.Authorization = 'Bearer ' + tok;
    const r = await fetch(url as string, { method: m as string, headers, body: b ? JSON.stringify(b) : undefined });
    let j: any = null; try { j = await r.json(); } catch (_) {}
    return { status: r.status, body: j };
  }, [method, p, body, worker] as const);

test('boxes show under their owner\'s group with time, cost and actions, and only the owner acts', async ({ page }, info) => {
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  const lane = `pw-box-${info.project.name}-${Math.random().toString(36).slice(2, 7)}`.replace(/[^a-z0-9-]/gi, '-').toLowerCase();
  const s = seed(home, lane);
  try {
    await boot(page);
    await openTab(page);
    const body = page.locator('#boxes-body');
    const card = body.locator(`.box-card[data-box="${s.live}"]`);
    await expect(card).toBeVisible({ timeout: 15000 });
    // Grouped by the owner's group, with what a person needs to judge it.
    await expect(body.locator('section', { has: page.locator(`.box-card[data-box="${s.live}"]`) }).locator('h3')).toContainText(s.group);
    await expect(card).toContainText('run the bench');
    await expect(card.locator('.box-goal-toggle')).toBeHidden();
    await expect(card).toContainText(/1 h (2[89]|30) min left/);
    await expect(card).toContainText('$0.50/h · $1.00 so far');
    await expect(card).toContainText('n2-standard-8 · spot · Acme (their AWS) · us-east1-b · IAP');
    await expect(card.locator('.box-bar')).toBeVisible();
    await expect(card.locator('.box-idle')).toHaveAttribute('title', /no login session and load under 0\.3/);
    // Health chips from the last verify; the red one says what failed.
    await expect(card.locator('[data-chip="ready"]')).toHaveClass(/active/);
    await expect(card.locator('[data-chip="claude"]')).toHaveText(/claude 8\/8/);
    await expect(card.locator('[data-chip="codex"]'), 'a provider the verify never checked is not red').toHaveClass(/idle/);
    await expect(card.locator('[data-chip="grok"]'), 'grok is left off boxes').toHaveCount(0);
    await expect(card.locator('[data-chip="gemini"]')).toHaveClass(/box-fail/);
    await card.locator('[data-chip="gemini"]').click();
    await expect(page.locator('#modal-backdrop.open')).toContainText('box: no; here: signed in');
    await page.locator('#modal-backdrop.open').getByRole('button', { name: 'OK' }).click();
    // Grants expand to their receipt labels.
    await card.getByRole('button', { name: 'grants: 2' }).click();
    await expect(card.locator('.box-grant-list')).toContainText('secret:hf-token');
    await expect(card.locator('.box-grant-list')).toContainText('github:mixpeek/mixpeek:push');
    await page.screenshot({ path: info.outputPath('boxes-tab.png'), fullPage: false });
    for (const name of ['Open', 'Open in window', 'Files', 'Extend', 'Stop']) await expect(card.getByRole('button', { name, exact: true })).toBeVisible();
    await expect(card.getByRole('button', { name: 'Extend' }), 'Extend is not built: it says so rather than doing nothing').toBeDisabled();
    // Ended boxes fold into one line under Running; their cards show under Ended.
    await expect(body.locator(`.box-card[data-box="${s.ended}"]`)).toHaveCount(0);
    await expect(body.locator('.box-ended-line')).toContainText(/Ended \(last 7 days\) \d+ box(?:es)? ·/);
    await body.locator('.box-ended-line').getByRole('button', { name: 'Receipts' }).click();
    await expect(body.locator('.pol-rec', { hasText: s.ended })).toContainText('$0.12');
    await expect(page.locator('#box-spend')).toContainText(/\$\d+\.\d\d\/day/);
    await page.locator('#box-state').selectOption('ended');
    const old = body.locator(`.box-card[data-box="${s.ended}"]`);
    await expect(old).toHaveClass(/ended/);
    await expect(old.getByRole('button', { name: 'Stop' })).toHaveCount(0);
    await expect(old).toContainText('Ended (goal_met) after 1.5 h, $0.12');
    await page.locator('#box-state').selectOption('running');
    // Stop asks first; cancelling sends nothing.
    let posted = 0;
    page.on('request', r => { if (r.method() === 'POST' && r.url().includes('/api/boxes/')) posted++; });
    await card.getByRole('button', { name: 'Stop' }).click();
    await expect(page.locator('#modal-backdrop.open')).toBeVisible();
    await page.locator('#modal-backdrop.open').getByRole('button', { name: 'Cancel' }).click();
    expect(posted, 'a cancelled Stop sends nothing').toBe(0);
    // A re-render (the 15 s poll's path) keeps the card.
    await page.evaluate(() => (window as any)._boxLoad());
    await expect(card).toContainText('$1.00 so far');
    const listed = await call(page, 'GET', `/api/boxes?worker=${lane}`);
    const rec = listed.body.boxes.find((b: any) => b.id === s.live);
    expect(rec.grant_labels).toEqual(['secret:hf-token', 'github:mixpeek/mixpeek:push']);
    expect(rec.health.measured).toBe(true);
    expect(rec.place, 'the name of its place, and none of its settings').toEqual({ name: 'acme', title: 'Acme (their AWS)', provider: 'aws' });
    expect(listed.body.totals.usd_day, 'one running box at $0.50/h').toBe(12);
    expect((await call(page, 'GET', `/api/boxes?worker=${lane}&state=running`)).body.boxes.map((b: any) => b.id)).toEqual([s.live]);

    // Scoping uses the worker's own groups: a group or worker filter narrows; another one empties.
    const byGroup = await call(page, 'GET', `/api/boxes?group=${s.group}`);
    expect(byGroup.status).toBe(200);
    expect(byGroup.body.measured).toBe(true);
    expect(byGroup.body.boxes.map((b: any) => b.id).sort()).toEqual([s.live, s.ended].sort());
    expect((await call(page, 'GET', `/api/boxes?worker=${lane}`)).body.boxes).toHaveLength(2);
    expect((await call(page, 'GET', `/api/boxes?group=${s.group}-none`)).body.boxes).toHaveLength(0);

    // Every action is the owner's. A worker is refused before anything runs.
    for (const [m, p, b] of [['POST', `/api/boxes/${s.live}/verify`], ['POST', `/api/boxes/${s.live}/down`],
      ['POST', `/api/boxes/${s.live}/exec`, { command: 'id' }], ['POST', '/api/boxes', { owner: lane, goal: 'x' }]] as const) {
      const r = await call(page, m, p, b, lane);
      expect(r.status, `${p} as a worker`).toBe(403);
    }
    // The owner gets a reason for each bad request rather than a run.
    expect((await call(page, 'POST', `/api/boxes/box-${lane}-zzzzzz/verify`)).status).toBe(404);
    expect((await call(page, 'POST', '/api/boxes/..%2Fetc/verify')).status).toBeGreaterThanOrEqual(400);
    expect((await call(page, 'POST', `/api/boxes/${s.live}/exec`, { command: '' })).status).toBe(400);
    const noProject = await call(page, 'POST', '/api/boxes', { owner: lane, goal: 'bench' });
    expect(noProject.status).toBe(409);
    expect(noProject.body.error).toContain('choose a place');
    expect((await call(page, 'POST', '/api/boxes', { owner: 'no-such-worker', goal: 'bench' })).status).toBe(400);
  } finally {
    for (const f of s.files) fs.rmSync(f, { force: true });
  }
});

test('Boxes shows long goals, unknown costs, verification results and older receipts', async ({ page }, info) => {
  const live = {
    id: 'box-video-analysis-6c90b2', owner: 'video-analysis', groups: ['research'], live: true, state: 'running',
    task: { id: 'AMUX-142' }, machine: 'modal 8 CPU / 32 GiB', zone: 'modal', transport: 'modal',
    goal: 'Measure how well each model identifies scene changes in the reference videos. Compare the results with the annotated timeline and save the report in the shared folder.\n'
      + 'Check the longest clips first. Include every missed transition in the final table.\n'
      + 'Write the results to ~/work/reports/scene-changes.csv.\nKeep the original videos unchanged.',
    left_s: 26640, ttl_s: 28800, health: { measured: false }, grant_labels: [], usd_hour: null, usd_so_far: null,
  };
  const receipts = Array.from({ length: 90 }, (_, i) => ({
    id: 'box-history-' + i, owner: 'video-analysis', machine: 'n2-standard-8', hours: 1,
    why: 'goal_met', ended: Math.floor(Date.now() / 1000) - i * 3600, usd: i < 12 ? 1.5 : null,
  }));
  const data = { project_set: true, boxes: [live], receipts, idle_min: 30,
    totals: { usd_day: 0, usd_day_unpriced: 1, usd: 18, unpriced: 78, ended_7d: { boxes: 90, hours: 90, usd: 18, unpriced: 78 } } };
  await page.route('**/api/boxes?state=running', route => route.fulfill({ json: data }));
  let attempts = 0;
  await page.route('**/api/boxes/' + live.id + '/verify', route => {
    expect(route.request().method()).toBe('POST');
    if (!attempts++) return route.fulfill({ status: 502, json: { error: 'Box is unreachable' } });
    return route.fulfill({ json: { ok: true, result: { ok: true, n_considered: 2,
      checks: [{ name: 'sandbox running', ok: true }, { name: 'door ready', ok: true }] } } });
  });
  await boot(page);
  await openTab(page);
  const card = page.locator('.box-card[data-box="' + live.id + '"]');
  const goal = card.locator('.box-goal');
  const toggle = card.locator('.box-goal-toggle');
  await expect(toggle).toBeVisible();
  await expect(card.locator('.box-machine')).toHaveText('Modal · 8 CPU / 32 GiB · on-demand');
  await expect(card.locator('.box-task')).toHaveText(live.task.id);
  await expect(card.locator('.box-money')).toContainText('Price unavailable');
  await expect(page.locator('#box-spend')).toContainText('1 unpriced');
  await expect(page.locator('#box-spend')).not.toContainText('$0.00');
  for (const theme of ['amux-light', 'amux-dark']) {
    await page.evaluate(id => (window as any).themeActivate(id, { local: true }), theme);
    await page.evaluate(() => document.fonts.ready);
    await expect(page.locator('#toast')).not.toContainText('ResizeObserver loop');
    await page.screenshot({ path: info.outputPath(theme + '.png'), scale: 'css', fullPage: true });
    const layout = await card.evaluate(el => {
      const state = document.getElementById('box-state') as HTMLSelectElement;
      // Compare against the native select's intrinsic width, including its arrow.
      const auto = state.cloneNode(true) as HTMLSelectElement;
      auto.removeAttribute('id');
      auto.style.cssText = 'position:absolute;visibility:hidden;width:max-content;min-width:0;max-width:none;padding-inline:0';
      state.after(auto);
      const clipped = state.offsetWidth < auto.offsetWidth;
      auto.remove();
      const actions = Array.from(el.querySelectorAll('.box-btns button')).map(btn => btn.getBoundingClientRect().top);
      const view = document.getElementById('boxes-body')!;
      return { clipped, overflow: view.scrollWidth - view.clientWidth, rows: new Set(actions).size,
        issues: (window as any)._uiComponentCheck(document.getElementById('boxes-view')).issues };
    });
    expect(layout).toEqual({ clipped: false, overflow: 0, rows: 1, issues: [] });
  }
  expect(await goal.evaluate(el => el.scrollHeight > el.clientHeight)).toBe(true);
  await toggle.click();
  await expect(toggle).toHaveAttribute('aria-expanded', 'true');
  await toggle.focus();
  await page.evaluate(() => (window as any)._boxLoad());
  await expect(toggle).toBeFocused();
  await expect(toggle).toHaveAttribute('aria-expanded', 'true');
  expect(await goal.evaluate(el => el.scrollHeight - el.clientHeight)).toBeLessThanOrEqual(1);
  await toggle.click();
  await expect(toggle).toHaveAttribute('aria-expanded', 'false');
  const verify = card.getByRole('button', { name: 'Verify', exact: true });
  await verify.click();
  await expect(card.locator('.box-out')).toContainText('Box is unreachable');
  await verify.click();
  await expect(card.locator('.box-out')).toContainText('All 2 checks pass.');
  await card.getByRole('button', { name: 'Dismiss output' }).click();
  await expect(card.locator('.box-out')).toHaveCount(0);
  await page.locator('#box-spend').click();
  await expect(page.locator('#box-receipts-toggle')).toHaveAttribute('aria-expanded', 'true');
  await expect(page.locator('#box-receipts-toggle')).toBeInViewport();
  const rows = page.locator('.box-ended-line .pol-rec');
  await expect(rows).toHaveCount(50);
  await page.getByRole('button', { name: /Show older receipts/ }).click();
  await page.evaluate(() => (window as any)._boxLoad());
  await expect(rows).toHaveCount(90);
  await expect(rows.last()).toContainText('box-history-89');
  await page.locator('#box-receipts-toggle').click();
  await expect(rows).toHaveCount(0);
});

test('on a phone the Boxes tab keeps one row of controls and the cards fit', async ({ page }, info) => {
  test.skip(info.project.name === 'desktop', 'phone layout');
  const home = String(info.project.metadata?.home || '');
  const lane = `pw-boxm-${info.project.name}-${Math.random().toString(36).slice(2, 7)}`.replace(/[^a-z0-9-]/gi, '-').toLowerCase();
  const s = seed(home, lane);
  try {
    await boot(page);
    await openTab(page);
    const card = page.locator(`.box-card[data-box="${s.live}"]`);
    await expect(card).toBeVisible({ timeout: 15000 });
    await page.screenshot({ path: info.outputPath('boxes-tab-phone.png') });
    const bar = await page.locator('#boxes-list-bar').boundingBox();
    expect(bar!.height, 'one row of controls (44 px targets plus padding, under two rows)').toBeLessThanOrEqual(64);
    for (const sel of ['#box-group', '#box-worker', '#box-state', '#boxes-list-bar .btn.primary']) {
      const b = await page.locator(sel).boundingBox();
      expect(b!.y + b!.height / 2, `${sel} sits in the one bar`).toBeLessThan(bar!.y + bar!.height);
      expect(b!.x + b!.width, `${sel} is on screen without scrolling the bar`).toBeLessThanOrEqual(page.viewportSize()!.width);
    }
    const overflow = await page.evaluate(() => {
      const v = document.getElementById('boxes-body')!;
      return v.scrollWidth - v.clientWidth;
    });
    expect(overflow, 'no sideways scroll in the list').toBeLessThanOrEqual(1);
    const stop = await card.getByRole('button', { name: 'Stop' }).boundingBox();
    expect(stop!.height, '44 px touch target').toBeGreaterThanOrEqual(44);
  } finally {
    for (const f of s.files) fs.rmSync(f, { force: true });
  }
});

// Owner, 2026-12-14: "open it as an amux ui like I can swap here with these, but it should be
// in the amux box tab contents", over "the most secure connection possible". The tunnel is the
// record's ui_tunnel (api/box_ui.rs): here a TCP forward from the tunnel's port to a stub that
// stands in for the box's door and amux: it asks for a sign-in like door.py, then serves a page
// and a WebSocket like the terminals. The owner password sits in secrets/<id>.login (0600, written by amux box up) on this
// side; the server signs in and keeps the door's cookie, so the browser never holds either.
const STUB_PAGE = `<!doctype html><html><body><h1>box amux</h1><p id="path"></p><p id="ws"></p>
<script>
  document.getElementById('path').textContent = location.pathname;
  const s = new WebSocket('wss://' + location.host + '/ws');
  s.onmessage = (e) => document.getElementById('ws').textContent = e.data;
  s.onerror = () => document.getElementById('ws').textContent = 'ws failed';
</script></body></html>`;

function wsFrame(text: string): Buffer {
  const b = Buffer.from(text);
  return Buffer.concat([Buffer.from([0x81, b.length]), b]);
}

function forwardCmd(toPort: number): string {
  const js = `require("net").createServer(c=>{const u=require("net").connect(${toPort},"127.0.0.1");c.pipe(u);u.pipe(c);c.on("error",()=>u.destroy());u.on("error",()=>c.destroy())}).listen({port},"127.0.0.1")`;
  return `exec '${process.execPath}' -e '${js}'`;
}

function seedUi(home: string, lane: string, tunnel: string, suffix: string, password?: string) {
  const now = Math.floor(Date.now() / 1000);
  const dir = path.join(home, 'boxes');
  fs.mkdirSync(dir, { recursive: true });
  fs.mkdirSync(path.join(home, 'sessions'), { recursive: true });
  const env = path.join(home, 'sessions', `${lane}.env`);
  fs.writeFileSync(env, `CC_TAGS=${lane}-grp\n`);
  const id = `box-${lane}-${suffix}`;
  const file = path.join(dir, `${id}.json`);
  fs.writeFileSync(file, JSON.stringify({
    id, owner: lane, goal: 'look around', state: 'running', machine: 'e2-standard-2', spot: true, zone: 'us-east1-b', project: 'p',
    created: now - 60, expires: now + 3600, transport: 'iap', quote: { measured: true, usd_hour: 0.1 }, ui_tunnel: tunnel,
  }));
  const files = [file, env];
  if (password) {
    fs.mkdirSync(path.join(dir, 'secrets'), { recursive: true, mode: 0o700 });
    const secret = path.join(dir, 'secrets', `${id}.login`);
    fs.writeFileSync(secret, JSON.stringify({ email: 'owner@example.com', password }), { mode: 0o600 });
    fs.chmodSync(secret, 0o600);
    files.push(secret);
  }
  return { id, files };
}

function getNoCookie(url: string): Promise<number> {
  return new Promise((resolve, reject) => {
    https.get(url, { rejectUnauthorized: false }, (r) => { r.resume(); resolve(r.statusCode || 0); }).on('error', reject);
  });
}

test('Open shows the box\'s own amux inside the Boxes tab, only for the owner, and Back returns to the list', async ({ page }, info) => {
  test.setTimeout(150_000); // a tunnel and a door sign-in, then a tunnel that fails: real waits, on a loaded host
  const home = String(info.project.metadata?.home || '');
  const lane = `pw-boxui-${info.project.name}-${Math.random().toString(36).slice(2, 7)}`.replace(/[^a-z0-9-]/gi, '-').toLowerCase();
  const PW = 'pw-' + Math.random().toString(36).slice(2);
  const signedIn = (req: http.IncomingMessage) => String(req.headers.cookie || '').split(';').map(c => c.trim()).includes('amux_door=sess-ok');
  let logins = 0;
  const stub = http.createServer((req, res) => {
    const url = (req.url || '/').split('?')[0];
    if (url === '/_door/login' && req.method === 'POST') {
      let body = '';
      req.on('data', c => body += c);
      req.on('end', () => {
        const f = new URLSearchParams(body);
        logins++;
        if (f.get('username') === 'owner@example.com' && f.get('password') === PW) {
          res.writeHead(303, { Location: '/', 'Set-Cookie': ['amux_door=sess-ok; Path=/; HttpOnly; Secure', 'amux_door_vm=1; Path=/'] }); res.end();
        } else { res.writeHead(200, { 'Content-Type': 'text/html' }); res.end('<div class="err">Wrong username or password.</div>'); }
      });
      return;
    }
    if (!signedIn(req)) { res.writeHead(302, { Location: '/_door/login?next=%2F' }); res.end(); return; }
    if (url === '/') { res.writeHead(200, { 'Content-Type': 'text/html', 'X-Frame-Options': 'DENY' }); res.end(STUB_PAGE); return; }
    res.writeHead(404); res.end('not found');
  });
  stub.on('upgrade', (req, socket) => {
    if (!signedIn(req)) { socket.end('HTTP/1.1 401 Unauthorized\r\n\r\n'); return; }
    const accept = crypto.createHash('sha1').update(req.headers['sec-websocket-key'] + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
    socket.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`);
    socket.write(wsFrame('terminal connected'));
    socket.on('error', () => {});
  });
  await new Promise<void>(r => stub.listen(0, '127.0.0.1', () => r()));
  const stubPort = (stub.address() as AddressInfo).port;
  const ok = seedUi(home, lane, forwardCmd(stubPort), 'cccccc', PW);
  const nopw = seedUi(home, lane, forwardCmd(stubPort), 'eeeeee');
  const bad = seedUi(home, lane, "echo 'ERROR: (gcloud.compute.start-iap-tunnel) IAP refused the connection' >&2; exit 255", 'dddddd');
  try {
    await boot(page);
    // Only the owner opens a box's amux: a worker is refused before any tunnel starts.
    expect((await call(page, 'POST', `/api/boxes/${ok.id}/ui`, {}, lane)).status, 'a worker opening a box UI').toBe(403);
    await openTab(page);
    const card = page.locator(`.box-card[data-box="${ok.id}"]`);
    await expect(card).toBeVisible({ timeout: 15000 });
    await card.getByRole('button', { name: 'Open', exact: true }).click();
    await expect(page.locator('#box-ui')).toBeVisible();
    await expect(page.locator('#boxes-body')).toBeHidden();
    await expect(page.locator('#box-ui-status')).toHaveText(/Connected/, { timeout: 45000 });
    const f = page.frameLocator('.box-ui-frame');
    await expect(f.locator('h1'), 'the box\'s page shows in the tab, though it said X-Frame-Options: DENY').toHaveText('box amux');
    await expect(f.locator('#path')).toHaveText('/');
    await expect(f.locator('#ws'), 'its WebSocket reaches the box, signed in at its door').toHaveText('terminal connected');
    expect(logins, 'the server signed in at the door once').toBe(1);
    const names = (await page.context().cookies()).map(c => c.name);
    expect(names.filter(n => n.startsWith('amux_door')), 'the door session never reaches the browser').toEqual([]);
    const src = new URL((await page.locator('.box-ui-frame').getAttribute('src'))!);
    expect(src.origin, 'the box is on an origin of its own').not.toBe(new URL(page.url()).origin);
    await page.screenshot({ path: info.outputPath('box-ui.png') });
    // That origin is the owner's alone: without the handoff's cookie it refuses.
    expect(await getNoCookie(src.origin + '/'), 'the box origin without a session').toBe(403);
    expect(await getNoCookie(src.toString()), 'the spent one-time link').toBe(403);
    // The header: Files opens the box's own file view in the frame; the menu holds the rest.
    await page.locator('#box-ui-files').click();
    await expect.poll(async () => (await page.locator('.box-ui-frame').getAttribute('src')) || '').toMatch(/\/#view=files$/);
    await page.locator('#box-ui-more').click();
    for (const item of ['Extend (not built yet)', 'Verify', 'Run command', 'Copy ssh', 'Stop box']) {
      await expect(page.locator('.mdx-menu').getByRole('menuitem', { name: item, exact: true })).toBeVisible();
    }
    await page.keyboard.press('Escape');
    await expect(page.locator('.mdx-menu')).toHaveCount(0);
    if (info.project.name === 'desktop') {
      await expect(page.locator('#box-ui-meta')).toContainText('$');
      // Open in window: a browser opens the box in a new tab of its own.
      const [popup] = await Promise.all([page.context().waitForEvent('page'), page.locator('#box-ui-window').click()]);
      await expect(popup.locator('h1')).toHaveText('box amux', { timeout: 30000 });
      await popup.close();
    } else {
      // On a phone, Open in window fills the screen with the box, header kept.
      await page.locator('#box-ui-window').click();
      await expect(page.locator('#box-ui')).toHaveClass(/box-ui-full/);
      const full = await page.locator('#box-ui').boundingBox();
      expect(full!.height, 'full screen').toBeGreaterThanOrEqual(page.viewportSize()!.height - 2);
      await page.screenshot({ path: info.outputPath('box-ui-full.png') });
      await page.locator('#box-ui-window').click();
      await expect(page.locator('#box-ui')).not.toHaveClass(/box-ui-full/);
    }
    if (info.project.name !== 'desktop') {
      const bar = await page.locator('.box-ui-bar').boundingBox();
      expect(bar!.height, 'one row of controls on a phone').toBeLessThanOrEqual(64);
      const back = await page.locator('#box-ui-back').boundingBox();
      expect(back!.height, '44 px touch target').toBeGreaterThanOrEqual(44);
      const frame = await page.locator('.box-ui-frame').boundingBox();
      const tab = await page.locator('#box-ui').boundingBox();
      expect(frame!.width, 'the frame fills the tab\'s width').toBeGreaterThanOrEqual(tab!.width - 2);
    }
    // Back returns to the list and hands the tunnel back.
    const released = page.waitForRequest(r => r.url().includes(`/api/boxes/${ok.id}/ui/release`));
    await page.locator('#box-ui-back').click();
    await released;
    await expect(page.locator('#box-ui')).toBeHidden();
    await expect(card).toBeVisible();

    // A tunnel that fails says why, in the tab, rather than showing a blank frame.
    await page.locator(`.box-card[data-box="${bad.id}"]`).getByRole('button', { name: 'Open', exact: true }).click();
    await expect(page.locator('#box-ui .box-ui-err')).toContainText('IAP refused the connection', { timeout: 45000 });
    await expect(page.locator('#box-ui-status')).toHaveText('Not connected');
    await expect(page.locator('.box-ui-frame')).toHaveCount(0);
    await page.locator('#box-ui-back').click();
    await expect(page.locator(`.box-card[data-box="${bad.id}"]`)).toBeVisible();

    // A door with no owner password on this machine says so.
    await page.locator(`.box-card[data-box="${nopw.id}"]`).getByRole('button', { name: 'Open', exact: true }).click();
    await expect(page.locator('#box-ui .box-ui-err')).toContainText('no owner password', { timeout: 45000 });
    await page.locator('#box-ui-back').click();
  } finally {
    stub.close();
    for (const f of [...ok.files, ...bad.files, ...nopw.files]) fs.rmSync(f, { force: true });
  }
});

// New box (docs/design/amux-box-screen.md, section 3): the shared modal with goal, done-when,
// size, capacity, ends after, Bring and owner; a live price; Start sends `amux box up`'s flags.
test('New box opened before the list arrives still offers the places', async ({ page }) => {
  let arrive = () => {};
  const arrived = new Promise<void>(done => { arrive = done; });
  await page.route(/\/api\/boxes(\?|$)/, async (route) => {
    if (route.request().method() !== 'GET') return route.fallback();
    await arrived;
    const answer = await (await route.fetch()).json();
    await route.fulfill({ json: { ...answer, places: [{ name: 'acme', provider: 'aws', title: 'Acme' }] } });
  });
  await boot(page);
  await openTab(page);
  await page.locator('#boxes-list-bar').getByRole('button', { name: '+ New box' }).click();
  const modal = page.locator('#modal-backdrop.open');
  await expect(modal).toContainText('New box');
  await expect(modal.getByLabel('Runs in')).toHaveCount(0);
  arrive();
  await expect(modal.getByLabel('Runs in').locator('option')).toHaveText(['As set for the owner', 'Acme · AWS']);
  await modal.getByLabel('Runs in').selectOption('acme');
});

test('New box prices as you choose and Start sends the box\'s goal, size, capacity and what it brings', async ({ page }, info) => {
  test.setTimeout(90_000); // one long form, priced after each change
  const home = String(info.project.metadata?.home || '');
  const lane = `pw-boxnew-${info.project.name}-${Math.random().toString(36).slice(2, 7)}`.replace(/[^a-z0-9-]/gi, '-').toLowerCase();
  const s = seed(home, lane);
  try {
    await boot(page);
    // The real quote route: the owner's only, and it says what is missing on a fresh home.
    expect((await call(page, 'POST', '/api/boxes/quote', { owner: lane, size: 'm' }, lane)).status).toBe(403);
    const real = await call(page, 'POST', '/api/boxes/quote', { owner: lane, size: 'm', ttl: '4h' });
    expect(real.status).toBe(409);
    expect(real.body.error).toContain('choose a place');
    // Two clouds a box can run in, by name (docs/design/amux-box.md, Places).
    const placesFile = path.join(home, 'boxes', 'places.json');
    if (!fs.existsSync(placesFile)) fs.writeFileSync(placesFile, JSON.stringify({
      acme: { provider: 'aws', title: 'Acme (their AWS)', settings: { AMUX_BOX_AWS_EXTERNAL_ID: 'not-for-the-page' } },
      ours: { provider: 'gcp', title: 'Our project', settings: {} } }));
    s.files.push(placesFile);
    const listed = await call(page, 'GET', '/api/boxes');
    expect(listed.body.places.map((p: any) => p.name).sort()).toEqual(['acme', 'ours']);
    expect(JSON.stringify(listed.body)).not.toContain('not-for-the-page');
    expect((await call(page, 'POST', '/api/boxes/quote', { owner: lane, size: 'm', place: 'nowhere' })).status).toBe(409);
    expect((await call(page, 'POST', '/api/boxes/quote', { owner: lane, size: '--evil' })).status).toBe(400);
    const quotes: any[] = [];
    await page.route('**/api/boxes/quote', async (route) => {
      const b = JSON.parse(route.request().postData() || '{}');
      quotes.push(b);
      const usd = b.standard ? 2.5 : 0.85;
      await route.fulfill({ json: { ok: true, exit: 0, stdout: '', stderr: '',
        result: { machine: b.size === 'l' ? 'n2-standard-16' : 'n2-standard-8', measured: true, usd_hour: usd, usd_for_ttl: usd * 4 } } });
    });
    let started: any = null;
    await page.route('**/api/boxes', async (route) => {
      if (route.request().method() !== 'POST') return route.fallback();
      started = JSON.parse(route.request().postData() || '{}');
      // The server answers at once and makes the box in the background (api/ops.rs).
      const at = Date.now();
      await route.fulfill({ status: 202, json: { ok: true, phase: 'running', op: { id: 'op-box-x', kind: 'box.up', key: 'k', title: 'Start a box', open: '',
        phase: 'applied', note: '', attempt: 1, max_attempts: 1, created_at: at, updated_at: at, finished_at: at, result: {} } } });
    });
    await openTab(page);
    await page.locator('#boxes-list-bar').getByRole('button', { name: '+ New box' }).click();
    const modal = page.locator('#modal-backdrop.open');
    await expect(modal).toContainText('New box');
    await expect(modal.locator('#box-f-price')).toHaveText(/\$0\.85\/h spot · at most \$3\.40/);
    // GPU is not built: shown, and cannot be chosen.
    await expect(modal.locator('input[name="box-f-size"][value="gpu"]')).toBeDisabled();
    // Capacity is what exists today.
    await expect(modal.locator('input[name="box-f-cap"]')).toHaveCount(2);
    await modal.locator('label.box-opt', { hasText: 'On-demand' }).click();
    await expect(modal.locator('#box-f-price')).toHaveText(/\$2\.50\/h on-demand/);
    await modal.locator('label.box-opt', { hasText: /^L$/ }).click();
    await expect.poll(() => quotes.length ? quotes[quotes.length - 1].size : '').toBe('l');
    const where = modal.getByLabel('Runs in');
    await expect(where.locator('option')).toHaveText(['As set for the owner', 'Acme (their AWS)', 'Our project · Google Cloud']);
    await where.selectOption('acme');
    await expect.poll(() => quotes[quotes.length - 1].place).toBe('acme');
    await modal.locator('#box-f-goal').fill('label 20k articles');
    await modal.locator('#box-f-check').fill('test -f ~/out/labels.parquet');
    // Bring: a folder (this server is local to the browser here), a repo, a secret, GitHub access.
    for (const [btn, value] of [['+ Folder', '/tmp/data:data'], ['+ Repo', 'mixpeek/amux'], ['+ Secret', 'hf-token'], ['+ GitHub access', 'mixpeek/mixpeek:push']]) {
      await modal.getByRole('button', { name: btn, exact: true }).click();
      await modal.locator('#box-f-bring input').last().fill(value);
    }
    await page.screenshot({ path: info.outputPath('box-new.png') });
    if (info.project.name !== 'desktop') {
      const opt = await modal.locator('label.box-opt').first().boundingBox();
      expect(opt!.height, '44 px touch target').toBeGreaterThanOrEqual(44);
      const ov = await page.evaluate(() => { const m = document.querySelector('#modal-backdrop .modal-box') as HTMLElement; return m.scrollWidth - m.clientWidth; });
      expect(ov, 'no sideways scroll in the form').toBeLessThanOrEqual(1);
    }
    await modal.getByRole('button', { name: 'Start box' }).click();
    await expect.poll(() => started).not.toBeNull();
    expect(started).toMatchObject({ goal: 'label 20k articles', check: 'test -f ~/out/labels.parquet', ttl: '4h', size: 'l', standard: true, place: 'acme',
      dirs: ['/tmp/data:data'], repos: ['mixpeek/amux'], grants: ['secret:hf-token', 'github:mixpeek/mixpeek:push'] });
  } finally {
    for (const f of s.files) fs.rmSync(f, { force: true });
  }
});
