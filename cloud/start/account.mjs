// amux Cloud accounts: one sign-in for everything a customer has here.
//
//   GET  /account                 sign in (email code, or Google, GitHub or Apple where configured),
//                                 then the account's servers, each opened with one press
//   GET  /account/servers         the signed-in account's servers, each with a two-minute sign-in link
//   POST /account/sso {slug}      the owner of a server gets the client that lets its members sign in
//                                 with their amux account (Settings, Single sign-on on that server)
//   GET  /account/consent         asked once per server: may it have your name and address
//   *    /account/auth/*          Better Auth: sessions, and the OpenID Connect provider those servers use
//   POST /account/migrate         (x-ops-key) create or update the tables; deploy.sh calls it
//
// OFF unless the Worker runs with ACCOUNTS=on and has the ACCOUNT_DB binding (D1). Off, every path
// answers as if it did not exist, and nothing else in the Worker changes: customers keep the password
// they chose at signup. Turning it on for live customers is the owner's decision.
//
// A server trusts this service through what it already has: the two-minute link its door checks with
// its own key (entryLink), and the OpenID Connect sign-on of amux-server (api/sso.rs). So nothing on
// a customer's server changes when this is turned on or off.
import { betterAuth } from 'better-auth';
import { emailOTP, jwt } from 'better-auth/plugins';
import { oauthProvider } from '@better-auth/oauth-provider';
import { getMigrations } from 'better-auth/db/migration';

const BASE = '/account/auth';
const OPEN = /^\/(get-session|sign-out|sign-in\/(email-otp|social)|email-otp\/send-verification-otp|callback\/(google|github|apple)|oauth2\/(authorize|token|userinfo|consent|public-client)|jwks|error|\.well-known\/openid-configuration)$/;
const LIVE = ['active', 'trialing', 'past_due'];

const social = env => Object.fromEntries(['google', 'github', 'apple']
  .map(p => [p, { clientId: env[`${p.toUpperCase()}_CLIENT_ID`], clientSecret: env[`${p.toUpperCase()}_CLIENT_SECRET`] }])
  .filter(([, c]) => c.clientId && c.clientSecret));

function options(env, tools, wait) {
  const origin = env.SELF_URL;
  return {
    baseURL: origin, basePath: BASE, secret: env.ACCOUNT_SECRET, database: env.ACCOUNT_DB,
    trustedOrigins: [origin], disabledPaths: ['/token'], telemetry: { enabled: false },
    logger: { level: 'error', log: (_level, message) => tools.log('account.error', { message: String(message).slice(0, 200) }) },
    // An address counts as someone's only once they proved it: a code sent to it, or a provider that says so.
    socialProviders: social(env),
    account: { accountLinking: { enabled: true, trustedProviders: [] } },
    session: { expiresIn: 30 * 86400, updateAge: 86400 },
    advanced: { useSecureCookies: origin.startsWith('https:'), ipAddress: { ipAddressHeaders: ['cf-connecting-ip'] } },
    databaseHooks: { session: { create: { after: async s => tools.log('account.signed_in', { user: s.userId }) } } },
    rateLimit: { enabled: true, storage: 'database', window: 60, max: 100, customRules: { '/sign-in/email-otp': { window: 60, max: 10 } } },
    plugins: [
      emailOTP({
        expiresIn: 600, allowedAttempts: 5, storeOTP: 'hashed',
        sendVerificationOTP: async ({ email, otp }) => {
          wait((async () => {
            // The code stays out of the subject: sendMail logs subjects.
            const sent = await tools.sendMail(env, email, 'Your amux sign-in code',
              `Your sign-in code is ${otp}. It works once, for 10 minutes.\r\n\r\nIf you did not ask for it, ignore this email.`);
            if (sent) await tools.mailCounted(env); else tools.log('account.code_unsent', {});
          })());
        },
      }),
      // ES256: amux-server accepts RS256 and ES256 only.
      jwt({ disableSettingJwtHeader: true, jwks: { keyPairConfig: { alg: 'ES256' } }, jwt: { issuer: origin + BASE } }),
      oauthProvider({
        loginPage: '/account', consentPage: '/account/consent', scopes: ['openid', 'profile', 'email'],
        // Each server is asked about once: any customer may run one, and a link to it must not hand over a name and address.
        silenceWarnings: { oauthAuthServerConfig: true, openidConfig: true },
        customIdTokenClaims: ({ user }) => ({ email: user.email, email_verified: user.emailVerified === true, name: user.name || '' }),
      }),
    ],
  };
}

async function serversOf(env, tools, email) {
  const subs = (await tools.accountSubs(env, email)).filter(s => LIVE.includes(s.status) && !s.metadata.pw_hash);
  return [...new Map(subs.map(s => [s.metadata.slug, s])).values()];
}

export async function accountRoute(req, env, p, tools, wait) {
  if (!env.ACCOUNT_SECRET || env.ACCOUNT_SECRET.length < 32) throw new Error('ACCOUNT_SECRET is missing or short');
  if (p === '/account/migrate' && req.method === 'POST') {
    if (!env.OPS_KEY || req.headers.get('x-ops-key') !== env.OPS_KEY) return tools.json({ error: 'not found' }, 404);
    const m = await getMigrations(options(env, tools, wait));
    await m.runMigrations();
    tools.log('account.migrated', { created: m.toBeCreated.length, altered: m.toBeAdded.length });
    return tools.json({ ok: true, created: m.toBeCreated.map(t => t.table), altered: m.toBeAdded.map(t => t.table) });
  }
  if ((p === '/account' || p === '/account/consent') && req.method === 'GET') return page(Object.keys(social(env)));
  const auth = betterAuth(options(env, tools, wait));
  if (p.startsWith(BASE + '/')) {
    // Only what the page and a server's sign-on use. Clients are made below, for a server its caller owns.
    if (!OPEN.test(p.slice(BASE.length))) return tools.json({ error: 'not found' }, 404);
    if (p.endsWith('/send-verification-otp')) {
      // Counted BEFORE a code is made. Four codes an hour with five tries each is all the guessing an
      // address allows; counted while sending, a new code reset the tries and only the email stopped.
      const b = await req.clone().json().catch(() => ({})), to = String(b.email || '').trim().toLowerCase();
      if (b.type !== 'sign-in' || !to) return tools.json({ error: 'not found' }, 404);
      if (await tools.mailLimited(env, 'account', to, req.headers.get('cf-connecting-ip') || ''))
        return tools.json({ error: 'Too many codes for now. Try again in an hour, or write to hello@amux.io.' }, 429);
    }
    return auth.handler(req);
  }
  const who = (await auth.api.getSession({ headers: req.headers }))?.user;
  if (!who || !who.emailVerified) return tools.json({ error: 'sign in first' }, 401);
  const email = who.email.toLowerCase();

  if (p === '/account/servers' && req.method === 'GET') {
    const servers = [];
    for (const s of await serversOf(env, tools, email))
      servers.push({ name: s.metadata.slug, url: `https://${tools.host(s.metadata.slug)}`, plan: s.metadata.plan || '', status: s.status,
                     login_url: await tools.entryLink(env, s.metadata.slug, email, 'account') });
    tools.log('account.servers', { found: servers.length });
    return tools.json({ email, servers });
  }
  if (p === '/account/sso' && req.method === 'POST') {
    // SameSite cookies stop most of it; a page elsewhere cannot send this header without a preflight we refuse.
    if (req.headers.get('origin') !== env.SELF_URL) return tools.json({ error: 'wrong origin' }, 403);
    const slug = String((await req.json().catch(() => ({}))).slug || '');
    if (!(await serversOf(env, tools, email)).some(s => s.metadata.slug === slug)) return tools.json({ error: 'no such server on this account' }, 404);
    const c = await auth.api.adminCreateOAuthClient({ headers: req.headers, body: {
      client_name: tools.host(slug), redirect_uris: [`https://${tools.host(slug)}/sso/callback`], scope: 'openid profile email',
      token_endpoint_auth_method: 'client_secret_post', grant_types: ['authorization_code'], response_types: ['code'] } });
    tools.log('account.sso_client', { slug });
    return tools.json({ issuer: env.SELF_URL + BASE, client_id: c.client_id, client_secret: c.client_secret });
  }
  return tools.json({ error: 'not found' }, 404);
}

function page(providers) {
  const nonce = crypto.randomUUID();
  const html = `<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1,viewport-fit=cover">
<title>Your amux account</title><style nonce="${nonce}">
:root{color-scheme:light dark;--line:#8884}*{box-sizing:border-box}[hidden]{display:none!important}
body{font:16px/1.5 system-ui,sans-serif;margin:0;padding:max(24px,env(safe-area-inset-top)) 20px 40px}
main{max-width:420px;margin:8vh auto 0;display:grid;gap:16px}h1{font-size:22px;margin:0}p{margin:0}
form,.box{display:grid;gap:12px}label{display:grid;gap:6px}
input,button,a.b{font:inherit;min-height:44px;padding:8px 14px;border:1px solid var(--line);border-radius:8px;background:none;color:inherit;width:100%;text-align:center;text-decoration:none}
input{text-align:left}button{cursor:pointer}button:disabled{opacity:.5}button.p,a.p{background:#0b0f14;color:#fff}@media(prefers-color-scheme:dark){button.p,a.p{background:#fff;color:#0b0f14}}
.s{border:1px solid var(--line);border-radius:10px;padding:14px;display:grid;gap:8px}.d{opacity:.7;font-size:14px;overflow-wrap:anywhere}#m{min-height:24px}dl{margin:0;display:grid;gap:8px}dt{font-size:14px;opacity:.7}dd{margin:0;display:flex;gap:8px;align-items:center}dd code{flex:1;min-width:0;overflow-wrap:anywhere;font-size:14px}dd button{width:auto}</style></head><body><main>
<h1 id="h">Sign in to amux Cloud</h1>
<form id="f"><label>Email<input id="e" type="email" autocomplete="email" required></label>
<label id="cl" hidden>Code from the email<input id="c" inputmode="numeric" autocomplete="one-time-code" maxlength="6"></label><button class="p" id="go">Email me a code</button><button type="button" id="again" hidden>Use another email or send a new code</button></form>
<div id="ps" class="box">${providers.map(p => `<button data-p="${p}">Continue with ${{ google: 'Google', github: 'GitHub', apple: 'Apple' }[p]}</button>`).join('')}</div>
<div id="list" class="box" hidden></div><button id="out" hidden>Sign out</button><p id="m" role="status" class="d"></p></main>
<script nonce="${nonce}">
const $=i=>document.getElementById(i),A='${BASE}',say=t=>$('m').textContent=t||'';
const q=new URLSearchParams(location.search).has('sig')?location.search.slice(1):'';
const WHY={INVALID_OTP:'That code is not right. Check the newest email from us.',OTP_EXPIRED:'That code has expired. Send a new one.',TOO_MANY_ATTEMPTS:'Too many tries with that code. Send a new one.'};
const post=async(p,b)=>{const r=await fetch(p,{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify(b)});const d=await r.json().catch(()=>({}));if(!r.ok)throw Error(WHY[d.code]||d.message||d.error||'That did not work. Try again.');return d};
const once=(b,f)=>async()=>{b.disabled=true;try{await f()}catch(e){say(e.message)}b.disabled=false};
const el=(t,o)=>Object.assign(document.createElement(t),o);
async function show(){const r=await fetch('/account/servers');if(r.status===401)return;const d=await r.json();if(!r.ok)return say(d.error);
 // Signed in for a server's sign-on: asked once about that server, then back to it.
 if(q){const h=new URL(new URLSearchParams(q).get('redirect_uri')).host;
  if(location.pathname!=='/account/consent')return location.replace(A+'/oauth2/authorize?'+q);
  $('h').textContent='Continue to '+h+'?';$('f').hidden=$('ps').hidden=true;say('It will see your name and '+d.email+'.');$('list').hidden=false;
  const y=el('button',{className:'p',textContent:'Continue'}),n=el('button',{textContent:'Cancel'}),go=v=>async()=>{const c=await post(A+'/oauth2/consent',{accept:v,oauth_query:q});location.replace(c.url||c.redirect_uri||'/account')};
  y.onclick=once(y,go(true));n.onclick=once(n,go(false));return $('list').replaceChildren(y,n)}
 $('h').textContent='Your servers';$('f').hidden=$('ps').hidden=true;$('list').hidden=$('out').hidden=false;say(d.email);
 $('list').replaceChildren(...d.servers.map(s=>{const x=el('div',{className:'s'}),k=el('button',{textContent:'Let its members use amux accounts'}),o=el('button',{className:'p',textContent:'Open'});
  // The sign-in link lives two minutes, so it is asked for on the press.
  o.onclick=once(o,async()=>{const f=await(await fetch('/account/servers')).json(),n=(f.servers||[]).find(z=>z.name===s.name);if(!n)throw Error('This server is no longer on your account.');location.href=n.login_url||n.url});
  x.append(el('b',{textContent:s.name}),el('span',{className:'d',textContent:s.url}),o,k);
  k.onclick=once(k,async()=>{const c=await post('/account/sso',{slug:s.name}),d=el('dl',{});
   for(const [t,v] of [['Issuer',c.issuer],['Client ID',c.client_id],['Client secret, shown once',c.client_secret]]){const w=el('dd',{}),b=el('button',{textContent:'Copy',ariaLabel:'Copy '+t});b.onclick=()=>navigator.clipboard.writeText(v).then(()=>{b.textContent='Copied'},()=>say('Select the text and copy it.'));w.append(el('code',{textContent:v}),b);d.append(el('dt',{textContent:t}),w)}
   k.replaceWith(el('span',{className:'d',textContent:'On '+s.name+', open Settings, Workspace access, Single sign-on, and paste these:'}),d)});return x}));
 if(!d.servers.length)$('list').append(el('p',{textContent:'No server on this account yet. '}),el('a',{className:'b p',href:'https://amux.io/start/',textContent:'Get one'}))}
$('again').onclick=()=>{$('cl').hidden=$('again').hidden=true;$('c').required=false;$('c').value='';$('e').readOnly=false;$('go').textContent='Email me a code';say('');$('e').focus()};
$('f').onsubmit=async e=>{e.preventDefault();const email=$('e').value.trim();say('');$('go').disabled=true;try{
 if($('cl').hidden){await post(A+'/email-otp/send-verification-otp',{email,type:'sign-in'});$('cl').hidden=false;$('again').hidden=false;$('e').readOnly=$('c').required=true;$('c').focus();$('go').textContent='Sign in';say('We sent a code to '+email+'.')}
 else{const d=await post(A+'/sign-in/email-otp',{email,otp:$('c').value.trim(),...(q?{oauth_query:q}:{})});if(d.url)return location.replace(d.url);await show()}}catch(x){say(x.message)}$('go').disabled=false};
$('ps').onclick=async e=>{const p=e.target.dataset.p;if(!p)return;try{const d=await post(A+'/sign-in/social',{provider:p,callbackURL:location.pathname+location.search});location.href=d.url}catch(x){say(x.message)}};
$('out').onclick=async()=>{await post(A+'/sign-out',{}).catch(()=>{});location.href='/account'};
show();
</script></body></html>`;
  return new Response(html, { headers: { 'content-type': 'text/html; charset=utf-8', 'cache-control': 'no-store', 'referrer-policy': 'no-referrer',
    'content-security-policy': `default-src 'none'; style-src 'nonce-${nonce}'; script-src 'nonce-${nonce}'; connect-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'` } });
}
