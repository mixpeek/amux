// Offline test for account.mjs through the real Worker: Better Auth on an in-memory SQLite, with every
// network call answered by the fake below (an unknown one throws, so nothing can leave this machine).
// Follows one customer from an emailed code to their server's link, then signs a member in to that
// server the way amux-server does it (api/sso.rs: PKCE, a form-posted secret, ES256).
// Run: (cd cloud/start && npm ci --ignore-scripts && node test-account.mjs)
import crypto from 'node:crypto';
import { DatabaseSync } from 'node:sqlite';
import { createRemoteJWKSet, customFetch, jwtVerify } from 'jose';
const { default: worker } = await import('./worker.mjs');

const ORIGIN = 'https://cloud.w.test', AUTH = ORIGIN + '/account/auth';
let failures = 0;
const say = console.log;
const check = (name, ok, got) => { say(`${ok ? 'PASS' : 'FAIL'} ${name}${ok ? '' : ' ' + JSON.stringify(got)}`); if (!ok) failures++; };

const mail = [], logs = [];
const subs = [{ id: 'sub_1', customer: 'cus_1', status: 'active', metadata: { slug: 'acme', plan: 'solo' } },
              { id: 'sub_2', customer: 'cus_1', status: 'canceled', metadata: { slug: 'gone' } }];
console.log = (...a) => logs.push(a.join(' '));
globalThis.fetch = async (url, o = {}) => {
  const u = new URL(String(url));
  if (u.pathname === '/token') return Response.json({ access_token: 't' });
  if (u.pathname.endsWith('/messages/send')) { mail.push(Buffer.from(JSON.parse(o.body).raw, 'base64url').toString()); return Response.json({}); }
  if (u.pathname === '/v1/customers') return Response.json({ data: u.searchParams.get('email') === 'boss@acme.test' ? [{ id: 'cus_1' }] : [] });
  if (u.pathname === '/v1/subscriptions') return Response.json({ data: subs });
  throw new Error('unexpected fetch ' + u);
};
const kv = new Map();
const env = { MODE: 'live', ACCOUNTS: 'on', ACCOUNT_DB: new DatabaseSync(':memory:'), ACCOUNT_SECRET: crypto.randomBytes(32).toString('hex'),
  SELF_URL: ORIGIN, OPS_KEY: 'ops', DOOR_ENTRY_SECRET: 'entry', STRIPE_WEBHOOK_SECRET: 's', GMAIL_OAUTH: btoa('{}'), PLANS: '{"plans":[]}',
  RATE_KV: { get: async k => kv.get(k) ?? null, put: async (k, v) => { kv.set(k, v); } } };

// A browser: it keeps cookies and never follows a redirect by itself.
let ip = 0;
function browser() {
  const jar = new Map(), from = `203.0.113.${++ip}`;
  return async (path, { body, method, headers = {}, e = env } = {}) => {
    const waits = [];
    const r = await worker.fetch(new Request(new URL(path, ORIGIN), { method: method || (body === undefined ? 'GET' : 'POST'), redirect: 'manual',
      headers: { origin: ORIGIN, 'cf-connecting-ip': from, cookie: [...jar].map(c => c.join('=')).join('; '),
        ...(body === undefined || body instanceof URLSearchParams ? {} : { 'content-type': 'application/json' }), ...headers },
      body: body === undefined || body instanceof URLSearchParams ? body : JSON.stringify(body) }), e, { waitUntil: w => waits.push(w) });
    await Promise.all(waits);
    for (const c of r.headers.getSetCookie()) { const [k, ...v] = c.split(';')[0].split('='); jar.set(k, v.join('=')); }
    const text = await r.text();
    let data = null; try { data = JSON.parse(text); } catch {}
    return { status: r.status, data, text: text.slice(0, 300), to: r.headers.get('location'), headers: r.headers };
  };
}
const code = () => /code is (\d{6})/.exec(mail.at(-1) || '')?.[1];
const askCode = (b, email) => b('/account/auth/email-otp/send-verification-otp', { body: { email, type: 'sign-in' } });
async function signIn(b, email, extra = {}) {
  const sent = await askCode(b, email);
  return { sent, done: await b('/account/auth/sign-in/email-otp', { body: { email, otp: code() || '000000', ...extra } }) };
}

const off = await browser()('/account', { e: { ...env, ACCOUNTS: 'off' } });
check('turned off, the page does not exist', off.status === 302 && /concierge/.test(off.to), off);
check('migrating needs the operator key', (await browser()('/account/migrate', { body: {} })).status === 404);
const migrate = () => browser()('/account/migrate', { body: {}, headers: { 'x-ops-key': 'ops' } });
const first = await migrate();
check('the tables are created', first.data?.created?.length > 4, first);
const again = await migrate();
check('a second migration changes nothing', again.data?.created?.length === 0 && again.data?.altered?.length === 0, again);

const boss = browser();
check('nobody is signed in at first', (await boss('/account/servers')).status === 401);
const html = await boss('/account');
check('the page is served with a strict policy', html.status === 200 && /default-src 'none'/.test(html.headers.get('content-security-policy')), html.status);
const guesser = browser();
await askCode(guesser, 'boss@acme.test');
const wrong = await guesser('/account/auth/sign-in/email-otp', { body: { email: 'boss@acme.test', otp: code() === '111111' ? '222222' : '111111' } });
check('a wrong code is refused', wrong.status >= 400, wrong);
const s = await signIn(boss, 'boss@acme.test');
check('an emailed code signs in', s.done.status === 200, s);
const list = await boss('/account/servers');
check('the account lists its live server, with a link its door checks', list.data?.servers?.length === 1 && list.data.servers[0].name === 'acme'
  && list.data.servers[0].login_url.startsWith('https://acme.amux.io/_door/enter?t='), list);

const stranger = browser();
await signIn(stranger, 'other@x.test');
check('another account sees no server', (await stranger('/account/servers')).data?.servers?.length === 0);
check('and cannot connect sign-on to one', (await stranger('/account/sso', { body: { slug: 'acme' } })).status === 404);
check('nor can another site, for the owner', (await boss('/account/sso', { body: { slug: 'acme' }, headers: { origin: 'https://evil.test' } })).status === 403);
for (const p of ['oauth2/register', 'oauth2/create-client', 'admin/oauth2/create-client'])
  check(`clients cannot be made at ${p}`, (await stranger('/account/auth/' + p, { body: { redirect_uris: ['https://evil.test/cb'] } })).status === 404);

const client = (await boss('/account/sso', { body: { slug: 'acme' } })).data;
check('the owner gets a client for the server', !!client?.client_id && !!client?.client_secret && client.issuer === AUTH, client);
const disco = (await browser()('/account/auth/.well-known/openid-configuration')).data;
check('discovery names the issuer the server is given', disco?.issuer === AUTH && !!disco.jwks_uri, disco);

// A member who has never been here follows the server's sign-on link.
const CB = 'https://acme.amux.io/sso/callback';
const verifier = crypto.randomBytes(32).toString('base64url'), member = browser();
const ask = new URL(disco?.authorization_endpoint || AUTH + '/oauth2/authorize');
ask.search = new URLSearchParams({ response_type: 'code', client_id: client?.client_id, redirect_uri: CB, scope: 'openid email profile',
  state: 'st', nonce: 'no', code_challenge: crypto.createHash('sha256').update(verifier).digest('base64url'), code_challenge_method: 'S256' });
const login = await member(ask);
check('a member is sent to sign in', login.status === 302 && new URL(login.to, ORIGIN).pathname === '/account', login);
const q = new URL(login.to || ORIGIN, ORIGIN).search.slice(1);
const back = (await signIn(member, 'dev@acme.test', { oauth_query: q })).done;
const asked = new URL(back.data?.url || back.to || ORIGIN, ORIGIN);
check('is asked before the server learns who they are', asked.pathname === '/account/consent' && !asked.searchParams.get('code'), back);
const consent = asked.search.slice(1);
const no = await (async () => { const b = browser(); return b('/account/auth/oauth2/consent', { body: { accept: true, oauth_query: consent } }); })();
check('nobody else can answer for them', no.status >= 400, no);
const yes = await member('/account/auth/oauth2/consent', { body: { accept: true, oauth_query: consent } });
const cb = new URL(yes.data?.url || yes.data?.redirect_uri || yes.to || ORIGIN, ORIGIN);
check('and returns to the server with a code', cb.href.startsWith(CB + '?') && cb.searchParams.get('state') === 'st', yes);
const exchange = () => browser()(disco.token_endpoint, { body: new URLSearchParams({ grant_type: 'authorization_code', code: cb.searchParams.get('code') || '',
  redirect_uri: CB, client_id: client.client_id, client_secret: client.client_secret, code_verifier: verifier }) });
const tok = await exchange();
check('the server exchanges it', !!tok.data?.id_token, tok);
if (tok.data?.id_token) {
  const keys = createRemoteJWKSet(new URL(disco.jwks_uri), { [customFetch]: u => worker.fetch(new Request(u), env, {}) });
  const { payload, protectedHeader } = await jwtVerify(tok.data.id_token, keys, { issuer: AUTH, audience: client.client_id });
  check('the token is what amux-server accepts', protectedHeader.alg === 'ES256' && payload.nonce === 'no' && payload.email === 'dev@acme.test'
    && payload.email_verified === true, { protectedHeader, payload });
}
check('a code works once', (await exchange()).status >= 400);
// Signed in already: the next server sign-on goes straight through.
const straight = await member(ask);
check('a signed-in member is not asked again', (straight.to || '').startsWith(CB + '?'), straight);
const resumed = await member('/account/auth/oauth2/authorize?' + q);
check('the page can resume a sign-on it was opened for', (resumed.to || '').startsWith(CB + '?'), resumed);
const evil = new URL(ask); evil.searchParams.set('redirect_uri', 'https://evil.test/cb');
const ev = await member(evil);
check('a code never goes to another address', !/^https:\/\/evil\.test/.test(ev.to || ev.data?.url || ''), ev);
const flood = browser();
const codes = [];
for (let i = 0; i < 6; i++) codes.push((await askCode(browser(), i % 2 ? 'flood@x.test' : 'Flood@X.test')).status);   // from six networks
const floods = mail.filter(t => /flood@x\.test/.test(t)).length;
check('codes to one address are limited', floods === 4 && codes.slice(4).every(c => c === 429), { floods, codes });
const before = code(); await askCode(flood, 'flood@x.test');
const tries = [];
for (let i = 0; i < 6; i++) tries.push((await browser()('/account/auth/sign-in/email-otp', { body: { email: 'flood@x.test', otp: String(i).padStart(6, '9') } })).status);
check('a refused request does not reset the tries on a code', tries.every(c => c >= 400) && (await browser()('/account/auth/sign-in/email-otp', { body: { email: 'flood@x.test', otp: before } })).status >= 400, tries);
for (const p of ['email-otp/request-password-reset', 'email-otp/check-verification-otp', 'sign-up/email', 'change-email', 'update-user'])
  check(`nothing is served at ${p}`, (await browser()('/account/auth/' + p, { body: { email: 'boss@acme.test' } })).status === 404);
check('no code or secret is logged', !logs.some(l => l.includes(client.client_secret) || mail.some(t => l.includes(/code is (\d{6})/.exec(t)?.[1] || '\0'))), logs.slice(-3));

process.exitCode = failures;
say(failures ? `${failures} FAILED` : 'all passed');
