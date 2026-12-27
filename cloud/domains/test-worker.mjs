// node cloud/domains/test-worker.mjs : the real worker against an in-memory Cloudflare.
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import worker, { validHost } from './worker.mjs';

const key = n => (n + '-').repeat(20).slice(0, 40), sha = s => createHash('sha256').update(s).digest('hex');
let hosts, dns, calls;
const reset = () => { hosts = []; dns = [{ id: 'd0', name: 'shop.apps.example', type: 'A', content: '1.1.1.1', comment: null }]; calls = []; };
const env = { CF_TOKEN: 't', CF_ZONE_ID: 'z', ZONE: 'example', MAX_HOSTNAMES: '3', SERVERS: JSON.stringify({
  a: { sha256: sha(key('a')), origin: 'a.example', suffixes: ['apps.example'], names: ['cal.example', 'shop.apps.example'] }, b: { sha256: sha(key('b')), origin: 'b.example', suffixes: ['b.example'] } }) };
globalThis.fetch = async (url, { method, body }) => {
  const u = new URL(url), p = u.pathname.replace('/client/v4/zones/z', ''), b = body && JSON.parse(body); calls.push(`${method} ${p}`);
  const ok = (result, extra) => Response.json({ success: true, result, ...extra });
  if (p === '/dns_records' && method === 'GET') return ok(dns.filter(r => r.name === u.searchParams.get('name')));
  if (p === '/dns_records') { dns.push({ id: 'd' + dns.length, ...b }); return ok(b); }
  if (p.startsWith('/dns_records/')) { dns = dns.filter(r => r.id !== p.split('/')[2]); return ok({}); }
  if (p === '/custom_hostnames' && method === 'GET') { const h = u.searchParams.get('hostname'); return ok(h ? hosts.filter(x => x.hostname.includes(h)) : hosts, { result_info: { total_count: hosts.length } }); }
  if (p === '/custom_hostnames') { const h = { id: 'h' + hosts.length, status: 'pending', ...b, ssl: { status: 'initializing' } }; hosts.push(h); return ok(h); }
  const h = hosts.find(x => x.id === p.split('/')[2]);
  if (method === 'DELETE') { hosts = hosts.filter(x => x !== h); return ok({}); }
  return ok(h);
};
const call = async (who, method, path) => { const r = await worker.fetch(new Request('https://d.example' + path, { method, headers: who ? { authorization: 'Bearer ' + key(who) } : {} }), env); return [r.status, await r.json()]; };
const tests = {
  async 'no key, or a wrong one, gets nothing and calls nothing'() {
    for (const w of ['', 'zz']) assert.equal((await call(w, 'PUT', '/v1/domains/x.apps.example'))[0], 401);
    assert.equal(calls.length, 0);
  },
  async 'a name under the server\'s suffix gets its DNS record made, once'() {
    for (let i = 0; i < 2; i++) { const [s, d] = await call('a', 'PUT', '/v1/domains/demo.apps.example'); assert.equal(s, 200); assert.equal(d.status, 'setup'); assert.deepEqual(d.records, []); }
    assert.equal(hosts.length, 1); assert.equal(hosts[0].custom_origin_server, 'a.example');
    const mine = dns.filter(r => r.name === 'demo.apps.example'); assert.equal(mine.length, 1); assert.equal(mine[0].proxied, true);
  },
  async 'an exact name in the zone works for its server only, and is still never taken over'() {
    const [s, d] = await call('a', 'PUT', '/v1/domains/cal.example'); assert.equal(s, 200); assert.equal(d.managed, true);
    assert.equal(dns.filter(r => r.name === 'cal.example').length, 1);
    assert.equal((await call('b', 'PUT', '/v1/domains/cal.example'))[0], 403);
    assert.equal((await call('a', 'PUT', '/v1/domains/x.cal.example'))[0], 403);
    assert.equal((await call('a', 'PUT', '/v1/domains/shop.apps.example'))[1].code, 'in_use');
    await call('a', 'DELETE', '/v1/domains/cal.example'); assert.ok(!dns.some(r => r.name === 'cal.example'));
  },
  async 'someone\'s own domain says which CNAME to add, and no DNS is touched'() {
    const [, d] = await call('a', 'PUT', '/v1/domains/app.customer.test');
    assert.equal(d.status, 'dns'); assert.deepEqual(d.records, [{ type: 'CNAME', name: 'app.customer.test', value: 'a.example' }]);
    assert.ok(!calls.some(c => c.includes('dns_records')));
  },
  async 'a name already in DNS is never taken over'() { assert.equal((await call('a', 'PUT', '/v1/domains/shop.apps.example'))[1].code, 'in_use'); assert.equal(hosts.length, 0); },
  async 'the zone, other suffixes and deeper names are refused'() {
    for (const h of ['example.example', 'x.example', 'x.b.example', 'x.y.apps.example', 'b.example']) assert.equal((await call('a', 'PUT', '/v1/domains/' + h))[0], 403, h);
    assert.equal(hosts.length, 0);
  },
  async 'one server cannot read, take or remove another\'s name'() {
    await call('a', 'PUT', '/v1/domains/app.customer.test');
    assert.equal((await call('b', 'PUT', '/v1/domains/app.customer.test'))[0], 409);
    assert.equal((await call('b', 'GET', '/v1/domains/app.customer.test'))[0], 404);
    await call('b', 'DELETE', '/v1/domains/app.customer.test'); assert.equal(hosts.length, 1);
    assert.deepEqual((await call('b', 'GET', '/v1/domains'))[1].domains, []);
  },
  async 'the free allowance is never passed, and a refusal leaves no record behind'() {
    for (const n of [1, 2, 3]) assert.equal((await call('a', 'PUT', `/v1/domains/s${n}.apps.example`))[0], 200);
    assert.equal((await call('a', 'PUT', '/v1/domains/s4.apps.example'))[1].code, 'limit');
    assert.equal(hosts.length, 3); assert.ok(!dns.some(r => r.name === 's4.apps.example'));
  },
  async 'an unknown total counts as full'() { const v = env.MAX_HOSTNAMES; env.MAX_HOSTNAMES = undefined; try { assert.equal((await call('a', 'PUT', '/v1/domains/n.customer.test'))[1].code, 'limit'); } finally { env.MAX_HOSTNAMES = v; } },
  async 'status follows Cloudflare\'s two states'() {
    await call('a', 'PUT', '/v1/domains/app.customer.test'); const get = async () => (await call('a', 'GET', '/v1/domains/app.customer.test'))[1].status;
    hosts[0].status = 'active'; assert.equal(await get(), 'certificate'); hosts[0].ssl.status = 'active'; assert.equal(await get(), 'active');
    hosts[0].status = 'moved'; assert.equal(await get(), 'error');
    hosts[0].status = 'pending'; hosts[0].verification_errors = ['custom hostname does not CNAME to this zone.'];
    assert.equal((await call('a', 'GET', '/v1/domains/app.customer.test'))[1].detail, 'The record has not been seen yet.');
  },
  async 'removing takes the hostname and only our own record'() {
    await call('a', 'PUT', '/v1/domains/demo.apps.example'); await call('a', 'DELETE', '/v1/domains/demo.apps.example');
    assert.equal(hosts.length, 0); assert.deepEqual(dns.map(r => r.name), ['shop.apps.example']);
    await call('a', 'DELETE', '/v1/domains/shop.apps.example'); assert.equal(dns.length, 1);
  },
  async 'only plain host names pass'() { for (const h of ['a', '*.a.com', 'a_b.com', '1.2.3.4', '-a.com', 'a..b', 'a.com/x']) assert.equal(validHost(h), false, h); assert.ok(validHost('www.a-b.co.uk')); },
};
const quiet = console.log; let failed = 0;
for (const [name, run] of Object.entries(tests)) { reset(); console.log = () => {}; let e; try { await run(); } catch (x) { e = x; } console.log = quiet; if (e) failed++; console.log(e ? `FAIL ${name}\n${e.stack}` : `ok   ${name}`); }
console.log(`${Object.keys(tests).length - failed}/${Object.keys(tests).length} passed`); process.exit(failed ? 1 : 0);
