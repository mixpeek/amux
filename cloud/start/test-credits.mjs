// Offline tests for prepaid AI credits (credits.mjs and its routes in worker.mjs): the real modules, a
// real SQLite under the ledger, and fakes for OpenAI, Stripe, Gmail, Hetzner and Cloudflare.
// Run: node cloud/start/test-credits.mjs     The exit status is the number of failures.
import crypto from 'node:crypto';
import { DatabaseSync } from 'node:sqlite';
import worker, { Ledger } from './worker.mjs';
import { ledger, aiToken, costOf, cleanRequest, inputEstimate, PRICES, NANO, CENT, topupFee } from './credits.mjs';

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
function world(over = {}) {
  const w = { mail: [], logs: [], sent: [], refunds: [], sessions: [], subs: {}, pis: {}, servers: [], fail: {}, waits: [] };
  const kv = new Map();
  w.env = { MODE: 'test', TEST_KEY: 'k', CF_ZONE_ID: 'z', GOLDEN_IMAGE: '1', SELF_URL: 'https://w.test', GMAIL_OAUTH: btoa('{}'), HELD_WAIT_MS: 1,
            STRIPE_WEBHOOK_SECRET: 'whs', DOOR_ENTRY_SECRET: 'd', AI_TOKEN_SECRET: crypto.randomBytes(32).toString('hex'), OPENAI_KEY: 'sk-house-secret', HOUSE_DAY_USD: '100',
            PLANS: JSON.stringify({ plans: [{ id: 'team', server_type: 'cx43', stripe_lookup_key: 'team' }] }),
            RATE_KV: { get: async k => kv.get(k) ?? null, put: async (k, v) => { kv.set(k, v); } }, ...over };
  w.env.LEDGER = durable(w.env);
  w.usage = { input_tokens: 1000, output_tokens: 100, input_tokens_details: { cached_tokens: 0 } };
  w.openai = async o => new Response(new Blob(SSE(w.usage)).stream(), { headers: { 'content-type': 'text/event-stream' } });
  const ok = d => Response.json(d);
  w.fetch = async (url, o = {}) => {
    const u = new URL(String(url)), m = o.method || 'GET', p = u.pathname;
    if (u.host === 'api.openai.com') { w.sent.push({ body: JSON.parse(o.body), headers: o.headers }); return w.openai(o); }
    if (u.host === 'oauth2.googleapis.com') return ok({ access_token: 't', expires_in: 3600 });
    if (u.host === 'gmail.googleapis.com') { w.mail.push(Buffer.from(JSON.parse(o.body).raw, 'base64url').toString()); return ok({}); }
    if (u.host === 'api.hetzner.cloud') {
      if (p === '/v1/servers' && m === 'POST') { const b = JSON.parse(o.body); const s = { id: w.servers.length + 1, ...b, created: new Date().toISOString(), public_net: { ipv4: { ip: '192.0.2.1' } } }; w.servers.push(s); return ok({ server: s }); }
      if (p === '/v1/servers') return ok({ servers: w.servers.filter(s => (u.searchParams.get('label_selector') || '').split(',').every(x => { const [k, v] = x.split('='); return s.labels[k] === v; })) });
      if (/^\/v1\/servers\/\d+$/.test(p) && m === 'DELETE') { w.servers = w.servers.filter(s => s.id !== Number(p.split('/').pop())); return ok({}); }
      return ok({ images: [], image: { id: 9 } });
    }
    if (u.host === 'api.cloudflare.com') return ok({ success: true, result: [] });
    if (u.host === 'us.i.posthog.com') return ok({});
    if (u.host === 'api.stripe.com') {
      const f = new URLSearchParams(o.body || u.search.slice(1));
      let x;
      if (p === '/v1/refunds') {
        if (w.fail.refund) { w.fail.refund--; return Response.json({ error: { message: 'boom' } }, { status: 500 }); }
        const key = o.headers['idempotency-key'];
        if (!w.refunds.some(r => r.key === key)) w.refunds.push({ key, pay: f.get('payment_intent'), cents: f.get('amount') ? Number(f.get('amount')) : 'all' });
        return ok({ id: 're' });
      }
      if ((x = p.match(/^\/v1\/payment_intents\/(.+)$/))) return ok(w.pis[x[1]]);
      if (p === '/v1/checkout/sessions' && m === 'POST') { const s = { id: 'cs_test_' + (w.sessions.length + 1), url: 'https://pay.test/' + w.sessions.length, status: 'open', created: 1, params: f, metadata: { ai_sub: f.get('metadata[ai_sub]'), ai_cents: f.get('metadata[ai_cents]') } }; w.sessions.push(s); return ok(s); }
      if (p === '/v1/checkout/sessions') return ok({ data: w.sessions.filter(s => s.status === f.get('status')) });
      if ((x = p.match(/^\/v1\/subscriptions\/(.+)$/))) {
        const s = w.subs[x[1]]; if (!s) return Response.json({ error: { message: 'none' } }, { status: 404 });
        if (m === 'DELETE') s.status = 'canceled';
        if (m === 'POST') for (const [k, v] of f) { const y = k.match(/^metadata\[(.+)\]$/); if (y) { if (v) s.metadata[y[1]] = v; else delete s.metadata[y[1]]; } }
        return ok(s);
      }
      if (p === '/v1/subscriptions') return ok({ data: Object.values(w.subs).filter(s => (!f.get('status') || f.get('status') === 'all' || s.status === f.get('status')) && (!f.get('customer') || s.customer === f.get('customer'))) });
      if (p === '/v1/prices') return ok({ data: [{ id: 'price' }] });
      if (p === '/v1/customers') return ok({ data: [] });
    }
    throw new Error(`fake: ${m} ${url}`);
  };
  return w;
}
async function run(w, f) {
  globalThis.fetch = w.fetch; const orig = console.log;
  console.log = s => { try { w.logs.push(JSON.parse(s)); } catch { w.logs.push(s); } };
  try { const r = await f(); await Promise.all(w.waits); return r; } finally { console.log = orig; }
}
const ctx = w => ({ waitUntil: p => w.waits.push(p) });
const req = (w, path, body, headers = {}, method) => worker.fetch(new Request('https://w.test' + path, { method: method || (body ? 'POST' : 'GET'),
  body: body && (typeof body === 'string' ? body : JSON.stringify(body)), headers }), w.env, ctx(w));
async function account(w, sub = 'sub_a1', usdAmount = 10, extra = {}) {
  w.subs[sub] = { id: sub, status: 'active', created: 1, customer: 'cus_' + sub, metadata: { slug: sub.replace('sub_', 'srv-'), plan: 'team', email: sub + '@x.co' } };
  await ledger(w.env, sub, 'open', { sub, slug: 'srv-' + sub.slice(4), email: sub + '@x.co', ...extra });
  if (usdAmount) await ledger(w.env, sub, 'grant', { id: 'cs_seed_' + sub, amount: usdAmount * NANO, pay: 'pi_seed_' + sub });
  return { sub, auth: { authorization: 'Bearer ' + await aiToken(w.env, sub) } };
}
const call = (w, a, body = {}, headers = {}) => req(w, '/ai/v1/responses', { model: 'gpt-6-luna', input: 'hello', stream: true, ...body }, { ...a.auth, 'x-amux-worker': 'alice', ...headers });
const view = (w, sub) => ledger(w.env, sub, 'view');
const hook = (w, type, object) => {
  const body = JSON.stringify({ type, data: { object } }), t = Math.floor(Date.now() / 1000);
  return req(w, '/webhooks/stripe', body, { 'stripe-signature': `t=${t},v1=${crypto.createHmac('sha256', 'whs').update(`${t}.${body}`).digest('hex')}` });
};
const paidSession = (sub, usdAmount, id = 'cs_test_p1', pay = 'pi_1') => ({ id, mode: 'payment', payment_status: 'paid', currency: 'usd', payment_intent: pay,
  amount_total: usdAmount * 100 + topupFee(usdAmount), metadata: { ai_sub: sub, ai_cents: String(usdAmount * 100) } });

let failures = 0;
const test = async (name, f) => { try { await f(); console.log('PASS', name); } catch (e) { failures++; console.log('FAIL', name, '-', e.stack.split('\n').slice(0, 3).join(' | ')); } };
const eq = (a, b, what) => { if (JSON.stringify(a) !== JSON.stringify(b)) throw new Error(`${what}: got ${JSON.stringify(a)}, want ${JSON.stringify(b)}`); };

await test('a call is charged exactly the provider price, to the worker that made it, with our key', async () => {
  const w = world(), a = await account(w);
  w.usage = { input_tokens: 10000, output_tokens: 500, input_tokens_details: { cached_tokens: 6000, cache_write_tokens: 1000 } };
  const text = await run(w, async () => (await call(w, a, { model: 'gpt-6.1-terra' })).text());
  eq(/response.completed/.test(text), true, 'stream passed through');
  // 3000 * $1 + 6000 * $0.05 + 1000 * $1.25 + 500 * $5, per million
  const want = 3000 * 1000 + 6000 * 50 + 1000 * 1250 + 500 * 5000, v = await view(w, a.sub);
  eq([v.spent_total, v.balance, v.held, v.by_worker[0].name, v.by_worker[0].cost], [want, 10 * NANO - want, 0, 'alice', want], 'ledger');
  eq([w.sent[0].headers.authorization, w.sent[0].body.store], ['Bearer sk-house-secret', false], 'sent with our key, not stored');
  eq(text.includes('sk-house'), false, 'key not echoed');
});
await test('long requests cost 2x input and 1.5x output, and web searches a cent each', async () => {
  eq(costOf('gpt-6.1-terra', { input_tokens: 300000, output_tokens: 1000 }).cost, 300000 * 2000 + 1000 * 7500, 'long');
  const w = world(), a = await account(w);
  w.openai = async () => new Response(new Blob(SSE(w.usage, { search: 2 })).stream());
  await run(w, async () => (await call(w, a, { tools: [{ type: 'web_search' }] })).text());
  eq((await view(w, a.sub)).spent_total, costOf('gpt-6-luna', w.usage).cost + 2e7, 'two searches');
});
await test('no credit, no call: zero balance, unknown account, forged and foreign tokens never reach the provider', async () => {
  const w = world(), a = await account(w, 'sub_zero', 0), b = await account(w, 'sub_rich', 50);
  eq((await run(w, () => call(w, a))).status, 402, 'empty');
  const good = b.auth.authorization;
  const forged = [good.slice(0, -1) + (good.endsWith('0') ? '1' : '0'), good.replace('sub_rich', 'sub_zero'), a.auth.authorization.replace('sub_zero', 'sub_rich'), 'Bearer x', ''];
  for (const t of forged) eq((await run(w, () => call(w, { auth: { authorization: t } }))).status, 401, 'forged ' + t.slice(7, 20));
  const never = { auth: { authorization: 'Bearer ' + await aiToken(w.env, 'sub_never') } };
  eq((await run(w, () => call(w, never))).status, 401, 'no account');
  eq(w.sent.length, 0, 'provider calls');
});
await test('100 calls at once cannot spend more than the balance', async () => {
  const w = world(), a = await account(w, 'sub_burst', 1);
  w.usage = { input_tokens: 10, output_tokens: 4000, input_tokens_details: {} };
  let open = 0, most = 0;                   // the provider takes a moment, so the calls really overlap
  w.openai = async () => { most = Math.max(most, ++open); await new Promise(r => setTimeout(r, 60)); open--; return new Response(new Blob(SSE(w.usage)).stream()); };
  await run(w, () => Promise.all(Array.from({ length: 100 }, async () => (await call(w, a, { model: 'gpt-6.3-astra', max_output_tokens: 4000 })).text())));
  const v = await view(w, a.sub);
  eq(v.balance >= 0 && v.held === 0, true, `balance ${v.balance} held ${v.held}`);
  eq(w.sent.length <= 6, true, `provider calls ${w.sent.length}`);
  eq(most > 1, true, 'calls overlapped');
});
await test('the output limit sent to the provider shrinks to what the balance can pay', async () => {
  const w = world(), a = await account(w, 'sub_small', 1);
  await run(w, async () => (await call(w, a, { model: 'gpt-6.3-astra', max_output_tokens: 999999 })).text());
  const cap = w.sent[0].body.max_output_tokens;
  eq(cap < 25000 && cap >= 4000, true, 'cap ' + cap);
});
await test('a caller who leaves mid-answer is still charged the full usage', async () => {
  const w = world(), a = await account(w);
  w.usage = { input_tokens: 5000, output_tokens: 9000, input_tokens_details: {} };
  w.openai = async () => { const parts = SSE(w.usage, { chunks: 20 }); let i = 0; return new Response(new ReadableStream({ async pull(c) { await new Promise(r => setTimeout(r, 1)); if (i < parts.length) c.enqueue(Buffer.from(parts[i++])); else c.close(); } })); };
  await run(w, async () => { const r = (await call(w, a)).body.getReader(); await r.read(); await r.cancel(); });
  const v = await view(w, a.sub);
  eq([v.spent_total, v.held], [costOf('gpt-6-luna', w.usage).cost, 0], 'charged and released');
});
await test('an answer with no usage costs its hold; a refused call costs nothing and hides our account', async () => {
  const w = world(), a = await account(w);
  w.usage = undefined;
  await run(w, async () => (await call(w, a)).text());
  const spent = (await view(w, a.sub)).spent_total;
  eq(spent > 0, true, 'charged the hold');
  w.openai = async () => Response.json({ error: { code: 'insufficient_quota', message: 'org-secret has no quota' } }, { status: 429 });
  const r = await run(w, () => call(w, a)), t = await r.text();
  eq([r.status, t.includes('org-secret'), (await view(w, a.sub)).spent_total, (await view(w, a.sub)).held], [429, false, spent, 0], 'released');
  eq(w.mail.some(m => /OpenAI key was refused/.test(m)), true, 'operator told');
});
await test('requests are cleaned: no other models, stored objects, paid tools or usage hiding', async () => {
  eq(/do not cover/.test(cleanRequest({ model: 'gpt-5.5-pro', input: 'x' }).error), true, 'model');
  eq(/do not cover/.test(cleanRequest({ model: 'constructor', input: 'x' }).error), true, 'prototype name');
  for (const item of [{ type: 'item_reference', id: 'rs_1' }, { role: 'user', content: [{ type: 'input_image', file_id: 'file-1' }] }, { role: 'user', content: [{ type: 'input_file', file_url: 'https://x' }] }])
    eq(/not available/.test(cleanRequest({ model: 'gpt-6-luna', input: [item] }).error), true, JSON.stringify(item));
  const c = cleanRequest({ model: 'gpt-6-luna', background: true, service_tier: 'priority', store: true, previous_response_id: 'r', prompt: { id: 'p' }, metadata: {}, stream_options: {},
    tools: [{ type: 'function', name: 'f' }, { type: 'code_interpreter' }, { type: 'mcp' }, { type: 'image_generation' }, { type: 'shell', environment: { type: 'container_auto' } }, { type: 'namespace', tools: [{ type: 'file_search' }] }],
    input: [{ type: 'additional_tools', tools: [{ type: 'computer_use' }, { type: 'custom', name: 'sh' }] }] }).body;
  eq(Object.keys(c).sort(), ['input', 'max_output_tokens', 'model', 'store', 'tools'], 'fields');
  eq([c.tools, c.input[0].tools, c.store], [[{ type: 'function', name: 'f' }, { type: 'namespace', tools: [] }], [{ type: 'custom', name: 'sh' }], false], 'tools');
  const w = world(), a = await account(w);
  await run(w, async () => (await call(w, a, {}, { 'x-codex-exclude': 'usage', 'openai-organization': 'org_x' })).text());
  eq(Object.keys(w.sent[0].headers).filter(h => /exclude|organization/.test(h)), [], 'headers not forwarded');
});
await test('the token estimate covers dense text and images', async () => {
  eq([inputEstimate({ input: 'a'.repeat(4000) }) >= 1000, inputEstimate({ input: '漢'.repeat(100) }) >= 300, inputEstimate({ input: '{;'.repeat(500) }) >= 1000], [true, true, true], 'text');
  const url = 'data:image/png;base64,' + 'A'.repeat(400000), img = { type: 'input_image', image_url: url };
  for (const item of [{ role: 'user', content: [img] }, { type: 'function_call_output', output: [img] }]) {
    const n = inputEstimate({ input: [item] });
    eq(n < 12000 && n >= 10000, true, 'image is flat');
  }
  for (const b of [{ input: 'x', instructions: url }, { input: url }, { input: [{ role: 'user', content: [{ type: 'input_text', text: url }] }] },
    { input: 'x', tools: [{ type: 'function', parameters: { type: 'input_image', image_url: url } }] }])
    eq(inputEstimate(b) > 200000, true, 'an image anywhere else is text');
});
await test('the ceiling on our own bill stops every customer, and their balances are untouched', async () => {
  const w = world({ HOUSE_DAY_USD: '0.5' }), a = await account(w, 'sub_h1', 50), b = await account(w, 'sub_h2', 50);
  w.usage = { input_tokens: 10, output_tokens: 12000, input_tokens_details: {} };
  await run(w, async () => (await call(w, a, { model: 'gpt-6.3-astra', max_output_tokens: 12000 })).text());
  const r = await run(w, () => call(w, b, { model: 'gpt-6.3-astra', max_output_tokens: 12000 }));
  const v = await view(w, b.sub);
  eq([r.status, v.balance, v.held, w.sent.length], [503, 50 * NANO, 0, 1], 'second customer');
  eq(w.mail.filter(m => /daily spending ceiling/.test(m)).length, 1, 'operator told once');
});
await test("a new account's day limit holds whatever its balance", async () => {
  const w = world(), a = await account(w, 'sub_new', 100);
  w.usage = { input_tokens: 10, output_tokens: 32000, input_tokens_details: {} };
  await run(w, async () => { for (let i = 0; i < 60; i++) await (await call(w, a, { model: 'gpt-6.3-astra' })).text(); });
  const v = await view(w, a.sub);
  eq(v.spent_today <= 50 * NANO && v.balance >= 50 * NANO, true, `spent ${v.spent_today / NANO}`);
});
await test('a top-up adds credit once, only when paid, and only for a listed amount', async () => {
  const w = world(), a = await account(w, 'sub_top', 0), s = paidSession(a.sub, 25);
  await run(w, async () => { await hook(w, 'checkout.session.completed', { ...s, payment_status: 'unpaid' }); });
  eq((await view(w, a.sub)).balance, 0, 'unpaid adds nothing');
  await run(w, async () => { for (let i = 0; i < 3; i++) eq((await hook(w, 'checkout.session.completed', s)).status, 200, 'delivery'); });
  eq((await view(w, a.sub)).balance, 25 * NANO, 'three deliveries, one credit');
  await run(w, () => hook(w, 'checkout.session.completed', { ...s, id: 'cs_x', amount_total: 100 }));
  await run(w, () => hook(w, 'checkout.session.completed', { ...s, id: 'cs_y', metadata: { ai_sub: a.sub, ai_cents: '999999' } }));
  await run(w, () => hook(w, 'checkout.session.completed', { ...s, id: 'cs_z', currency: 'jpy' }));
  eq((await view(w, a.sub)).balance, 25 * NANO, 'underpaid, unlisted and foreign currency refused');
  const bad = await run(w, () => req(w, '/webhooks/stripe', JSON.stringify({ type: 'checkout.session.completed', data: { object: { ...s, id: 'cs_f' } } }), { 'stripe-signature': 't=1,v1=00' }));
  eq([bad.status, (await view(w, a.sub)).balance], [400, 25 * NANO], 'unsigned webhook');
});
await test('a refund takes its credit back once; a dispute also stops the account', async () => {
  const w = world(), a = await account(w, 'sub_ref', 0);
  await run(w, () => hook(w, 'checkout.session.completed', paidSession(a.sub, 25)));
  w.pis.pi_1 = { id: 'pi_1', amount: 2643, customer: 'cus_sub_ref', metadata: { ai_sub: a.sub } };
  for (let i = 0; i < 2; i++) await run(w, () => hook(w, 'charge.refunded', { payment_intent: 'pi_1', amount_refunded: 1000 }));
  eq((await view(w, a.sub)).balance, 15 * NANO, 'partial refund once');
  for (let i = 0; i < 2; i++) await run(w, () => hook(w, 'charge.dispute.created', { payment_intent: 'pi_1', amount: 2643 }));
  const v = await view(w, a.sub);
  eq([v.balance, v.status], [0, 'frozen'], 'disputed');
  eq((await run(w, () => call(w, a))).status, 403, 'calls stopped');
  await run(w, () => hook(w, 'customer.subscription.deleted', { id: a.sub, metadata: { slug: 'srv-ref', erase: '1' } }));
  eq(w.refunds, [], 'a disputed account gets no refund');
});
await test('spent then disputed leaves a debt, and a new top-up cannot restart a frozen account', async () => {
  const w = world(), a = await account(w, 'sub_debt', 0);
  await run(w, () => hook(w, 'checkout.session.completed', paidSession(a.sub, 10)));
  w.usage = { input_tokens: 10, output_tokens: 30000, input_tokens_details: {} };
  await run(w, async () => (await call(w, a, { model: 'gpt-6.3-astra' })).text());
  w.pis.pi_1 = { id: 'pi_1', amount: 1075, metadata: { ai_sub: a.sub } };
  await run(w, () => hook(w, 'radar.early_fraud_warning.created', { payment_intent: 'pi_1' }));
  const v = await view(w, a.sub);
  eq([v.balance < 0, v.status], [true, 'frozen'], 'debt');
  eq((await ledger(w.env, a.sub, 'topupok', { amount: NANO })).ok, false, 'no new top-up');
});
await test('ending the server refunds what was not used, once, newest payment first; failed refunds are retried', async () => {
  const w = world(), a = await account(w, 'sub_end', 0);
  await run(w, () => hook(w, 'checkout.session.completed', paidSession(a.sub, 25, 'cs_1', 'pi_1')));
  await new Promise(r => setTimeout(r, 5));
  await run(w, () => hook(w, 'checkout.session.completed', paidSession(a.sub, 10, 'cs_2', 'pi_2')));
  w.usage = { input_tokens: 0, output_tokens: 30000, input_tokens_details: {} };
  await run(w, async () => (await call(w, a, { model: 'gpt-6.3-astra' })).text());      // $1.20
  w.fail.refund = 1;
  const gone = { id: a.sub, metadata: { slug: 'srv-end', erase: '1' } };
  eq((await run(w, () => hook(w, 'customer.subscription.deleted', gone))).status, 500, 'Stripe is asked to redeliver');
  for (let i = 0; i < 2; i++) eq((await run(w, () => hook(w, 'customer.subscription.deleted', gone))).status, 200, 'redelivery');
  eq(w.refunds.map(r => [r.pay, r.cents]), [['pi_2', 1000], ['pi_1', 2380]], 'refunds');
  w.pis.pi_2 = { id: 'pi_2', metadata: { ai_sub: a.sub } };
  await run(w, () => hook(w, 'charge.refunded', { payment_intent: 'pi_2', amount_refunded: 1000 }));       // our own refund, reported back
  eq((await view(w, a.sub)).purchased < CENT, true, 'nothing left, nothing double counted');
  eq((await run(w, () => call(w, a))).status, 403, 'token is dead');
  eq(w.mail.filter(m => /unused AI credit is refunded: \$/.test(m)).length >= 1, true, 'customer told');
  await run(w, () => hook(w, 'checkout.session.completed', paidSession(a.sub, 50, 'cs_late', 'pi_late')));
  eq(w.refunds.at(-1), { key: 'late:pi_late', pay: 'pi_late', cents: 'all' }, 'paid after closing goes straight back');
});
await test('included allowance is spent first, never refunded, and renews', async () => {
  const w = world(), a = await account(w, 'sub_inc', 10, { kind: 'concierge', allowance: 5 * NANO });
  w.usage = { input_tokens: 0, output_tokens: 30000, input_tokens_details: {} };
  await run(w, async () => (await call(w, a, { model: 'gpt-6.3-astra' })).text());
  const v = await view(w, a.sub);
  eq([v.included, v.purchased], [3.8 * NANO, 10 * NANO], 'allowance first');
  eq((await ledger(w.env, a.sub, 'close')).refunds, [{ pay: 'pi_seed_sub_inc', cents: 1000 }], 'only the purchase comes back');
});
await test('the credits page needs its own link, and a top-up opens a card-only, 3-D Secure checkout', async () => {
  const w = world(), a = await account(w, 'sub_page', 0);
  const { url } = await (await run(w, () => req(w, '/ai/portal', {}, a.auth))).json();
  const t = new URL(url).searchParams.get('t');
  const v = await (await run(w, () => req(w, '/api/credits', { t }))).json();
  eq([v.server, v.balance, v.topups[0]], ['srv-page.amux.io', 0, { amount: 10, fee: 0.75 }], 'view');
  eq((await run(w, () => req(w, '/api/credits', { t: t.slice(0, -2) + 'xx' }))).status, 401, 'tampered link');
  const del = await run(w, () => req(w, '/api/delete/confirm', { t, slug: 'srv-page' }));
  eq([del.status, /link has expired/.test((await del.json()).error)], [400, true], 'a credits link cannot delete');
  eq((await run(w, () => req(w, '/api/credits/topup', { t, amount: 7 }))).status, 400, 'unlisted amount');
  eq((await run(w, () => req(w, '/api/credits/topup', { t, amount: 250 }))).status, 403, 'over a new account\'s limit');
  const r = await run(w, () => req(w, '/api/credits/topup', { t, amount: 25 })), f = w.sessions[0].params;
  eq([r.status, f.get('mode'), f.get('payment_method_types[0]'), f.get('payment_method_options[card][request_three_d_secure]'), f.get('line_items[0][price_data][unit_amount]'), f.get('line_items[1][price_data][unit_amount]')],
     [200, 'payment', 'card', 'any', '2500', String(topupFee(25))], 'checkout');
  w.subs[a.sub].status = 'past_due';
  eq((await run(w, () => req(w, '/api/credits/topup', { t, amount: 25 }))).status, 409, 'monthly plan must be paid');
});
await test('a signup gets its own token and an empty balance; a free order gets no server', async () => {
  const w = world(), sub = 'sub_sign';
  const metadata = { slug: 'signer', plan: 'team', pw_hash: 'scrypt$x$y', email: 'a@x.co' };
  w.subs[sub] = { id: sub, status: 'active', created: 1, customer: 'cus', metadata: { ...metadata } };
  const o = { id: 'cs_s', mode: 'subscription', subscription: sub, metadata, customer_details: { email: 'a@x.co' } };
  await run(w, () => hook(w, 'checkout.session.completed', { ...o, payment_status: 'no_payment_required' }));
  eq(w.servers.length, 0, 'no payment, no server');
  eq((await run(w, () => hook(w, 'checkout.session.completed', { ...o, payment_status: 'paid' }))).status, 200, 'paid');
  eq([w.servers.length, w.servers[0].user_data.includes(await aiToken(w.env, sub)), w.servers[0].user_data.includes('sk-house')], [1, true, false], 'its token, never our key');
  eq((await view(w, sub)).balance, 0, 'starts empty');
});
await test('an unpaid month: told on day one, ended after a week, left alone when the operator says so', async () => {
  const w = world(), a = await account(w, 'sub_late', 0), b = await account(w, 'sub_deal', 0);
  w.subs[a.sub].status = w.subs[b.sub].status = 'past_due'; w.subs[b.sub].metadata.overdue_ok = '1';
  const Real = Date; let at = Real.UTC(2026, 11, 20, 5, 30, 5);
  globalThis.Date = class extends Real { constructor(...x) { super(...(x.length ? x : [at])); } static now() { return at; } };
  const cron = () => run(w, async () => { const ps = []; await worker.scheduled({}, w.env, { waitUntil: p => ps.push(p) }); await Promise.all(ps); });
  try {
    await cron(); await cron();
    eq([w.mail.filter(m => /did not go through/.test(m)).length, w.subs[a.sub].status], [1, 'past_due'], 'one email');
    at += 8 * 86400e3; await cron();
  } finally { globalThis.Date = Real; }
  eq([w.subs[a.sub].status, w.subs[b.sub].status], ['canceled', 'past_due'], 'ended');
});
const O = { origin: 'https://w.test', 'content-type': 'application/json' };
async function operator(w, email = 'op@x.co') {
  await run(w, () => req(w, '/api/admin/login', { email }, O));
  const m = w.mail.filter(x => /admin link/.test(x)).at(-1); if (!m) return null;
  const t = m.match(/#t=([\w.-]+)/)[1], r = await run(w, () => req(w, '/api/admin/session', { t }, O));
  return { t, status: r.status, set: r.headers.get('set-cookie') || '', headers: { ...O, cookie: (r.headers.get('set-cookie') || '').split(';')[0] } };
}
const PW = 'scrypt$' + 'A'.repeat(24) + '$' + 'B'.repeat(44);
await test('the admin page: only a listed address, a link that works once, and no change without the cookie and origin', async () => {
  const w = world({ ADMIN_EMAILS: 'op@x.co' });
  eq((await operator(w, 'stranger@x.co')), null, 'stranger gets no mail');
  const a = await operator(w);
  eq([a.status, /HttpOnly; Secure; SameSite=Strict/.test(a.set), a.set.startsWith('__Host-')], [200, true, true], 'cookie');
  eq((await run(w, () => req(w, '/api/admin/session', { t: a.t }, O))).status, 401, 'link used twice');
  eq((await run(w, () => req(w, '/api/admin/customers', undefined, { cookie: '__Host-amux_admin=' + a.t }))).status, 401, 'a link is not a session');
  const acc = await account(w, 'sub_cust', 0), { url } = await (await run(w, () => req(w, '/ai/portal', {}, acc.auth))).json();
  eq((await run(w, () => req(w, '/api/admin/customers', undefined, { cookie: '__Host-amux_admin=' + new URL(url).searchParams.get('t') }))).status, 401, 'nor is a customer link');
  const b = { name: 'acme', email: 'c@acme.co', plan: 'team', allowance: 100, pw_hash: PW };
  eq([(await run(w, () => req(w, '/api/admin/concierge', b, O))).status, (await run(w, () => req(w, '/api/admin/concierge', b, { ...a.headers, origin: 'https://evil.co' }))).status], [401, 403], 'no cookie, other origin');
  w.env.ADMIN_EMAILS = 'new@x.co';
  eq((await run(w, () => req(w, '/api/admin/customers', undefined, a.headers))).status, 401, 'a removed admin is out at once');
  eq(w.servers.length, 0, 'nothing created');
});
await test('concierge: created without Stripe, AI stops at the allowance, deleted from the page', async () => {
  const w = world({ ADMIN_EMAILS: 'op@x.co' }), a = await operator(w);
  for (const bad of [{ allowance: -1 }, { allowance: 99999 }, { plan: 'x' }, { email: "a'; rm@x" }, { name: 'admin' }, { pw_hash: 'plain' }])
    eq((await run(w, () => req(w, '/api/admin/concierge', { name: 'acme', email: 'c@acme.co', plan: 'team', allowance: 1, pw_hash: PW, ...bad }, a.headers))).status, 400, JSON.stringify(bad));
  const r = await (await run(w, () => req(w, '/api/admin/concierge', { name: 'acme', email: 'c@acme.co', plan: 'team', allowance: 1, pw_hash: PW }, a.headers))).json();
  const s = w.servers[0], tok = s.user_data.match(/AMUX_AI_TOKEN='([^']+)'/)[1], c = { auth: { authorization: 'Bearer ' + tok } };
  eq([r.url, s.labels['amux-sub'] === r.sub, s.labels['amux-concierge']], ['https://acme.amux.io', true, '1'], 'server');
  eq(w.mail.some(m => /^To: c@acme.co/m.test(m)), false, 'the customer is never emailed');
  w.usage = { input_tokens: 10, output_tokens: 20000, input_tokens_details: {} };
  await run(w, async () => { for (let i = 0; i < 3; i++) await (await call(w, c, { model: 'gpt-6.3-astra' })).text(); });
  const last = await run(w, () => call(w, c, { model: 'gpt-6.3-astra' }));
  eq([last.status, /renews on the 1st/.test(await last.text())], [402, true], 'stops at the allowance');
  eq(w.mail.some(m => /^To: c@acme.co/m.test(m)), false, 'still not emailed');
  await run(w, () => req(w, '/api/admin/credits', { sub: r.sub, allowance: 3 }, a.headers));
  eq((await run(w, async () => { const x = await call(w, c, { model: 'gpt-6.3-astra' }); await x.text(); return x; })).status, 200, 'raised');
  const list = await (await run(w, () => req(w, '/api/admin/customers', undefined, a.headers))).json();
  eq([list.customers[0].name, list.customers[0].concierge, list.customers[0].credits.allowance], ['acme', true, 3 * NANO], 'listed');
  eq((await run(w, () => req(w, '/api/admin/delete', { sub: r.sub, name: 'wrong', keep_snapshot: false }, a.headers))).status, 400, 'name must match');
  eq((await run(w, () => req(w, '/api/admin/delete', { sub: 'sub_real', name: 'x' }, a.headers))).status, 400, 'never a self-service customer');
  eq((await run(w, () => req(w, '/api/admin/delete', { sub: r.sub, name: 'acme', keep_snapshot: false }, a.headers))).status, 200, 'deleted');
  eq([w.servers.length, (await run(w, () => call(w, c))).status], [0, 403], 'server gone, token dead');
});
await test('every price is a whole number of nano-dollars and output is never cheaper than input', async () => {
  for (const [m, p] of Object.entries(PRICES)) eq([p.length, p.every(Number.isInteger), p[3] >= p[0]], [4, true, true], m);
});

process.exitCode = failures;
console.log(failures ? `${failures} FAILED` : 'all passed');
