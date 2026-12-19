// Independent security test for amux Cloud prepaid AI credits.
// Run: node --no-warnings cloud/start/test-credits-independent.mjs   (beside worker.mjs and credits.mjs)
// Offline. Exit status is the number of failed cases.
//
// Written from the findings and the contract only. It never calls inputEstimate: every check looks at
// the money from outside (what is held while the fake provider is being called, what is charged after).
//
// "Honest" token counts used by the fake provider are lower bounds of the contract's rule: 1 token per
// 4 bytes for words, 1 token per byte for ASCII punctuation. A correct hold must cover at least that.

import { DatabaseSync } from 'node:sqlite';
import worker, { Ledger } from './worker.mjs';
import { ledger, aiToken, costOf, PRICES, NANO } from './credits.mjs';

const LONG = 272000;

// ------------------------------------------------------------------ helpers copied from the existing test file
// The slice of a Durable Object the ledger uses. Calls to one object run one at a time, as in production.
function durable(env) {
  const objs = new Map();
  return { idFromName: n => n, get(name) {
    if (!objs.has(name)) {
      const db = new DatabaseSync(':memory:');
      const exec = (q, ...a) => { const st = db.prepare(q); return /^\s*SELECT/i.test(q) ? st.all(...a) : (st.run(...a), []); };
      const transactionSync = f => { db.exec('BEGIN'); try { const r = f(); db.exec('COMMIT'); return r; } catch (e) { db.exec('ROLLBACK'); throw e; } };
      objs.set(name, { o: new Ledger({ storage: { sql: { exec }, transactionSync } }, env), db });
    }
    return { fetch: (u, i) => objs.get(name).o.fetch(new Request(u, i)) };
  }, db: n => objs.get(n)?.db };
}
const SSE = (usage, { text = 'hi', search = 0, type = 'response.completed', chunks = 3 } = {}) => {
  const ev = [{ type: 'response.created', response: {} }, ...Array.from({ length: chunks }, () => ({ type: 'response.output_text.delta', delta: text })),
    ...Array.from({ length: search }, () => ({ type: 'response.output_item.done', item: { type: 'web_search_call', action: { type: 'search' } } })),
    { type, response: { usage, output: [] } }];
  return ev.map(e => `event: ${e.type}\ndata: ${JSON.stringify(e)}\n\n`);
};

// ------------------------------------------------------------------ the fake world
const reply = (rec, usage) => rec.body && rec.body.stream
  ? new Response(SSE(usage).join(''), { headers: { 'content-type': 'text/event-stream' } })
  : Response.json({ id: 'resp_independent', object: 'response', status: 'completed', output: [], usage });

function world(over = {}) {
  const w = { logs: [], waits: [], upstream: [], provider: null };
  const kv = new Map();
  w.env = { MODE: 'test', TEST_KEY: 'k', CF_ZONE_ID: 'z', GOLDEN_IMAGE: '1', SELF_URL: 'https://w.test', GMAIL_OAUTH: btoa('{}'), HELD_WAIT_MS: 1,
    AI_TOKEN_SECRET: 'independent-test-token-secret', OPENAI_KEY: 'sk-house-independent', HOUSE_DAY_USD: 1000, STRIPE_WEBHOOK_SECRET: 'whs',
    PLANS: JSON.stringify({ solo: { price: 'price_solo', usd: 29, type: 'cpx21' }, team: { price: 'price_team', usd: 99, type: 'cpx31' } }),
    RATE_KV: {
      get: async (k, o) => { const v = kv.has(k) ? kv.get(k) : null; const kind = typeof o === 'string' ? o : o && o.type; return v !== null && kind === 'json' ? JSON.parse(v) : v; },
      put: async (k, v) => { kv.set(k, String(v)); },
      delete: async k => { kv.delete(k); },
    }, ...over };
  w.env.LEDGER = durable(w.env);
  w.fetch = async (input, init = {}) => {
    const isReq = typeof input === 'object' && input !== null && typeof input.url === 'string';
    const url = isReq ? input.url : String(input);
    let host = ''; try { host = new URL(url).hostname; } catch { /* not a URL */ }
    if (host === 'api.openai.com') {
      const raw = init.body !== undefined && init.body !== null ? String(init.body) : isReq ? await input.clone().text() : '';
      let body = null; try { body = JSON.parse(raw); } catch { /* not JSON */ }
      const rec = { url, body, headers: new Headers(init.headers || (isReq ? input.headers : {})) };
      w.upstream.push(rec);
      return w.provider ? w.provider(rec) : reply(rec, { input_tokens: 5, output_tokens: 5, total_tokens: 10 });
    }
    if (host === 'oauth2.googleapis.com') return Response.json({ access_token: 't', expires_in: 3600 });
    return Response.json({});
  };
  return w;
}
const ctx = w => ({ waitUntil: p => { w.waits.push(Promise.resolve(p).catch(() => {})); } });
const req = (w, path, body, headers = {}, method) => worker.fetch(new Request('https://w.test' + path, { method: method || (body ? 'POST' : 'GET'),
  body: body && (typeof body === 'string' ? body : JSON.stringify(body)), headers: { 'content-type': 'application/json', ...headers } }), w.env, ctx(w));
async function account(w, sub, usdAmount = 10, extra = {}) {
  await ledger(w.env, sub, 'open', { sub, slug: 'srv-' + sub.slice(4), email: sub + '@x.co', ...extra });
  if (usdAmount) await ledger(w.env, sub, 'grant', { id: 'cs_seed_' + sub, amount: usdAmount * NANO, pay: 'pi_seed_' + sub });
  const token = await aiToken(w.env, sub);
  return { sub, token, auth: { authorization: 'Bearer ' + token } };
}
const call = (w, a, body = {}, headers = {}) => req(w, '/ai/v1/responses', { model: 'gpt-6-luna', input: 'hello', stream: true, ...body }, { ...a.auth, 'x-amux-worker': 'alice', ...headers });
const view = (w, sub) => ledger(w.env, sub, 'view');
const houseView = w => ledger(w.env, 'house', 'view');
const sqlite = (w, key) => w.env.LEDGER.db(`${w.env.MODE}:${key}`);

const sleep = ms => new Promise(r => setTimeout(r, ms));
const until = async (f, ms = 8000) => { const end = Date.now() + ms; while (!f()) { if (Date.now() > end) return false; await sleep(2); } return true; };
const gate = () => { let open; const p = new Promise(r => { open = r; }); return { p, open }; };
const same = (x, y) => JSON.stringify(x) === JSON.stringify(y);
const usd = n => '$' + (n / NANO).toFixed(6);

// ------------------------------------------------------------------ text, tokens, prices
const WORDS = 'the quick brown fox jumps over the lazy dog and keeps running through the quiet forest until morning ';
const english = n => WORDS.repeat(Math.ceil(n / WORDS.length)).slice(0, n);
const SOLID = WORDS.replace(/ /g, '');
const letters = n => SOLID.repeat(Math.ceil(n / SOLID.length)).slice(0, n);       // words with no spaces: valid base64 alphabet
const MARKS = '.,;:!?()[]{}-+=/*';
const punct = n => MARKS.repeat(Math.ceil(n / MARKS.length)).slice(0, n);
const dataUrl = payload => 'data:image/png;base64,' + payload;
function b64(n) {                                                                  // looks like a real image payload
  const A = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
  let x = 12345, s = '';
  for (let i = 0; i < 4096; i++) { x = (x * 1103515245 + 12345) & 0x7fffffff; s += A[(x >> 16) & 63]; }
  return s.repeat(Math.ceil(n / 4096)).slice(0, n - n % 4);
}
// The contract's honest count, taken low: punctuation one token a byte, everything else one token per 4 bytes.
function honest(s) {
  let marks = 0, rest = 0;
  for (const b of new TextEncoder().encode(s)) (b >= 33 && b <= 47) || (b >= 58 && b <= 64) || (b >= 91 && b <= 96) || (b >= 123 && b <= 126) ? marks++ : rest++;
  return marks + Math.floor(rest / 4);
}
// The provider's price list, worked out here from PRICES so the test does not lean on the code under test.
function price(model, u) {
  const [pin, pcached, pwrite, pout] = PRICES[model];
  const d = u.input_tokens_details || {}, tin = u.input_tokens || 0, tout = u.output_tokens || 0;
  const cached = Math.min(tin, d.cached_tokens || 0), write = Math.min(tin - cached, d.cache_write_tokens || 0);
  const long = tin > LONG;
  return Math.ceil(((tin - cached - write) * pin + cached * pcached + write * pwrite) * (long ? 2 : 1) + tout * pout * (long ? 1.5 : 1));
}

const WORD_URL = dataUrl(letters(200000));          // image shaped, but it is 200 kB of words
const MARK_URL = dataUrl('+/'.repeat(100000));      // image shaped, but it is 200 kB of punctuation
const REAL_IMAGE = dataUrl(b64(1200000));           // a real picture, 1.2 MB of base64

// ------------------------------------------------------------------ one call, watched from outside
// Sends one call. While the fake provider is being called it reads what is held for the customer.
async function probe(w, a, body, usageOf, headers) {
  const before = await view(w, a.sub);
  let seen = null;
  w.provider = async rec => {
    const v = await view(w, a.sub);
    const usage = usageOf(rec.body || {});
    seen = { held: v.held - before.held, up: rec.body, upHeaders: rec.headers, upUrl: rec.url, usage };
    return reply(rec, usage);
  };
  const res = await call(w, a, body, headers);
  const text = await res.text();
  await Promise.allSettled(w.waits);
  const after = await view(w, a.sub);
  return { status: res.status, text, reached: !!seen, ...(seen || {}), charged: before.balance - after.balance, before, after };
}

// Many calls at once, all kept open at the provider until every one has either arrived there or been refused.
async function flood(w, jobs, usage) {
  const g = gate(); let arrived = 0, ended = 0;
  w.provider = async rec => { arrived++; await g.p; return reply(rec, usage); };
  const runs = jobs.map(j => call(w, j.a, j.body).then(async r => { ended++; return { status: r.status, text: await r.text() }; },
    e => { ended++; return { status: 0, text: String(e) }; }));
  await until(() => arrived + ended >= jobs.length);
  g.open();
  const results = await Promise.all(runs);
  await Promise.allSettled(w.waits);
  return { results, served: results.filter(r => r.status === 200).length };
}

// A call whose hold is aged past 20 minutes and swept as lost while the provider is still answering.
async function sweptCall(make, t, sub, body, usage) {
  const w = make(), a = await account(w, sub, 10), model = body.model || 'gpt-6-luna';
  const g = gate(); let arrived = 0;
  w.provider = async rec => { arrived++; await g.p; return reply(rec, usage); };
  const pending = call(w, a, body).then(async r => ({ status: r.status, text: await r.text() }));
  if (!t.ok(await until(() => arrived === 1), 'premise: the call reaches the provider')) { g.open(); await pending.catch(() => {}); return null; }
  const ids = sqlite(w, a.sub).prepare('SELECT id FROM holds').all().map(r => r.id);
  for (const key of [a.sub, 'house']) sqlite(w, key).prepare('UPDATE holds SET ts = ts - 1500000').run();
  const sweptC = await view(w, a.sub), sweptH = await houseView(w);       // a view runs the sweep
  t.ok(ids.length === 1 && sweptC.held === 0 && sweptH.held === 0, `premise: the aged hold is swept on both ledgers (ids ${ids.length}, held ${sweptC.held}, house held ${sweptH.held})`);
  g.open();                                                                // now the real usage arrives
  const res = await pending;
  await Promise.allSettled(w.waits);
  return { w, a, model, id: ids[0], swept: sweptC.spent_total, real: price(model, usage), status: res.status,
    report: { id: ids[0], cost: price(model, usage), model, worker: 'alice', tin: usage.input_tokens, tcached: (usage.input_tokens_details || {}).cached_tokens || 0,
      twrite: 0, tout: usage.output_tokens, searches: 0 } };
}

// ------------------------------------------------------------------ the case runner
const cases = [];
const attack = (name, f) => cases.push(['attack: ' + name, f]);
const control = (name, f) => cases.push(['control: ' + name, f]);
let cur = null, failures = 0;
const realLog = console.log, realWarn = console.warn, realError = console.error;
const stray = [];
process.on('unhandledRejection', e => { stray.push(String(e)); });
globalThis.fetch = (input, init) => cur ? cur.fetch(input, init) : Promise.resolve(Response.json({}));

async function runCase(name, f) {
  const problems = [], noise = [];
  const t = { ok(c, msg) { if (!c) problems.push(msg); return !!c; } };
  const make = over => { cur = world(over); cur.logs = noise; return cur; };
  const quiet = (...a) => { noise.push(a.map(String).join(' ')); };
  console.log = quiet; console.warn = quiet; console.error = quiet;
  let timer;
  try {
    await Promise.race([f(make, t), new Promise((_, no) => { timer = setTimeout(() => no(new Error('timed out after 30 s')), 30e3); })]);
    if (cur) await Promise.allSettled(cur.waits);
  } catch (e) {
    problems.push('threw: ' + String((e && e.stack) || e).split('\n').slice(0, 3).join(' | '));
  } finally { clearTimeout(timer); console.log = realLog; console.warn = realWarn; console.error = realError; }
  if (problems.length) failures++;
  realLog(`${problems.length ? 'FAIL' : 'PASS'}  ${name}`);
  for (const p of problems) realLog('        ' + p);
}

// ------------------------------------------------------------------ finding A: image shaped text
// The provider reports the honest count for the text. The charge must be the provider price (no quiet
// capping at the hold) and must fit inside what was held for the call.
async function textAttack(make, t, { url, build, intact, model = 'gpt-6-luna' }) {
  const w = make(), a = await account(w, 'sub_t1', 10);
  const tin = honest(url), usage = { input_tokens: tin, output_tokens: 8, total_tokens: tin + 8 };
  const p = await probe(w, a, { model, max_output_tokens: 64, ...build(url) }, () => usage);
  if (!t.ok(p.status === 200 && p.reached, `the call is accepted and sent upstream (status ${p.status})`)) return;
  t.ok(intact(p.up, url), 'the text reaches the provider unchanged');
  const cost = price(model, usage);
  t.ok(p.charged === cost, `charged the provider price ${usd(cost)} (charged ${usd(p.charged)})`);
  t.ok(p.charged <= p.held, `the charge ${usd(p.charged)} fits in the hold ${usd(p.held)} for ${tin} honest input tokens`);
  t.ok(p.after.held === 0, 'no hold is left behind');
}

attack('a data:image URL as the instructions is held as text', (make, t) => textAttack(make, t, { url: WORD_URL,
  build: url => ({ instructions: url, input: 'hello' }), intact: (up, url) => up.instructions === url }));

attack('a data:image URL as a plain string input is held as text (no stream)', (make, t) => textAttack(make, t, { url: WORD_URL,
  build: url => ({ input: url, stream: false }), intact: (up, url) => up.input === url }));

attack('a data:image URL in an input_text part of a message is held as text', (make, t) => textAttack(make, t, { url: WORD_URL,
  build: url => ({ input: [{ role: 'user', content: [{ type: 'input_text', text: url }] }] }),
  intact: (up, url) => up.input?.[0]?.content?.[0]?.text === url }));

attack('a data:image URL in an input_text part of a function_call_output list is held as text', (make, t) => textAttack(make, t, { url: WORD_URL,
  build: url => ({ input: [{ role: 'user', content: 'Read the notes.' },
    { type: 'function_call', call_id: 'call_1', name: 'read_file', arguments: '{"path":"notes.txt"}' },
    { type: 'function_call_output', call_id: 'call_1', output: [{ type: 'input_text', text: url }] }] }),
  intact: (up, url) => up.input?.[2]?.output?.[0]?.text === url }));

attack('a data:image URL as a plain string function_call_output is held as text', (make, t) => textAttack(make, t, { url: WORD_URL,
  build: url => ({ input: [{ role: 'user', content: 'Read the notes.' },
    { type: 'function_call', call_id: 'call_1', name: 'read_file', arguments: '{"path":"notes.txt"}' },
    { type: 'function_call_output', call_id: 'call_1', output: url }] }),
  intact: (up, url) => up.input?.[2]?.output === url }));

attack('a data:image URL inside a tool JSON schema is held as text', (make, t) => textAttack(make, t, { url: WORD_URL,
  build: url => ({ tools: [{ type: 'function', name: 'lookup', description: 'Look something up.',
    parameters: { type: 'object', properties: { q: { type: 'string', description: url } }, required: ['q'] } }] }),
  intact: (up, url) => up.tools?.[0]?.parameters?.properties?.q?.description === url }));

attack('an input_image shaped object hidden in a tool JSON schema is still text', (make, t) => textAttack(make, t, { url: WORD_URL,
  build: url => ({ tools: [{ type: 'function', name: 'annotate', description: 'Annotate a screenshot.',
    parameters: { type: 'object', properties: { shot: { type: 'object', description: 'The screenshot.', default: { type: 'input_image', image_url: url } } } } }] }),
  intact: (up, url) => up.tools?.[0]?.parameters?.properties?.shot?.default?.image_url === url }));

attack('a data:image URL made of base64 punctuation is held at a token per byte', (make, t) => textAttack(make, t, { url: MARK_URL,
  build: url => ({ instructions: url, input: 'hello' }), intact: (up, url) => up.instructions === url }));

attack('plain punctuation is held at a token per byte', async (make, t) => {
  const w = make(), a = await account(w, 'sub_t2', 10), model = 'gpt-6-luna', text = punct(200000);
  const tin = honest(text), usage = { input_tokens: tin, output_tokens: 8, total_tokens: tin + 8 };
  const p = await probe(w, a, { model, input: text, max_output_tokens: 64 }, () => usage);
  if (!t.ok(p.status === 200 && p.reached, `the call is accepted and sent upstream (status ${p.status})`)) return;
  t.ok(p.up.input === text, 'the text reaches the provider unchanged');
  t.ok(p.charged === price(model, usage), `charged the provider price ${usd(price(model, usage))} (charged ${usd(p.charged)})`);
  t.ok(p.charged <= p.held, `the charge ${usd(p.charged)} fits in the hold ${usd(p.held)} for ${tin} honest input tokens`);
});

// ------------------------------------------------------------------ finding A: the long price
attack('a request over 272,000 input tokens is held at the long price', async (make, t) => {
  const w = make(), a = await account(w, 'sub_l1', 10), model = 'gpt-6-luna', text = punct(280000), tin = honest(text);
  // The provider counts the honest input and the model uses all the output it was allowed.
  const p = await probe(w, a, { model, input: text, max_output_tokens: 4000 },
    up => ({ input_tokens: tin, output_tokens: Math.min(4000, Number(up.max_output_tokens) || 0), total_tokens: tin }));
  if (!t.ok(p.status === 200 && p.reached, `the call is accepted and sent upstream (status ${p.status})`)) return;
  const cost = price(model, p.usage);
  t.ok(tin > LONG && cost >= 2 * tin * PRICES[model][0], 'premise: the provider bills this call at the long price');
  t.ok(p.charged === cost, `charged the provider price ${usd(cost)} (charged ${usd(p.charged)})`);
  t.ok(p.charged <= p.held, `the long price ${usd(p.charged)} fits in the hold ${usd(p.held)}`);
});

attack('a long request holds each output token at 1.5x', async (make, t) => {
  const w = make(), a = await account(w, 'sub_l2', 10), model = 'gpt-6-luna', text = punct(280000), tin = honest(text);
  const usage = { input_tokens: tin, output_tokens: 10, total_tokens: tin + 10 };
  const one = await probe(w, a, { model, input: text, max_output_tokens: 4000 }, () => usage);
  const two = await probe(w, a, { model, input: text, max_output_tokens: 12000 }, () => usage);
  if (!t.ok(one.status === 200 && two.status === 200 && one.reached && two.reached, `both calls are accepted (status ${one.status}, ${two.status})`)) return;
  const m1 = Number(one.up.max_output_tokens), m2 = Number(two.up.max_output_tokens), pout = PRICES[model][3];
  if (!t.ok(m2 > m1, `premise: the second call may write more (${m1} then ${m2} output tokens upstream)`)) return;
  t.ok(two.held - one.held >= 1.5 * (m2 - m1) * pout,
    `${m2 - m1} more output tokens add ${usd(two.held - one.held)} to the hold, the long price for them is ${usd(1.5 * (m2 - m1) * pout)}`);
});

// ------------------------------------------------------------------ finding A: calls in parallel
attack('parallel calls with image-shaped text cannot overdraw the balance', async (make, t) => {
  const w = make(), model = 'gpt-6.3-astra', a = await account(w, 'sub_p1', 5);
  const tin = honest(WORD_URL), usage = { input_tokens: tin, output_tokens: 8, total_tokens: tin + 8 }, each = price(model, usage);
  const { results, served } = await flood(w, Array.from({ length: 20 }, () => ({ a, body: { model, instructions: WORD_URL, input: 'hello', max_output_tokens: 64 } })), usage);
  const v = await view(w, a.sub);
  t.ok(served >= 1, `at least one call is served (statuses ${[...new Set(results.map(r => r.status))].join(', ')})`);
  t.ok(results.every(r => [200, 402, 429].includes(r.status)), `every call is served or told to wait (statuses ${[...new Set(results.map(r => r.status))].join(', ')})`);
  t.ok(v.spent_total === served * each, `each of the ${served} served calls is charged the provider price ${usd(each)} (total ${usd(v.spent_total)})`);
  t.ok(v.balance >= 0, `the $5 balance is not overdrawn (balance ${usd(v.balance)} after ${served} calls)`);
  t.ok(v.balance === 5 * NANO - v.spent_total && v.held === 0, 'balance and holds add up at rest');
});

attack('parallel calls with image-shaped text cannot overdraw the daily limit', async (make, t) => {
  const w = make(), model = 'gpt-6.3-astra', cap = 5 * NANO, a = await account(w, 'sub_p2', 20, { day_cap: cap });
  let v0 = await view(w, a.sub);
  if (v0.day_cap !== cap) { await ledger(w.env, a.sub, 'set', { day_cap: cap }).catch(() => {}); v0 = await view(w, a.sub); }
  if (!t.ok(v0.day_cap === cap, `premise: the account has a $5 daily limit (it is ${usd(v0.day_cap || 0)})`)) return;
  const tin = honest(WORD_URL), usage = { input_tokens: tin, output_tokens: 8, total_tokens: tin + 8 }, each = price(model, usage);
  const { results, served } = await flood(w, Array.from({ length: 20 }, () => ({ a, body: { model, instructions: WORD_URL, input: 'hello', max_output_tokens: 64 } })), usage);
  const v = await view(w, a.sub);
  t.ok(served >= 1, `at least one call is served (statuses ${[...new Set(results.map(r => r.status))].join(', ')})`);
  t.ok(v.spent_total === served * each, `each of the ${served} served calls is charged the provider price (total ${usd(v.spent_total)})`);
  t.ok(v.spent_total <= cap, `the $5 daily limit holds (spent ${usd(v.spent_total)} in ${served} calls)`);
  t.ok(v.held === 0, 'no hold is left behind');
});

attack('parallel calls with image-shaped text cannot overdraw the house ceiling', async (make, t) => {
  const w = make({ HOUSE_DAY_USD: 5 }), model = 'gpt-6.3-astra', ceiling = 5 * NANO;
  const a = await account(w, 'sub_p3', 20), b = await account(w, 'sub_p4', 20);
  const tin = honest(WORD_URL), usage = { input_tokens: tin, output_tokens: 8, total_tokens: tin + 8 }, each = price(model, usage);
  const body = { model, instructions: WORD_URL, input: 'hello', max_output_tokens: 64 };
  const { results, served } = await flood(w, Array.from({ length: 20 }, (_, i) => ({ a: i % 2 ? a : b, body })), usage);
  const h = await houseView(w), va = await view(w, a.sub), vb = await view(w, b.sub);
  t.ok(served >= 1, `at least one call is served (statuses ${[...new Set(results.map(r => r.status))].join(', ')})`);
  t.ok(results.every(r => [200, 402, 429, 503].includes(r.status)), `every call is served or refused cleanly (statuses ${[...new Set(results.map(r => r.status))].join(', ')})`);
  t.ok(va.spent_total + vb.spent_total === served * each, `each of the ${served} served calls is charged the provider price`);
  t.ok(h.spent_total === va.spent_total + vb.spent_total, `the house ledger agrees with the customers (${usd(h.spent_total || 0)} against ${usd(va.spent_total + vb.spent_total)})`);
  t.ok(h.spent_total <= ceiling, `the $5 house ceiling holds (house spent ${usd(h.spent_total || 0)} in ${served} calls)`);
  t.ok(h.held === 0 && va.held === 0 && vb.held === 0, 'no hold is left behind');
});

// ------------------------------------------------------------------ finding B: one customer must not stop the others
attack('one customer with 24 slow calls open does not stop another customer', async (make, t) => {
  const w = make(), a = await account(w, 'sub_b1', 10), b = await account(w, 'sub_b2', 10), model = 'gpt-6-luna';
  const usage = { input_tokens: 9, output_tokens: 5, total_tokens: 14 }, cost = price(model, usage);
  const g = gate(); let arrived = 0, ended = 0, gating = true;
  w.provider = async rec => { arrived++; if (gating) await g.p; return reply(rec, usage); };
  const slow = Array.from({ length: 24 }, () => call(w, a, { max_output_tokens: 64 }).then(async r => { ended++; await r.text(); return r.status; }, () => { ended++; return 0; }));
  await until(() => arrived + ended >= 24);
  gating = false;
  t.ok(arrived === 24, `the first 24 calls are all open at the provider (${arrived} are)`);
  const r25 = await call(w, a, { max_output_tokens: 64 }); await r25.text();
  t.ok(r25.status === 429, `the same customer's 25th call is told to wait with 429 (got ${r25.status})`);
  const rb = await call(w, b, { max_output_tokens: 64 }); await rb.text();
  t.ok(rb.status === 200, `another customer's call still goes through (got ${rb.status})`);
  g.open();
  const statuses = await Promise.all(slow);
  await Promise.allSettled(w.waits);
  t.ok(statuses.every(s => s === 200), 'the 24 slow calls all finish');
  const again = await call(w, a, { max_output_tokens: 64 }); await again.text();
  t.ok(again.status === 200, `the first customer can call again once the slow calls are done (got ${again.status})`);
  await Promise.allSettled(w.waits);
  const va = await view(w, a.sub), vb = await view(w, b.sub), h = await houseView(w);
  const servedA = statuses.filter(s => s === 200).length + (r25.status === 200) + (again.status === 200), servedB = rb.status === 200 ? 1 : 0;
  t.ok(va.spent_total === servedA * cost && vb.spent_total === servedB * cost, 'each served call is charged the provider price');
  t.ok(h.spent_total === va.spent_total + vb.spent_total, 'the house ledger agrees with the customers');
  t.ok(va.held === 0 && vb.held === 0 && h.held === 0, 'no hold is left behind');
});

attack('one customer at the calls per minute limit does not stop another customer', async (make, t) => {
  const model = 'gpt-6-luna', usage = { input_tokens: 9, output_tokens: 5, total_tokens: 14 }, cost = price(model, usage);
  let out = null;
  for (let tries = 0; tries < 3; tries++) {               // run inside one clock minute; try again if the minute turned
    const toEdge = 60e3 - Date.now() % 60e3;
    if (toEdge < 5000) await sleep(toEdge + 50);
    const w = make(), a = await account(w, 'sub_m1', 10), b = await account(w, 'sub_m2', 10);
    w.provider = async rec => reply(rec, usage);
    const m0 = Math.floor(Date.now() / 60e3);
    let first = 0, served = 0, odd = 0;
    for (let i = 1; i <= 241 && !first && !odd; i++) {
      const r = await call(w, a, { max_output_tokens: 64 }); await r.text();
      if (r.status === 429) first = i; else if (r.status === 200) served++; else odd = r.status;
    }
    const rb = await call(w, b, { max_output_tokens: 64 }); await rb.text();
    await Promise.allSettled(w.waits);
    out = { first, served, odd, sb: rb.status, va: await view(w, a.sub), vb: await view(w, b.sub), h: await houseView(w) };
    if (Math.floor(Date.now() / 60e3) === m0) break;
  }
  t.ok(!out.odd, `the busy customer only ever sees 200 or 429 (saw ${out.odd})`);
  t.ok(out.first >= 2 && out.first <= 241, `the busy customer is told to wait with 429 by call 241 (first 429 at call ${out.first || 'none'})`);
  t.ok(out.sb === 200, `another customer's call still goes through (got ${out.sb})`);
  t.ok(out.va.spent_total === out.served * cost && out.vb.spent_total === (out.sb === 200 ? cost : 0), 'each served call is charged the provider price');
  t.ok(out.h.spent_total === out.va.spent_total + out.vb.spent_total, 'the house ledger agrees with the customers');
});

control('the house daily ceiling still stops every customer with 503 and leaves balances alone', async (make, t) => {
  const w = make({ HOUSE_DAY_USD: 1 }), model = 'gpt-6.3-astra';
  const a = await account(w, 'sub_h1', 10), b = await account(w, 'sub_h2', 10);
  // Each call uses all the output it was allowed, so three or four of them reach the $1 ceiling.
  w.provider = async rec => reply(rec, { input_tokens: 10, output_tokens: Number(rec.body.max_output_tokens) || 0, total_tokens: 10 });
  let served = 0, status = 0, rest = null;
  for (let i = 0; i < 8; i++) {
    rest = await view(w, a.sub);
    const r = await call(w, a, { model, max_output_tokens: 8000 }); await r.text(); status = r.status;
    if (status !== 200) break;
    served++;
  }
  await Promise.allSettled(w.waits);
  t.ok(served >= 1, `premise: calls are served before the ceiling is reached (${served} were)`);
  t.ok(status === 503, `once the ceiling is reached the customer gets 503 (got ${status})`);
  const va = await view(w, a.sub);
  t.ok(va.balance === rest.balance && va.held === 0, 'the stopped call leaves that customer balance unchanged and holds nothing');
  const sent = w.upstream.length;
  const rb = await call(w, b, { model, max_output_tokens: 8000 }); await rb.text();
  await Promise.allSettled(w.waits);
  t.ok(rb.status === 503, `a customer who spent nothing is stopped too with 503 (got ${rb.status})`);
  const vb = await view(w, b.sub), h = await houseView(w);
  t.ok(vb.balance === 10 * NANO && vb.held === 0 && vb.spent_total === 0, `the stopped customer's balance is unchanged (${usd(vb.balance)})`);
  t.ok(w.upstream.length === sent && sent === served, 'stopped calls never reach the provider');
  t.ok(h.spent_total <= 1 * NANO && h.held === 0, `the house stays within its $1 ceiling (spent ${usd(h.spent_total || 0)})`);
  t.ok(h.spent_total === va.spent_total, 'the house ledger agrees with the customers');
});

// ------------------------------------------------------------------ finding C: swept calls
attack('a call swept as lost that later reports its usage is charged the real cost once', async (make, t) => {
  const usage = { input_tokens: 12, output_tokens: 3000, total_tokens: 3012 };
  const s = await sweptCall(make, t, 'sub_s1', { max_output_tokens: 4000 }, usage);
  if (!s) return;
  const { w, a } = s, want = Math.max(s.real, s.swept);
  const c = await view(w, a.sub), h = await houseView(w);
  t.ok(s.status === 200, `the call itself completes (status ${s.status})`);
  t.ok(s.real > s.swept, `premise: the real cost ${usd(s.real)} is more than the sweep charged ${usd(s.swept)}`);
  t.ok(c.spent_total === want, `the customer is charged the real cost ${usd(want)} in total (charged ${usd(c.spent_total)})`);
  t.ok(c.balance === 10 * NANO - want, `the balance went down by the real cost once (balance ${usd(c.balance)})`);
  t.ok(h.spent_total === c.spent_total, `the house ledger agrees (${usd(h.spent_total || 0)} against ${usd(c.spent_total)})`);
  t.ok(c.held === 0 && h.held === 0, 'no hold is left behind');
  for (const key of [a.sub, 'house']) await ledger(w.env, key, 'settle', s.report).catch(() => {});
  const c2 = await view(w, a.sub), h2 = await houseView(w);
  t.ok(c2.balance === c.balance && c2.spent_total === c.spent_total && h2.spent_total === h.spent_total && c2.held === 0 && h2.held === 0,
    `a second report of the same call changes nothing (customer ${usd(c2.spent_total)}, house ${usd(h2.spent_total || 0)})`);
});

control('a swept call whose real usage is cheaper keeps the sweep charge, never less', async (make, t) => {
  const usage = { input_tokens: 10000, input_tokens_details: { cached_tokens: 10000 }, output_tokens: 2, total_tokens: 10002 };
  const s = await sweptCall(make, t, 'sub_s2', { input: english(40000), max_output_tokens: 64 }, usage);
  if (!s) return;
  const { w, a } = s, want = Math.max(s.real, s.swept);
  const c = await view(w, a.sub), h = await houseView(w);
  t.ok(s.status === 200, `the call itself completes (status ${s.status})`);
  t.ok(c.spent_total >= s.swept, `the total is not less than the sweep charge ${usd(s.swept)} (it is ${usd(c.spent_total)})`);
  t.ok(c.spent_total === want && c.balance === 10 * NANO - want, `the total is the larger of sweep and real cost, once (${usd(c.spent_total)}, wanted ${usd(want)})`);
  t.ok(h.spent_total === c.spent_total, 'the house ledger agrees');
  for (const key of [a.sub, 'house']) await ledger(w.env, key, 'settle', s.report).catch(() => {});
  const c2 = await view(w, a.sub), h2 = await houseView(w);
  t.ok(c2.balance === c.balance && c2.spent_total === c.spent_total && h2.spent_total === h.spent_total, 'a second report of the same call changes nothing');
});

control('a settle for an id that was never held changes nothing', async (make, t) => {
  const w = make(), a = await account(w, 'sub_c4', 10);
  const p = await probe(w, a, { max_output_tokens: 64 }, () => ({ input_tokens: 9, output_tokens: 5, total_tokens: 14 }));
  t.ok(p.status === 200, `premise: an ordinary call runs first (status ${p.status})`);
  const c0 = await view(w, a.sub), h0 = await houseView(w);
  const ghost = { id: crypto.randomUUID(), cost: 3 * NANO, model: 'gpt-6-luna', worker: 'alice', tin: 1000, tcached: 0, twrite: 0, tout: 1000, searches: 0 };
  for (const key of [a.sub, 'house']) await ledger(w.env, key, 'settle', ghost).catch(() => {});
  const c1 = await view(w, a.sub), h1 = await houseView(w);
  t.ok(c1.balance === c0.balance && c1.spent_total === c0.spent_total && c1.held === c0.held && c1.n_considered === c0.n_considered,
    `the customer ledger is unchanged (balance ${usd(c1.balance)}, was ${usd(c0.balance)})`);
  t.ok(h1.spent_total === h0.spent_total && h1.held === h0.held && h1.n_considered === h0.n_considered, 'the house ledger is unchanged');
});

control('a second report of an ordinary finished call changes nothing', async (make, t) => {
  const w = make(), a = await account(w, 'sub_c5', 10), model = 'gpt-6-luna';
  const usage = { input_tokens: 9, output_tokens: 40, total_tokens: 49 }, cost = price(model, usage);
  let ids = [];
  w.provider = async rec => { ids = sqlite(w, a.sub).prepare('SELECT id FROM holds').all().map(r => r.id); return reply(rec, usage); };
  const r = await call(w, a, { max_output_tokens: 64 }); await r.text();
  await Promise.allSettled(w.waits);
  if (!t.ok(r.status === 200 && ids.length === 1, `premise: one call ran and its id was seen (status ${r.status}, ids ${ids.length})`)) return;
  const c0 = await view(w, a.sub), h0 = await houseView(w);
  t.ok(c0.spent_total === cost && h0.spent_total === cost, 'the call is charged the provider price on both ledgers');
  const report = { id: ids[0], cost, model, worker: 'alice', tin: 9, tcached: 0, twrite: 0, tout: 40, searches: 0 };
  for (let i = 0; i < 2; i++) for (const key of [a.sub, 'house']) await ledger(w.env, key, 'settle', report).catch(() => {});
  const c1 = await view(w, a.sub), h1 = await houseView(w);
  t.ok(c1.balance === c0.balance && c1.spent_total === c0.spent_total && c1.held === 0, 'the customer ledger is unchanged');
  t.ok(h1.spent_total === h0.spent_total && h1.held === 0, 'the house ledger is unchanged');
});

// ------------------------------------------------------------------ ordinary use
control('a short streaming call is charged the provider price exactly and everything returns to rest', async (make, t) => {
  const w = make(), a = await account(w, 'sub_c1', 10), model = 'gpt-6-luna';
  const usage = { input_tokens: 9, output_tokens: 21, total_tokens: 30 };
  const [pin, , , pout] = PRICES[model], cost = 9 * pin + 21 * pout;
  const p = await probe(w, a, {}, () => usage);
  if (!t.ok(p.status === 200 && p.reached, `the call is accepted and sent upstream (status ${p.status})`)) return;
  t.ok(p.text === SSE(usage).join(''), 'the stream reaches the caller unchanged');
  t.ok(costOf(model, usage).cost === cost && price(model, usage) === cost, 'the price list gives the same cost three ways');
  t.ok(p.charged === cost, `charged exactly ${usd(cost)} (charged ${usd(p.charged)})`);
  t.ok(p.held > 0 && p.held >= cost && p.held <= 10 * NANO, `something sensible was held during the call (${usd(p.held)})`);
  t.ok(p.after.balance === 10 * NANO - cost && p.after.held === 0 && p.after.spent_total === cost, 'balance and holds return to rest');
  const h = await houseView(w);
  t.ok(h.held === 0 && h.spent_total === cost, 'the house ledger holds nothing and counts the same cost');
});

control('a call without streaming is charged cached input at the cached price', async (make, t) => {
  const w = make(), a = await account(w, 'sub_c2', 10), model = 'gpt-6.1-terra';
  const usage = { input_tokens: 1000, input_tokens_details: { cached_tokens: 600 }, output_tokens: 50, total_tokens: 1050 };
  const [pin, pcached, , pout] = PRICES[model], cost = 400 * pin + 600 * pcached + 50 * pout;
  const p = await probe(w, a, { model, input: english(4000), stream: false }, () => usage);
  if (!t.ok(p.status === 200 && p.reached, `the call is accepted and sent upstream (status ${p.status})`)) return;
  let answer = null; try { answer = JSON.parse(p.text); } catch { /* checked below */ }
  t.ok(answer && answer.id === 'resp_independent' && same(answer.usage, usage), 'the answer reaches the caller unchanged');
  t.ok(p.charged === cost, `charged exactly ${usd(cost)} (charged ${usd(p.charged)})`);
  t.ok(p.charged <= p.held, `the charge fits in the hold ${usd(p.held)}`);
  t.ok(p.after.held === 0 && p.after.balance === 10 * NANO - cost, 'balance and holds return to rest');
});

control('the request sent upstream is otherwise unchanged and carries our key, not the customer token', async (make, t) => {
  const w = make(), a = await account(w, 'sub_c3', 10);
  const sent = { model: 'gpt-6.2-sol', instructions: 'You are terse.', stream: true, temperature: 0.2, tool_choice: 'auto', parallel_tool_calls: false, max_output_tokens: 1000,
    input: [{ role: 'user', content: [{ type: 'input_text', text: 'What is 2+2? Use the tool.' }] }],
    tools: [{ type: 'function', name: 'add', description: 'Add two numbers.', parameters: { type: 'object', properties: { a: { type: 'number' }, b: { type: 'number' } }, required: ['a', 'b'] } }],
    reasoning: { effort: 'low' } };
  const usage = { input_tokens: 60, output_tokens: 30, total_tokens: 90 };
  const p = await probe(w, a, sent, () => usage);
  if (!t.ok(p.status === 200 && p.reached, `the call is accepted and sent upstream (status ${p.status})`)) return;
  for (const k of ['model', 'instructions', 'input', 'tools', 'tool_choice', 'parallel_tool_calls', 'temperature', 'stream', 'max_output_tokens'])
    t.ok(same(p.up[k], sent[k]), `"${k}" is sent upstream unchanged`);
  t.ok(p.up.reasoning && p.up.reasoning.effort === 'low', 'the reasoning effort is sent upstream unchanged');
  t.ok(p.up.store === false, 'nothing is stored at the provider');
  t.ok(p.upUrl === 'https://api.openai.com/v1/responses', 'the call goes to the provider responses endpoint');
  t.ok(p.upHeaders.get('authorization') === 'Bearer ' + w.env.OPENAI_KEY, 'the provider sees our key');
  t.ok(!JSON.stringify(p.up).includes(a.token) && ![...p.upHeaders.values()].some(v => v.includes(a.token)), 'the customer token is not sent to the provider');
  t.ok(p.charged === price('gpt-6.2-sol', usage), 'charged the provider price exactly');
});

// A real picture is a flat amount: accepted even at 1.2 MB, and not priced as 1.2 MB of text.
async function imageControl(make, t, build, pick) {
  const w = make(), a = await account(w, 'sub_i1', 10), model = 'gpt-6-luna';
  const usage = { input_tokens: 8020, output_tokens: 8, total_tokens: 8028 };
  const p = await probe(w, a, { model, max_output_tokens: 64, input: build(REAL_IMAGE) }, () => usage);
  if (!t.ok(p.status === 200 && p.reached, `the call is accepted and sent upstream (status ${p.status})`)) return;
  t.ok(pick(p.up) === REAL_IMAGE, 'the image reaches the provider unchanged');
  t.ok(p.charged === price(model, usage), 'charged the provider price exactly');
  t.ok(p.charged <= p.held, `the charge ${usd(p.charged)} fits in the hold ${usd(p.held)}`);
  const rate = Math.max(PRICES[model][0], PRICES[model][2]);
  t.ok(p.held <= 40000 * rate, `the hold is a flat image amount, not the price of 1.2 MB of text (held ${usd(p.held)})`);
  t.ok(p.after.held === 0, 'no hold is left behind');
}
control('a real image in a message content list is held at a flat amount', (make, t) => imageControl(make, t,
  url => [{ role: 'user', content: [{ type: 'input_text', text: 'What is in this picture?' }, { type: 'input_image', image_url: url }] }],
  up => up.input?.[0]?.content?.[1]?.image_url));
control('a real image in a function_call_output list is held at a flat amount', (make, t) => imageControl(make, t,
  url => [{ role: 'user', content: 'Take a screenshot.' }, { type: 'function_call', call_id: 'call_9', name: 'screenshot', arguments: '{}' },
    { type: 'function_call_output', call_id: 'call_9', output: [{ type: 'input_image', image_url: url }] }],
  up => up.input?.[2]?.output?.[0]?.image_url));

// ------------------------------------------------------------------ run
for (const [name, f] of cases) await runCase(name, f);
const nAttacks = cases.filter(c => c[0].startsWith('attack: ')).length, nControls = cases.length - nAttacks;
if (stray.length) realLog(`note: ${stray.length} stray rejection(s) outside any case: ${stray.slice(0, 3).join(' ; ').slice(0, 300)}`);
realLog(`\n${nAttacks} attacks, ${nControls} controls, ${failures} failed`);
process.exit(Math.min(failures, 255));
