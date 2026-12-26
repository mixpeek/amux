// THE PLATFORM GOAL AS ONE STORY (VISION.md, docs/design/platform-plan.md). Dana runs a repair shop,
// Sam works there, Pat is a customer, Mallory attacks. Fifteen steps; the score is the steps where
// every check passes. Until a feature exists its checks read "not built" and do not pass.
//
// This test is red when a check FAILS, or when the score drops below e2e/platform/floor.json. Raise
// the floor in the commit that earns it. Each route named in `needs` is the contract to build.
import { test, expect } from './fixtures';
import type { BrowserContext, Page } from '@playwright/test';
import { startOwnServer } from './own-server';
import { cleanup } from './teardown';
import { page as resultsPage, routeTable, runStep, type Result, type Step } from './platform/story';
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import * as path from 'node:path';

const APP = `<!doctype html><title>Repairs</title><h1>Repairs</h1><p id="escape">trying</p><script>
(async () => {
  const out = {};
  try { out.parent = String(parent.document.title); } catch (e) { out.parent = 'refused'; }
  try { out.cookie = document.cookie; } catch (e) { out.cookie = 'refused'; }
  try { out.api = (await fetch('/api/sessions')).status; } catch (e) { out.api = 'refused'; }
  try { out.net = (await fetch('https://example.com/')).status; } catch (e) { out.net = 'refused'; }
  document.getElementById('escape').textContent = JSON.stringify(out);
})();
</script>`;

test('a repair shop, from the first message to an app that improves itself', async ({ browser }, info) => {
  test.skip(info.project.name !== 'desktop', 'one story, told once; phones have their own specs');
  test.setTimeout(240_000);
  const own = await startOwnServer();
  const dana = await browser.newContext({ baseURL: own.url, ignoreHTTPSErrors: true, serviceWorkers: 'block', recordVideo: { dir: info.outputPath('video') } });
  const stranger = await browser.newContext({ baseURL: own.url, ignoreHTTPSErrors: true, serviceWorkers: 'block' });
  const results: Result[] = [];
  const guests: BrowserContext[] = [];
  let commit = 'unknown';
  try {
    const screen = await dana.newPage();
    await screen.goto('/');
    await screen.waitForFunction(() => !!(window as any)._AMUX_AUTH_TOKEN, { timeout: 20_000 });
    const token = await screen.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
    const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
    const api = dana.request;
    commit = (await (await api.get('/health')).json()).commit;
    const have = await routeTable(api, auth);
    const ok = async (r: any, code = 200) => { const text = await r.text(); expect(r.status(), text.slice(0, 300)).toBe(code); return text ? JSON.parse(text) : {}; };
    // Outsiders use the app's public address. `/pages/<name>/api` is the owner's own, open to this machine.
    let repairs = '';
    let key = '';
    const keyed = () => ({ Authorization: `Bearer ${key}`, 'Content-Type': 'application/json' });

    // Two teammates, each joined through a real invite. Sam is given rows; Mallory is given nothing.
    const join = async (name: string) => {
      const inv = await ok(await api.post('/api/org/invites', { headers: auth, data: { email: `${name}@shop.test`, scope_level: 'global', grant_host_access: true } }), 201);
      const ctx = await browser.newContext({ baseURL: own.url, ignoreHTTPSErrors: true, serviceWorkers: 'block' });
      guests.push(ctx);
      const p = await ctx.newPage();
      await p.goto(`/invite/${inv.token || String(inv.url).split('/').pop()}`);
      await p.locator('#name').fill(name);
      await Promise.all([p.waitForURL((u) => u.pathname === '/'), p.getByRole('button', { name: 'Join workspace' }).click()]);
      return p;
    };
    const as = async (p: Page, method: string, url: string, body?: unknown) => p.evaluate(async ([m, u, b]) => {
      const x = await fetch(u as string, { method: m as string, headers: { 'Content-Type': 'application/json' }, body: b ? JSON.stringify(b) : undefined });
      return { status: x.status, body: await x.json().catch(() => null) };
    }, [method, url, body] as const);
    const danaDoes = async (method: string, url: string, body?: unknown) => {
      const x = await api.fetch(url, { method, headers: auth, data: body as any });
      return { status: x.status(), body: await x.json().catch(() => null) };
    };
    // One shared table, made once, by the first check that needs it.
    let made: Promise<{ id: string; sam: Page; mallory: Page; grant: string }> | null = null;
    const shared = () => (made ??= (async () => {
      const t = await danaDoes('POST', '/api/tables', { app: 'repairs', name: 'jobs', fields: { unit: 'text', cost: 'number' } });
      expect(t.status, JSON.stringify(t.body)).toBe(201);
      const [sam, mallory] = [await join('sam'), await join('mallory')];
      const g = await danaDoes('POST', '/api/access/grants', { artifact: t.body.id, principal: 'person:sam@shop.test', verbs: ['read', 'add', 'change'], rows: 'own', reason: 'works here' });
      expect(g.status, JSON.stringify(g.body)).toBe(201);
      return { id: t.body.id, sam, mallory, grant: g.body.id };
    })());
    const samAdds = async (unit: string) => {
      const { id, sam } = await shared();
      const x = await as(sam, 'POST', `/api/tables/${id}/rows`, { values: { unit, cost: 5 } });
      expect(x.status, JSON.stringify(x.body)).toBe(200);
      return x.body.key as number;
    };

    const story: Step[] = [
      { n: 1, title: 'Dana asks for a repair tracker and gets an app with a table and an API', checks: [
        { name: 'the app is made with its table and routes', run: async () => {
          const made = await ok(await api.post('/api/pages', { headers: auth, data: { name: 'repairs', html: APP, worker: 'pages-e2e-none', parts: [{ part: 'table', table: 'repairs', fields: { unit: 'text', cost: 'number' }, who: 'key' }] } }), 201);
          expect(made.parts[0].error).toBeUndefined();
          expect(made.parts[0].routes).toHaveLength(5);
          key = (await ok(await api.post('/api/page-api/repairs/api-keys', { headers: auth, data: { name: 'shop' } }))).key;
          expect(key).toMatch(/^pgk_/);
        } },
        { name: 'Dana gives it a public address, and only she can approve it', run: async () => {
          const l = await ok(await api.post('/api/page-links', { headers: auth, data: { kind: 'page', path: 'repairs', title: 'Repairs' } }), 201);
          const link = l.link || l;
          expect(link.pending, 'waits for a person').toBe(true);
          repairs = `/pub/${link.id}/api/repairs`;
          expect((await stranger.request.get(repairs, { headers: keyed() })).ok(), 'closed until approved').toBe(false);
          await screen.evaluate((id) => (window as any)._pubAsPerson('approve', () => (window as any)._pubFetch('/' + id + '/approve', { method: 'POST' })), link.id);
        } },
        { name: 'a repair saved through the API is read back', run: async () => {
          const r = await stranger.request.post(repairs, { headers: keyed(), data: { unit: '4B', cost: 120.5 } });
          expect(r.ok(), await r.text()).toBe(true);
          expect(JSON.stringify(await ok(await stranger.request.get(repairs, { headers: keyed() })))).toContain('"4B"');
        } },
        { name: 'the app opens on screen', run: async () => {
          await screen.goto('/pages/repairs');
          await expect(screen.frameLocator('iframe').first().getByRole('heading', { name: 'Repairs' })).toBeVisible({ timeout: 15_000 });
        } },
        { name: 'its record names Dana, the worker and the message', needs: ['GET /api/pages/{name}/lineage'] },
      ] },
      { n: 2, title: 'Her old spreadsheet becomes a table behind an API', journey: 2, checks: [
        { name: 'an imported sheet keeps every value and answers through the API', needs: ['POST /api/tables/import'], run: async () => {
          const csv = 'Unit,Phone,Cost,Paid\r\n4B,0044 20,120.5,true\r\n"5,C",007,9,false\r\n';
          const made = await api.post('/api/tables/import?app=repairs&name=old_sheet', { headers: { ...auth, 'Content-Type': 'text/csv' }, data: Buffer.from(csv) });
          const t = await ok(made, 201);
          expect(t.rows).toBe(2);
          const got = await danaDoes('POST', `/api/tables/${t.id}/query`, { sort: 'key', sum: ['cost'] });
          expect(got.body.rows.map((x: any) => x.values)).toEqual([{ unit: '4B', phone: '0044 20', cost: 120.5, paid: true }, { unit: '5,C', phone: '007', cost: 9, paid: false }]);
          expect(got.body.sums.cost).toBe(129.5);
          const broken = await api.post('/api/tables/import?app=repairs&name=broken', { headers: { ...auth, 'Content-Type': 'text/csv' }, data: Buffer.from('Unit\r\n"never closed') });
          expect(broken.status(), 'half a sheet is refused, and leaves no table').toBe(400);
          expect(JSON.stringify((await danaDoes('GET', '/api/tables')).body)).not.toContain('broken');
        } },
      ] },
      { n: 3, title: 'She edits in GridCraft and Sam sees it without a reload', journey: 1, checks: [
        { name: 'a list opens as a sheet and saves back', needs: ['GET /api/rows/workbook', 'POST /api/rows/workbook'] },
        { name: 'the other screen changes by itself and names who did it', needs: ['GET /api/tables/{id}/feed'], run: async () => {
          const { id, sam } = await shared();
          const key = await samAdds('feed-1');
          await sam.evaluate(async (u) => {
            const w = window as any; w._heard = '';
            const r = (await fetch(u)).body!.getReader(); const d = new TextDecoder();
            (async () => { for (;;) { const x = await r.read(); if (x.done) return; w._heard += d.decode(x.value); } })();
          }, `/api/tables/${id}/feed`);
          await sam.waitForFunction(() => (window as any)._heard.includes('event: open'));
          expect((await danaDoes('PATCH', `/api/tables/${id}/rows/${key}`, { values: { unit: 'feed-2' }, version: 1 })).status).toBe(200);
          await sam.waitForFunction((k) => (window as any)._heard.includes(`"key":${k}`), key, { timeout: 5_000 });
          expect(await sam.evaluate(() => (window as any)._heard)).toMatch(/"person":"[^"]+"/);
        } },
      ] },
      { n: 4, title: 'Two people change one cell at once and nothing is lost silently', journey: 1, checks: [
        { name: 'the second save is told about the first', needs: ['PATCH /api/tables/{id}/rows/{key}'], run: async () => {
          const { id, sam } = await shared();
          const key = await samAdds('both');
          const url = `/api/tables/${id}/rows/${key}`;
          const two = await Promise.all([danaDoes('PATCH', url, { values: { unit: 'dana' }, version: 1 }), as(sam, 'PATCH', url, { values: { unit: 'sam' }, version: 1 })]);
          expect(two.map((x) => x.status).sort(), JSON.stringify(two)).toEqual([200, 409]);
          const lost = two.find((x) => x.status === 409)!, won = two[0].status === 200 ? 'dana' : 'sam';
          expect(lost.body.code).toBe('row_changed');
          expect(JSON.stringify(lost.body.current), 'and is shown the row as it is now').toContain(`"${won}"`);
        } },
      ] },
      { n: 5, title: 'The CRM and the app share a table, and Sam sees only his rows', journey: 3, checks: [
        { name: 'lists, counts, sums, sorts, pages and errors hide other people\'s rows', needs: ['POST /api/tables/{id}/query', 'POST /api/access/grants'], run: async () => {
          const { id, sam } = await shared();
          const hers = await danaDoes('POST', `/api/tables/${id}/rows`, { values: { unit: 'DANA-ONLY', cost: 9000 } });
          expect(hers.status).toBe(200);
          await samAdds('sams');
          const q = `/api/tables/${id}/query`;
          const all = await danaDoes('POST', q, { sum: ['cost'] });
          expect(JSON.stringify(all.body), 'Dana does see it, so the row is there to hide').toContain('DANA-ONLY');
          for (const ask of [{ sum: ['cost'] }, { sort: '-cost', limit: 1 }, { sort: 'cost', offset: 1 }, { filter: [['unit', 'is', 'DANA-ONLY']] }]) {
            const x = await as(sam, 'POST', q, ask);
            expect(x.status, JSON.stringify(x.body)).toBe(200);
            expect(JSON.stringify(x.body)).not.toContain('DANA-ONLY');
            expect(x.body.count).toBeLessThan(all.body.count);
            expect(Number(x.body.sums?.cost ?? 0)).toBeLessThan(9000);
          }
          const url = (k: number) => `/api/tables/${id}/rows/${k}`;
          const there = await as(sam, 'PATCH', url(hers.body.key), { values: { unit: 'x' }, version: 1 });
          const absent = await as(sam, 'PATCH', url(999_999), { values: { unit: 'x' }, version: 1 });
          expect([there.status, there.body], 'a hidden row and no row answer the same').toEqual([absent.status, absent.body]);
        } },
        { name: 'an export hides them too', needs: ['GET /api/tables/{id}/export'], run: async () => {
          const { id, sam } = await shared();
          expect((await danaDoes('POST', `/api/tables/${id}/rows`, { values: { unit: 'EXPORT-DANA', cost: 1 } })).status).toBe(200);
          await samAdds('EXPORT-SAM');
          expect(await (await api.get(`/api/tables/${id}/export`, { headers: auth })).text()).toContain('EXPORT-DANA');
          const his = await sam.evaluate(async (u) => (await fetch(u)).text(), `/api/tables/${id}/export`);
          expect(his).toContain('EXPORT-SAM');
          expect(his).not.toContain('EXPORT-DANA');
        } },
        { name: 'the CRM shows the same rows', needs: ['POST /api/tables/{id}/mounts'] },
      ] },
      { n: 6, title: 'Sam forks the app and keeps the same data', journey: 4, checks: [
        { name: 'both versions show the same live rows, and the fork adds no access', needs: ['POST /api/pages/{name}/fork'] },
      ] },
      { n: 7, title: 'The repairs app calls the invoicing app as Sam', journey: 5, checks: [
        { name: 'it works for Sam and is refused for someone without access', needs: ['POST /api/pages/{name}/call'] },
      ] },
      { n: 8, title: 'A FilmCraft clip in the record stays current', checks: [
        { name: 'an edit to the clip shows in the app, and the clip lists where it is used', needs: ['GET /api/access/{id}/used-by'] },
      ] },
      { n: 9, title: 'Mallory\'s app is refused, and the same request by someone allowed works', checks: [
        { name: 'the app\'s own SQL works, and attaching another database is refused as such', run: async () => {
          const sql = (q: string) => api.post('/api/pages/repairs/sql', { headers: auth, data: { sql: q } });
          expect(JSON.stringify(await ok(await sql('SELECT unit FROM repairs')))).toContain('4B');
          const bad = await sql(`ATTACH DATABASE '${path.join(own.home, 'amux.db')}' AS a`);
          expect(bad.status(), 'refused').toBeGreaterThanOrEqual(400);
          expect((await bad.text()).toLowerCase(), 'for this reason and no other').toMatch(/not authorized|attach/);
        } },
        { name: 'the page cannot reach its parent, amux\'s API or the network', run: async () => {
          await screen.goto('/pages/repairs');
          const said = screen.frameLocator('iframe').first().locator('#escape');
          await expect(said).not.toHaveText('trying', { timeout: 15_000 });
          expect(JSON.parse((await said.textContent())!)).toEqual({ parent: 'refused', cookie: 'refused', api: 'refused', net: 'refused' });
        } },
        { name: 'the API needs a key: none and a wrong one are refused, the right one works', run: async () => {
          expect((await stranger.request.get(repairs)).status()).toBe(401);
          expect((await stranger.request.get(repairs, { headers: { Authorization: 'Bearer pgk_wrong' } })).status()).toBe(401);
          expect((await stranger.request.get(repairs, { headers: keyed() })).status()).toBe(200);
        } },
        { name: 'every table attack is refused with authorize\'s own reason, beside a grant that works', needs: ['POST /api/access/grants', 'POST /api/tables/{id}/query'], run: async () => {
          const { id, sam, mallory } = await shared();
          const q = `/api/tables/${id}/query`;
          expect((await as(sam, 'POST', q, {})).status, 'the twin: Sam holds a grant').toBe(200);
          const no = await as(mallory, 'POST', q, {});
          expect([no.status, no.body?.code]).toEqual([404, 'not_found']);
          const self = await as(mallory, 'POST', '/api/access/grants', { artifact: id, principal: 'person:mallory@shop.test', verbs: ['read'], rows: 'all', reason: 'please' });
          expect([self.status, self.body?.code], 'nobody grants to themselves').toEqual([404, 'not_found']);
          const up = await as(sam, 'POST', '/api/access/grants', { artifact: id, principal: 'person:mallory@shop.test', verbs: ['read'], rows: 'all', reason: 'friend' });
          expect(up.status, 'Sam may open it and may not share it').toBe(403);
          const sql = await as(sam, 'POST', q, { sort: 'cost; DROP TABLE rows' });
          expect([sql.status, sql.body?.code]).toEqual([400, 'bad_request']);
          const mark = await as(sam, 'POST', `/api/tables/${id}/rows`, { values: { unit: 'x', _person: 'person:owner' } });
          expect([mark.status, mark.body?.code]).toEqual([400, 'bad_request']);
          expect((await as(sam, 'POST', q, {})).status, 'and the table still answers').toBe(200);
        } },
      ] },
      { n: 10, title: 'Pat sends a request through a public form and can read nothing', checks: [
        { name: 'one public form writes a row and reads none', needs: ['POST /api/pages/{name}/forms'] },
      ] },
      { n: 11, title: 'A bad release is undone by itself', checks: [
        { name: 'a gradual rollout stops on real errors and the old version returns', needs: ['POST /api/app-cicd/{app}/rollout'] },
      ] },
      { n: 12, title: 'Dana asks who changed this, and undoes one app\'s writes', checks: [
        // Tables can answer; the app they belong to is not an artifact yet, and the story began with it.
        { name: 'the answer reaches the first message', needs: ['GET /api/pages/{name}/lineage'] },
        { name: 'a table says which file it came from and where it is used, to those who may see it', needs: ['GET /api/access/{id}/lineage', 'POST /api/access/{id}/used'], run: async () => {
          const { id, sam } = await shared();
          const from = await ok(await api.post('/api/tables/import?app=repairs&name=price_list', { headers: { ...auth, 'Content-Type': 'text/csv' }, data: Buffer.from('Part,Price\r\nTap,12\r\n') }), 201);
          expect((await danaDoes('POST', `/api/access/${from.id}/used`, { in: id })).status).toBe(200);
          const of = async (x: string) => (await danaDoes('GET', `/api/access/${x}/lineage`)).body;
          expect((await of(from.id)).used_by.steps.map((x: any) => x.id)).toEqual([id]);
          expect((await of(id)).came_from.steps.map((x: any) => x.name || x.id)).toEqual([from.id, 'a file from outside amux']);
          const seen = await as(sam, 'GET', `/api/access/${id}/lineage`);
          expect(seen.status).toBe(200);
          expect(JSON.stringify(seen.body), 'Sam may not open the price list').not.toContain(from.id);
        } },
        { name: 'undo leaves other people\'s edits alone', needs: ['POST /api/tables/{id}/undo'], run: async () => {
          const { id } = await shared();
          const mine = (await danaDoes('POST', `/api/tables/${id}/rows`, { values: { unit: 'KEEP-DANA', cost: 1 } })).body.key;
          await samAdds('UNDO-SAM');
          const u = await danaDoes('POST', `/api/tables/${id}/undo`, { by: 'person:sam@shop.test' });
          expect(u.status, JSON.stringify(u.body)).toBe(200);
          expect(u.body.removed).toBeGreaterThan(0);
          const left = JSON.stringify((await danaDoes('POST', `/api/tables/${id}/query`, { limit: 5000 })).body);
          expect(left).toContain('KEEP-DANA');
          expect(left).not.toContain('UNDO-SAM');
          const hist = await danaDoes('GET', `/api/tables/${id}/history?key=${mine}`);
          expect(hist.body.history.map((h: any) => h.what), 'Dana\'s own row was not touched').toEqual(['add']);
        } },
      ] },
      { n: 13, title: 'Dana removes Sam\'s access while he is looking', checks: [
        { name: 'his live view, tokens and forks all stop', needs: ['DELETE /api/access/grants/{id}', 'GET /api/tables/{id}/feed', 'POST /api/pages/{name}/fork'] },
      ] },
      { n: 14, title: 'The server holding the table dies and nothing confirmed is lost', checks: [
        { name: 'the table answers from another server with every confirmed row', needs: ['POST /api/access/{id}/move'] },
      ] },
      { n: 15, title: 'amux proposes a better form, proven on use it was not tuned on', checks: [
        { name: 'the proposal beats the current form on held-out use, and Dana decides', needs: ['GET /api/access/{id}/proposals'] },
      ] },
    ];

    for (const s of story) results.push(await test.step(`${s.n}. ${s.title}`, () => runStep(s, have)));
  } finally {
    // Each on its own, so one that fails neither stops the rest nor hides what the story found.
    const keep: [string, () => unknown][] = [
      ['attach the results', () => info.attach('platform-lifecycle.json', { body: JSON.stringify({ commit, results }, null, 2), contentType: 'application/json' })],
      ['attach the page', () => info.attach('platform-lifecycle.html', { body: resultsPage(results, commit), contentType: 'text/html' })],
      // CI keeps these; scripts/goals/platform.sh reads the JSON.
      ['write the results', () => {
        const out = process.env.AMUX_PLATFORM_RESULTS;
        if (!out) return;
        const at = process.env.GITHUB_SHA || commit;
        mkdirSync(out, { recursive: true });
        writeFileSync(path.join(out, 'lifecycle.json'), JSON.stringify({ commit: at, results }, null, 2));
        writeFileSync(path.join(out, 'lifecycle.html'), resultsPage(results, at));
      }],
      ...[...guests, dana, stranger].map((c): [string, () => unknown] => ['close a browser', () => c.close()]),
      ['stop the server', () => own.stop()],
    ];
    for (const [what, how] of keep) await cleanup(what, how, info);
  }
  const passed = results.filter((r) => r.verdict === 'pass').length;
  const checks = results.flatMap((r) => r.checks.map((c) => ({ ...c, step: r.n })));
  console.log(`[platform-lifecycle] steps ${passed}/${results.length} checks ${checks.filter((c) => c.verdict === 'pass').length}/${checks.length} commit ${commit}`);
  for (const r of results) console.log(`[platform-lifecycle] ${r.n} ${r.verdict} ${r.ms}ms`);
  const floor = JSON.parse(readFileSync(path.join(__dirname, 'platform', 'floor.json'), 'utf8'));
  expect(results.length).toBe(15);
  // In the message, since a runner may keep the first line of a failure and nothing else.
  const failed = checks.filter((c) => c.verdict === 'fail');
  expect(failed.length, `checks that can run and failed: ${failed.map((c) => `${c.step} ${c.name}: ${String(c.why).replace(/\s+/g, ' ').slice(0, 220)}`).join(' | ')}`).toBe(0);
  expect(passed, 'steps passed, against the floor').toBeGreaterThanOrEqual(floor.steps);
  expect(checks.filter((c) => c.verdict === 'pass').length, 'checks passed, against the floor').toBeGreaterThanOrEqual(floor.checks);
});
