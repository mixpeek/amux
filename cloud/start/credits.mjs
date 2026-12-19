// Prepaid AI credits for amux Cloud (owner, 2026-12-18): a customer pays for the server monthly and
// buys AI credits up front; calls are charged at the provider's price, with no markup.
//
// Three pieces:
//   Ledger   a Durable Object per subscription. It is single threaded and transactional, so a balance
//            can never be spent twice. One more instance, "house", counts every customer's spend
//            together and is the daily ceiling on our own provider bill.
//   proxy    POST /ai/v1/responses. Holds the most a call could cost BEFORE sending it, forwards it
//            with our key, reads the usage the provider reports, charges that, and lets the rest go.
//   top-ups  Stripe Checkout. Credit exists only after Stripe says the payment succeeded.
//
// Our provider key lives in this Worker's secrets and never reaches a customer's server: agents there
// can run any command, so anything on it is the customer's to read. A server holds only its own token,
// which can spend nothing but its own prepaid balance.
//
// Credits run OpenAI models (Codex workers) only. Anthropic's terms for hosted Claude Code say the host
// may not "pay for, resell, or intermediate Claude usage" for its users, so Claude workers use the
// customer's own sign-in or key (code.claude.com/docs/en/legal-and-compliance, read 2026-12-18).
//
// Money is in integer nano-dollars (1e-9 USD): every price below is a whole number of them per token.

export const NANO = 1e9;
export const CENT = 1e7;
const DAY = 86400e3;

// OpenAI Standard prices, nano-dollars per token (= USD per million * 1000), read 2026-12-18 from
// developers.openai.com/api/docs/pricing: [input, cached input, 30-minute cache write, output]. Over
// LONG_INPUT input tokens, the whole request costs 2x input and 1.5x output.
export const PRICES = {
  'gpt-6.3-astra': [8000, 400, 10000, 40000],
  'gpt-6.2-astra': [8000, 400, 10000, 40000],
  'gpt-6.2-sol': [2000, 100, 2500, 10000],
  'gpt-6.1-sol': [2000, 100, 2500, 10000],
  'gpt-6.1-terra': [1000, 50, 1250, 5000],
  'gpt-6-luna': [100, 10, 125, 500],
};
const LONG_INPUT = 272000;
const SEARCH_NANO = 10e6;              // $10 per 1,000 web searches
const MAX_OUTPUT = 32000, MIN_OUTPUT = 4000;
const MAX_BODY = 12e6;                 // bytes
const IMAGE_TOKENS = 10000;            // held per image; what is charged is what the provider counts
const STALE_HOLD = 20 * 60e3;

export const TOPUPS = [10, 25, 50, 100, 250];          // USD of credit
// Card processing on a top-up, shown as its own line. Credits carry no markup, so without it every
// top-up would lose money to Stripe.
export const topupFee = usd => Math.ceil(usd * 100 * 0.045 + 30);    // cents
// What an account may do before it has a payment history. Chargebacks arrive weeks after the spend,
// so a new account's exposure is capped however good its card looks.
const NEW_DAYS = 30;
const LIMITS = { new: { topup7d: 100 * NANO, day: 50 * NANO }, known: { topup7d: 1000 * NANO, day: 500 * NANO } };
const MAX_OPEN_CALLS = 24, MAX_PER_MINUTE = 240;

const log = (event, fields = {}) => console.log(JSON.stringify({ event, ...fields }));
const json = (body, status = 200, extra = {}) => new Response(JSON.stringify(body), {
  status, headers: { 'content-type': 'application/json', 'cache-control': 'no-store', ...extra } });
const hex = b => [...new Uint8Array(b)].map(x => x.toString(16).padStart(2, '0')).join('');
const enc = s => new TextEncoder().encode(s);
export const usd = nano => {
  const c = nano / NANO;
  return (c < 0 ? '-$' : '$') + Math.abs(c).toFixed(2);
};

// ------------------------------------------------------------------ the ledger
// Balances: `included` is an allowance we give (concierge), renewed each month and never refunded;
// `purchased` is the customer's own money. Included is spent first. `purchased` can go slightly below
// zero when a call costs more than its hold; nothing more runs until a top-up covers it.
export class Ledger {
  constructor(ctx) {
    this.ctx = ctx; this.sql = ctx.storage.sql; this.minute = [0, 0];
    this.sql.exec(`CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY, v TEXT NOT NULL)`);
    this.sql.exec(`CREATE TABLE IF NOT EXISTS entries (id TEXT PRIMARY KEY, ts INTEGER, kind TEXT, amount INTEGER, pay TEXT, note TEXT)`);
    this.sql.exec(`CREATE TABLE IF NOT EXISTS holds (id TEXT PRIMARY KEY, ts INTEGER, amount INTEGER, worker TEXT, model TEXT, floor INTEGER)`);
    this.sql.exec(`CREATE TABLE IF NOT EXISTS calls (id TEXT PRIMARY KEY, ts INTEGER, day TEXT, worker TEXT, model TEXT, tin INTEGER, tcached INTEGER,
      twrite INTEGER, tout INTEGER, searches INTEGER, cost INTEGER, how TEXT)`);
    this.sql.exec(`CREATE INDEX IF NOT EXISTS calls_day ON calls(day)`);
    this.sql.exec(`CREATE TABLE IF NOT EXISTS refunds (pay TEXT PRIMARY KEY, cents INTEGER, done INTEGER DEFAULT 0)`);
  }
  one(q, ...a) { return [...this.sql.exec(q, ...a)][0]; }
  all(q, ...a) { return [...this.sql.exec(q, ...a)]; }
  get acct() { const r = this.one(`SELECT v FROM kv WHERE k='acct'`); return r ? JSON.parse(r.v) : null; }
  set acct(a) { this.sql.exec(`INSERT INTO kv(k,v) VALUES('acct',?) ON CONFLICT(k) DO UPDATE SET v=excluded.v`, JSON.stringify(a)); }
  get held() { return this.one(`SELECT COALESCE(SUM(amount),0) n FROM holds`).n; }
  spentOn(day) { return this.one(`SELECT COALESCE(SUM(cost),0) n FROM calls WHERE day=?`, day).n; }

  async fetch(req) {
    const op = new URL(req.url).pathname.slice(1), b = await req.json().catch(() => ({}));
    if (!/^(open|reserve|settle|grant|claw|topupok|close|refunded|set|view|once)$/.test(op)) return json({ error: 'no such op' }, 404);
    // Each op is synchronous, and the transaction makes it all or nothing if it throws part way.
    return json(this.ctx.storage.transactionSync(() => this[op](b)));
  }
  open({ sub, slug, email, kind = 'self', allowance = 0, day_cap = 0 }) {
    const a = this.acct;
    if (a) return { ok: true, existed: true, status: a.status };
    this.acct = { sub, slug, email, kind, status: 'open', created: Date.now(), purchased: 0, included: allowance, allowance, month: month(), day_cap, warned: 0 };
    return { ok: true, existed: false, status: 'open' };
  }
  limits(a) {
    const first = this.one(`SELECT MIN(ts) t FROM entries WHERE kind='topup'`).t;
    return a.kind === 'self' && !(first && Date.now() - first > NEW_DAYS * DAY) ? LIMITS.new : LIMITS.known;
  }
  // A call whose end was never seen (this Worker was replaced mid-call) is charged its input, which
  // the provider billed whatever happened next. If its end is seen after all, settle charges the rest.
  sweep() {
    for (const h of this.all(`SELECT * FROM holds WHERE ts < ?`, Date.now() - STALE_HOLD))
      this.settle({ id: h.id, cost: h.floor, model: h.model, worker: h.worker, how: 'lost' });
  }
  renew(a) {
    if (a.allowance && a.month !== month()) { a.included = a.allowance; a.month = month(); a.warned = 0; this.acct = a; }
    return a;
  }
  // Hold `full`, or as much of it as the balance allows down to `min`. Nothing is sent without one.
  reserve({ id, full, min, floor, worker, model }) {
    this.sweep();
    let a = this.acct;
    if (!a) return { ok: false, why: 'unknown' };
    if (a.status !== 'open') return { ok: false, why: a.status };
    a = this.renew(a);
    const now = Math.floor(Date.now() / 60e3);
    if (this.minute[0] !== now) this.minute = [now, 0];
    // Limits on one customer. The house ledger holds every customer's calls, so on it they would let
    // one customer's open calls stop everyone's.
    if (a.kind !== 'house') {
      if (++this.minute[1] > MAX_PER_MINUTE) return { ok: false, why: 'rate' };
      if (this.one(`SELECT COUNT(*) n FROM holds`).n >= MAX_OPEN_CALLS) return { ok: false, why: 'rate' };
    }
    const held = this.held, cap = a.day_cap || this.limits(a).day;
    const dayLeft = cap - this.spentOn(today()) - held;
    if (dayLeft < min) return { ok: false, why: 'day_cap', cap };
    const left = a.kind === 'house' ? Infinity : a.purchased + a.included - held;
    if (left < min) {
      // Enough money, but other calls hold it: worth a short wait. Otherwise it is simply spent.
      if (left + held >= min) return { ok: false, why: 'held' };
      const tell = !a.out; if (tell) { a.out = Date.now(); this.acct = a; }
      return { ok: false, why: 'empty', tell, kind: a.kind, email: a.email, slug: a.slug };
    }
    const amount = Math.min(full, left, dayLeft);
    this.sql.exec(`INSERT INTO holds(id,ts,amount,worker,model,floor) VALUES(?,?,?,?,?,?)`, id, Date.now(), amount, worker || '', model || '', floor || 0);
    return { ok: true, amount };
  }
  settle({ id, cost, worker, model, tin = 0, tcached = 0, twrite = 0, tout = 0, searches = 0, how = 'usage' }) {
    const h = this.one(`SELECT * FROM holds WHERE id=?`, id);
    // Swept as lost, and now its end is here: charge what the sweep did not.
    const lost = h ? null : this.one(`SELECT * FROM calls WHERE id=? AND how='lost'`, id);
    if (!h && !lost) return { ok: false, why: 'no such call' };  // settled already, or never held
    if (lost) {
      cost = Math.max(cost, lost.cost);
      this.sql.exec(`UPDATE calls SET tin=?,tcached=?,twrite=?,tout=?,searches=?,cost=?,how=? WHERE id=?`, tin, tcached, twrite, tout, searches, cost, how, id);
      return this.charge(cost - lost.cost);
    }
    this.sql.exec(`DELETE FROM holds WHERE id=?`, id);
    if (how === 'refused') return { ok: true, cost: 0 };         // the provider never ran it
    this.sql.exec(`INSERT INTO calls(id,ts,day,worker,model,tin,tcached,twrite,tout,searches,cost,how) VALUES(?,?,?,?,?,?,?,?,?,?,?,?)`,
      id, Date.now(), today(), h.worker, h.model, tin, tcached, twrite, tout, searches, cost, how);
    return this.charge(cost);
  }
  charge(cost) {
    const a = this.renew(this.acct);
    if (a.kind === 'house') return { ok: true, cost, day: this.spentOn(today()), cap: a.day_cap };
    const inc = Math.min(a.included, cost);
    a.included -= inc; a.purchased -= cost - inc;
    const left = a.purchased + a.included;
    const low = !a.warned && left < 2 * NANO;
    if (low) a.warned = Date.now();
    this.acct = a;
    return { ok: true, cost, left, low, kind: a.kind, email: a.email, slug: a.slug };
  }
  topupok({ amount }) {
    const a = this.acct;
    if (!a) return { ok: false, why: 'unknown' };
    if (a.status !== 'open') return { ok: false, why: a.status };
    const cap = this.limits(a).topup7d;
    const used = this.one(`SELECT COALESCE(SUM(amount),0) n FROM entries WHERE kind='topup' AND ts>?`, Date.now() - 7 * DAY).n;
    if (used + amount > cap) return { ok: false, why: 'topup_cap', cap, used };
    return { ok: true };
  }
  // `id` is Stripe's id for the payment, so a webhook delivered twice grants once.
  grant({ id, amount, pay = '', kind = 'topup', note = '' }) {
    const a = this.acct;
    if (!a) return { ok: false, why: 'unknown' };
    if (!(amount > 0) || !Number.isSafeInteger(amount)) return { ok: false, why: 'bad amount' };
    if (this.one(`SELECT id FROM entries WHERE id=?`, id)) return { ok: true, existed: true, status: a.status };
    this.sql.exec(`INSERT INTO entries(id,ts,kind,amount,pay,note) VALUES(?,?,?,?,?,?)`, id, Date.now(), kind, amount, pay, note);
    a.purchased += amount; a.warned = 0; a.out = 0;
    this.acct = a;
    return { ok: true, existed: false, status: a.status, left: a.purchased + a.included };
  }
  // Money that went back to the card: take its credit back. `total` is everything returned on this
  // payment so far, so the same news twice, or our own refund reported back to us, changes nothing.
  claw({ pay, total, freeze = '' }) {
    const a = this.acct;
    if (!a) return { ok: false, why: 'unknown' };
    const got = this.one(`SELECT COALESCE(SUM(amount),0) n FROM entries WHERE pay=? AND amount>0`, pay).n;
    const back = -this.one(`SELECT COALESCE(SUM(amount),0) n FROM entries WHERE pay=? AND amount<0`, pay).n;
    const take = Math.max(0, Math.min(got, total) - back);
    if (take) {
      this.sql.exec(`INSERT INTO entries(id,ts,kind,amount,pay,note) VALUES(?,?,?,?,?,?)`, `${pay}:back:${back + take}`, Date.now(),
        freeze ? 'dispute' : 'refund', -take, pay, '');
      a.purchased -= take;
    }
    if (freeze && a.status !== 'frozen') { a.status = 'frozen'; a.why = freeze; }
    this.acct = a;
    return { ok: true, took: take, status: a.status, left: a.purchased + a.included };
  }
  // The server is gone: stop spending, and say what is owed back, newest payment first. Asking again
  // gives the same answer minus what has been paid, so a refund that failed is retried, never doubled.
  close() {
    const a = this.acct;
    if (!a) return { ok: true, refunds: [], none: true };
    if (a.status === 'open') {
      let owed = Math.floor(Math.max(0, a.purchased - this.held) / CENT);
      a.status = 'closed'; a.closed = Date.now(); this.acct = a;
      for (const p of this.all(`SELECT pay, SUM(amount) n, MAX(ts) t FROM entries WHERE pay<>'' GROUP BY pay ORDER BY t DESC`)) {
        const cents = Math.min(owed, Math.floor(p.n / CENT));
        if (cents > 0) { this.sql.exec(`INSERT INTO refunds(pay,cents) VALUES(?,?)`, p.pay, cents); owed -= cents; }
      }
    }
    return { ok: true, status: a.status, refunds: this.all(`SELECT pay, cents FROM refunds WHERE done=0`), email: a.email, slug: a.slug };
  }
  refunded({ pay }) {
    const r = this.one(`SELECT * FROM refunds WHERE pay=?`, pay);
    if (!r || r.done) return { ok: true };
    this.sql.exec(`UPDATE refunds SET done=1 WHERE pay=?`, pay);
    const back = -this.one(`SELECT COALESCE(SUM(amount),0) n FROM entries WHERE pay=? AND amount<0`, pay).n;
    return this.claw({ pay, total: back + r.cents * CENT });
  }
  // True the second time an id is seen: one-time links.
  once({ id }) {
    const k = 'once:' + id;
    if (this.one(`SELECT k FROM kv WHERE k=?`, k)) return { used: true };
    this.sql.exec(`INSERT INTO kv(k,v) VALUES(?,'1')`, k);
    return { used: false };
  }
  set({ status, allowance, day_cap }) {          // operator only
    const a = this.acct;
    if (!a) return { ok: false, why: 'unknown' };
    if (status && /^(open|frozen)$/.test(status) && a.status !== 'closed') a.status = status;
    if (Number.isSafeInteger(allowance) && allowance >= 0) { a.included = Math.max(0, a.included + allowance - a.allowance); a.allowance = allowance; a.warned = 0; a.out = 0; }
    if (Number.isSafeInteger(day_cap) && day_cap >= 0) a.day_cap = day_cap;
    this.acct = a;
    return { ok: true, acct: a };
  }
  view({ days = 30 } = {}) {
    this.sweep();
    let a = this.acct;
    if (!a) return { ok: false, why: 'unknown' };
    a = this.renew(a);
    const since = new Date(Date.now() - days * DAY).toISOString().slice(0, 10);
    const sum = by => this.all(`SELECT ${by} AS name, COUNT(*) calls, SUM(cost) cost, SUM(tin) tin, SUM(tout) tout FROM calls WHERE day>=? GROUP BY ${by} ORDER BY cost DESC LIMIT 50`, since);
    return { ok: true, measured: true, sub: a.sub, slug: a.slug, email: a.email, kind: a.kind, status: a.status, balance: a.purchased + a.included,
      purchased: a.purchased, included: a.included, allowance: a.allowance, held: this.held, spent_today: this.spentOn(today()), day_cap: a.day_cap || this.limits(a).day,
      n_considered: this.one(`SELECT COUNT(*) n FROM calls`).n, spent_total: this.one(`SELECT COALESCE(SUM(cost),0) n FROM calls`).n, days,
      by_worker: sum('worker'), by_model: sum('model'),
      entries: this.all(`SELECT ts, kind, amount FROM entries ORDER BY ts DESC LIMIT 50`), refunds: this.all(`SELECT cents, done FROM refunds`) };
  }
}
const today = () => new Date().toISOString().slice(0, 10);
const month = () => new Date().toISOString().slice(0, 7);

export async function ledger(env, key, op, body = {}) {
  const r = await env.LEDGER.get(env.LEDGER.idFromName(`${env.MODE}:${key}`)).fetch('https://ledger/' + op, { method: 'POST', body: JSON.stringify(body) });
  const d = await r.json();
  if (!r.ok) throw new Error(`ledger ${op}: ${d.error || r.status}`);
  return d;
}

// ------------------------------------------------------------------ a server's token
// amxk_<subscription>_<mac>. Derived, so nothing is stored that could leak, and bound to the
// subscription: a name bought again by someone else gets a different token.
async function mac(env, text) {
  const k = await crypto.subtle.importKey('raw', enc(env.AI_TOKEN_SECRET), { name: 'HMAC', hash: 'SHA-256' }, false, ['sign']);
  return hex(await crypto.subtle.sign('HMAC', k, enc(text)));
}
export async function aiToken(env, sub) {
  return env.AI_TOKEN_SECRET && env.LEDGER ? `amxk_${sub}_${(await mac(env, `${env.MODE}|${sub}`)).slice(0, 48)}` : '';
}
async function tokenSub(env, req) {
  const m = (req.headers.get('authorization') || '').match(/^Bearer amxk_([A-Za-z0-9_-]{4,80})_([0-9a-f]{48})$/);
  if (!m || !env.AI_TOKEN_SECRET) return '';
  const want = (await mac(env, `${env.MODE}|${m[1]}`)).slice(0, 48);
  return [...want].reduce((a, c, i) => a | (c.charCodeAt(0) ^ m[2].charCodeAt(i)), 0) === 0 ? m[1] : '';
}

// ------------------------------------------------------------------ cleaning a request
// Only fields we can price, and nothing that names an object stored in our provider account: files,
// saved responses, containers and prompts there belong to everyone's calls, so one customer could read
// another's. Tools the provider runs for a separate fee are dropped, except web search, which is priced.
const FIELDS = ['model', 'input', 'instructions', 'tools', 'tool_choice', 'parallel_tool_calls', 'include', 'text', 'stream', 'temperature',
                'top_p', 'truncation', 'max_output_tokens'];
const HOSTED = /^(file_search|code_interpreter|image_generation|mcp|computer.*|web_search_preview.*|video.*)$/;
const STORED_KEYS = new Set(['file_id', 'file_ids', 'container', 'container_id', 'vector_store_ids', 'previous_response_id', 'conversation', 'connector_id', 'skill_id']);
const dropTools = tools => tools.filter(t => t && typeof t === 'object' && !HOSTED.test(t.type || '') && !(t.type === 'shell' && t.environment?.type !== 'local'))
  .map(t => Array.isArray(t.tools) ? { ...t, tools: dropTools(t.tools) } : t);
function stored(v, depth = 0) {
  if (!v || typeof v !== 'object') return '';
  if (depth > 40) return 'nesting';
  if (Array.isArray(v)) { for (const x of v) { const s = stored(x, depth + 1); if (s) return s; } return ''; }
  if (v.type === 'item_reference' || v.type === 'input_file' || v.type === 'input_video' || v.type === 'input_audio') return v.type;
  for (const k of Object.keys(v)) {
    if (STORED_KEYS.has(k) && v[k] !== null) return k;
    const s = stored(v[k], depth + 1); if (s) return s;
  }
  return '';
}
export function cleanRequest(b) {
  if (!b || typeof b !== 'object' || Array.isArray(b)) return { error: 'Send a JSON object.' };
  const model = String(b.model || '');
  if (!Object.hasOwn(PRICES, model)) return { error: `amux credits do not cover the model "${model.slice(0, 60)}". Use one of: ${Object.keys(PRICES).join(', ')}.` };
  const body = {};
  for (const k of FIELDS) if (b[k] !== undefined) body[k] = b[k];
  if (Array.isArray(body.input)) body.input = body.input.map(i => Array.isArray(i?.tools) ? { ...i, tools: dropTools(i.tools) } : i);
  if (body.tools !== undefined) body.tools = Array.isArray(body.tools) ? dropTools(body.tools) : [];
  const bad = stored(body.input);
  if (bad) return { error: `"${bad}" is not available with amux credits. Send the content itself.` };
  if (b.reasoning && typeof b.reasoning === 'object') {
    body.reasoning = {};
    for (const k of ['effort', 'summary', 'context']) if (b.reasoning[k] !== undefined) body.reasoning[k] = b.reasoning[k];
  }
  body.store = false;
  const asked = Number(body.max_output_tokens);
  body.max_output_tokens = Math.min(MAX_OUTPUT, asked > 0 ? Math.floor(asked) : MAX_OUTPUT);
  return { body, model };
}
// An upper estimate of a cleaned request's input tokens. Ordinary text is about 4 bytes a token, so half
// the bytes leaves room; punctuation can be a token each, and anything outside ASCII a token a byte.
// An image counts a flat amount, but only where the provider reads one: a content part of a message or
// of a tool's output. The same text anywhere else is text, and is billed as text.
const DATA_IMAGE = /^data:image\/[a-z0-9.+-]+;base64,[A-Za-z0-9+/=]*$/i;
export function inputEstimate(body) {
  let images = 0;
  const part = p => {
    if (p?.type !== 'input_image' || typeof p.image_url !== 'string') return p;
    images++;
    return DATA_IMAGE.test(p.image_url) ? { ...p, image_url: '' } : p;
  };
  const parts = v => Array.isArray(v) ? v.map(part) : v;
  const input = Array.isArray(body.input) ? body.input.map(i => i && typeof i === 'object' ? { ...i, content: parts(i.content), output: parts(i.output) } : i) : body.input;
  const t = JSON.stringify({ ...body, input });
  let wide = 0, marks = 0;
  for (let i = 0; i < t.length; i++) {
    const c = t.charCodeAt(i);
    if (c > 127) wide++;
    else if (!(c >= 97 && c <= 122) && !(c >= 65 && c <= 90) && !(c >= 48 && c <= 57) && c !== 32) marks++;
  }
  return Math.ceil((t.length - wide - marks) / 2) + marks + wide * 3 + images * IMAGE_TOKENS;
}
export function costOf(model, u) {
  const [pin, pcached, pwrite, pout] = PRICES[model];
  const d = u.input_tokens_details || {};
  const tin = u.input_tokens || 0, tout = u.output_tokens || 0;
  const tcached = Math.min(tin, d.cached_tokens || 0), twrite = Math.min(tin - tcached, d.cache_write_tokens || 0);
  const long = tin > LONG_INPUT;
  const cost = ((tin - tcached - twrite) * pin + tcached * pcached + twrite * pwrite) * (long ? 2 : 1) + tout * pout * (long ? 1.5 : 1);
  return { cost: Math.ceil(cost), tin, tcached, twrite, tout };
}

// ------------------------------------------------------------------ the proxy
const aiError = (status, code, message, extra) => json({ error: { message, type: 'amux_credits', code } }, status, extra);
const WHY = {
  unknown: [401, 'This server has no amux credits account.'],
  closed: [403, 'This amux Cloud account is closed, so its credits cannot be used.'],
  frozen: [403, 'amux credits are paused on this account because a payment was disputed or refunded. Write to hello@amux.io.'],
  rate: [429, 'Too many AI calls at once on this server. Try again in a moment.'],
  held: [429, 'The remaining credit is held by calls that are still running. Try again when they finish, or add credit in Settings.'],
  empty: [402, 'Out of amux credits. Add credit in Settings > AI credits, or connect your own ChatGPT account or API key.'],
  day_cap: [402, "This account reached its spending limit for today (it resets at 00:00 UTC). Write to hello@amux.io to raise it."],
};
async function house(env, op, body) {
  let r = await ledger(env, 'house', op, body);
  if (r.why === 'unknown') {
    await ledger(env, 'house', 'open', { sub: 'house', slug: 'house', kind: 'house', day_cap: Number(env.HOUSE_DAY_USD || 25) * NANO });
    r = await ledger(env, 'house', op, body);
  }
  return r;
}
// `notify(kind, r)` sends the customer's low and empty emails and the operator's.
export async function aiRoute(req, env, ctx, notify) {
  const url = new URL(req.url), p = url.pathname;
  const sub = await tokenSub(env, req);
  if (!sub) return aiError(401, 'bad_token', 'This is not a valid amux credits token.');
  if (p === '/ai/v1/models' && req.method === 'GET')
    return json({ object: 'list', data: Object.keys(PRICES).map(id => ({ id, object: 'model', owned_by: 'openai' })) });
  if (p === '/ai/balance' && req.method === 'GET') return json(await ledger(env, sub, 'view', { days: 30 }));
  if (p !== '/ai/v1/responses' || req.method !== 'POST') return aiError(404, 'not_available', 'Not available with amux credits.');
  if (!env.OPENAI_KEY) return aiError(503, 'unavailable', 'amux credits are not available right now.');
  if (Number(req.headers.get('content-length') || 0) > MAX_BODY) return aiError(413, 'too_large', 'This request is too large.');
  const raw = await req.text();
  if (raw.length > MAX_BODY) return aiError(413, 'too_large', 'This request is too large.');
  let parsed; try { parsed = JSON.parse(raw); } catch { return aiError(400, 'bad_json', 'Send a JSON object.'); }
  const c = cleanRequest(parsed);
  if (c.error) return aiError(400, 'not_allowed', c.error);
  const { body, model } = c;
  const who = (await mac(env, 'who|' + sub)).slice(0, 32);
  body.safety_identifier = who;                         // lets the provider act on one customer, not on all
  body.prompt_cache_key = (await mac(env, `cache|${sub}|${String(parsed.prompt_cache_key || '').slice(0, 200)}`)).slice(0, 48);
  const est = inputEstimate(body);
  if (est > LONG_INPUT * 2) return aiError(400, 'too_large', 'This conversation is too long. Start a new one or compact it.');
  // Over LONG_INPUT the provider charges more for the whole call, so a call that may be is held at that.
  const long = est > LONG_INPUT, [pin, , pwrite] = PRICES[model], rate = Math.max(pin, pwrite) * (long ? 2 : 1);
  const pout = PRICES[model][3] * (long ? 1.5 : 1);
  const searchHold = JSON.stringify(body).includes('"web_search"') ? 5 * SEARCH_NANO : 0;
  const outMin = Math.min(MIN_OUTPUT, body.max_output_tokens);
  const inHold = est * rate + searchHold;
  const id = crypto.randomUUID(), worker = (req.headers.get('x-amux-worker') || '').replace(/[^\w .-]/g, '').slice(0, 64);
  const ask = { id, full: inHold + body.max_output_tokens * pout, min: inHold + outMin * pout, floor: Math.ceil(est / 2) * pin, worker, model };
  let r;
  for (let i = 0; i < 6; i++) {
    r = await ledger(env, sub, 'reserve', ask);
    if (r.ok || r.why !== 'held') break;
    await new Promise(f => setTimeout(f, Number(env.HELD_WAIT_MS || 2500)));
  }
  if (!r.ok) {
    log('ai.refused', { sub, why: r.why, model });
    if (r.tell) ctx.waitUntil(notify('empty', r));
    if (r.why === 'empty' && r.kind === 'concierge')
      return aiError(402, r.why, "This month's included AI is used up. It renews on the 1st (UTC), or write to hello@amux.io to raise it.");
    const [status, message] = WHY[r.why] || [402, 'amux credits cannot run this call.'];
    return aiError(status, r.why, message);
  }
  // The same amount against the ceiling on our own bill, across every customer.
  const h = await house(env, 'reserve', { ...ask, full: r.amount, worker: who, min: Math.min(ask.min, r.amount) });
  if (!h.ok) {
    await ledger(env, sub, 'settle', { id, cost: 0, how: 'refused' });
    log('ai.house_cap', { why: h.why, model });
    ctx.waitUntil(notify('house', h));
    return aiError(503, 'unavailable', 'amux credits are paused for a short while. Your balance is unchanged.');
  }
  const held = Math.min(r.amount, h.amount);
  body.max_output_tokens = Math.max(outMin, Math.min(body.max_output_tokens, Math.floor((held - inHold) / pout)));
  let done = false;
  const settle = async s => {
    if (done) return; done = true;
    const r = await ledger(env, sub, 'settle', { id, ...s });
    await ledger(env, 'house', 'settle', { id, ...s });
    log('ai.call', { sub, worker, model, how: s.how || 'usage', cost_usd: (s.cost || 0) / NANO, tin: s.tin, tcached: s.tcached, tout: s.tout, held_usd: held / NANO });
    if ((s.cost || 0) > held) log('ai.over_hold', { sub, model, cost_usd: s.cost / NANO, held_usd: held / NANO });
    if (r.low) await notify('low', r).catch(() => {});
  };
  const charge = (u, searches) => {
    if (!u || !Number.isFinite(u.input_tokens)) return { cost: held, how: 'no_usage' };   // ran, and did not say what it used
    const k = costOf(model, u);
    return { ...k, cost: k.cost + searches * SEARCH_NANO, searches };
  };
  const abort = new AbortController();
  let up;
  try {
    up = await fetch('https://api.openai.com/v1/responses', { method: 'POST', signal: abort.signal, body: JSON.stringify(body), headers: {
      authorization: `Bearer ${env.OPENAI_KEY}`, 'content-type': 'application/json', accept: body.stream ? 'text/event-stream' : 'application/json',
      ...(req.headers.get('x-openai-internal-codex-responses-lite') === 'true' ? { 'x-openai-internal-codex-responses-lite': 'true' } : {}) } });
  } catch (e) {
    await settle({ cost: 0, how: 'refused' });
    log('ai.upstream_failed', { error: String(e).slice(0, 160) });
    return aiError(502, 'upstream', 'The AI provider could not be reached. Try again.');
  }
  if (!up.ok) {
    const d = await up.json().catch(() => ({}));
    await settle({ cost: 0, how: 'refused' });
    log('ai.upstream_error', { sub, model, status: up.status, code: d.error?.code, message: String(d.error?.message || '').slice(0, 200) });
    // A problem with our key or our quota is ours: tell the operator, and do not show it to a customer.
    if ([401, 403, 429].includes(up.status)) {
      if (up.status !== 429 || d.error?.code === 'insufficient_quota') ctx.waitUntil(notify('provider', { why: `${up.status} ${d.error?.code || ''}` }));
      return aiError(up.status === 429 ? 429 : 503, 'upstream', 'The AI provider is busy. Try again in a moment.');
    }
    return aiError(up.status >= 500 ? 502 : up.status, d.error?.code || 'upstream', String(d.error?.message || 'The AI provider refused this request.').slice(0, 500));
  }
  if (!body.stream) {
    const d = await up.json().catch(() => null);
    await settle(charge(d?.usage, searchCount(d?.output)));
    return d ? json(d) : aiError(502, 'upstream', 'The AI provider sent an unreadable answer.');
  }
  // Pass the stream through and read it on the way. If the caller goes away, keep reading for a while:
  // the provider charges us for the whole answer, so the customer is charged what it says.
  const reader = up.body.getReader(), dec = new TextDecoder();
  let buf = '', usage, finished = false, searches = 0, chars = 0, left = false;
  const take = chunk => {
    buf += dec.decode(chunk, { stream: true });
    let i;
    while ((i = buf.indexOf('\n')) >= 0) {
      const line = buf.slice(0, i); buf = buf.slice(i + 1);
      if (!line.startsWith('data:')) continue;
      let e; try { e = JSON.parse(line.slice(5)); } catch { continue; }
      if (typeof e.delta === 'string') chars += e.delta.length;
      if (e.type === 'response.output_item.done') searches += searchCount([e.item]);
      if (/^response\.(completed|incomplete|failed)$/.test(e.type || '')) {
        finished = true; usage = e.response?.usage; searches = Math.max(searches, searchCount(e.response?.output));
      }
    }
  };
  const end = () => settle(finished || !left ? charge(usage, searches)
    : { cost: Math.min(held, ask.floor + Math.ceil(chars / 3) * pout + searches * SEARCH_NANO), searches, how: 'left' });
  const drain = async () => {
    const stop = setTimeout(() => abort.abort(), 25e3);
    try { while (!finished) { const { done: d, value } = await reader.read(); if (d) break; take(value); } } catch { /* aborted */ }
    clearTimeout(stop); abort.abort();
    await end();
  };
  const out = new ReadableStream({
    async pull(ctl) {
      try {
        const { done: d, value } = await reader.read();
        if (d) { await end(); ctl.close(); return; }
        take(value);
        if (finished) await end();            // charged before the last bytes leave, so leaving now avoids nothing
        ctl.enqueue(value);
      } catch (e) { left = true; await end(); ctl.error(e); }
    },
    cancel() { left = true; if (!done) ctx.waitUntil(drain()); },
  });
  return new Response(out, { status: 200, headers: { 'content-type': up.headers.get('content-type') || 'text/event-stream', 'cache-control': 'no-store' } });
}
const searchCount = out => (Array.isArray(out) ? out : []).filter(i => i?.type === 'web_search_call' && (!i.action?.type || i.action.type === 'search')).length;
