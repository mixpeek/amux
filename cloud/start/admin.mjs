// The operator's page (https://cloud.amux.io/admin): create a concierge customer's server, set how much
// AI it includes each month, see every server's credit, and stop or delete one (owner, 2026-12-18:
// "for concierge i can provision myself").
//
// A concierge customer pays by contract, outside this service, so the server has no Stripe subscription.
// Its id is "con_<name>-<random>", used wherever a subscription id would be: the amux-sub label, the
// credit ledger and the server's AI token. The random part keeps a name used again from inheriting the
// old server's ledger or token.
//
// Signing in: a one-time, 15-minute link to an address in ADMIN_EMAILS, then a 12-hour cookie that only
// this host receives. Every change needs that cookie, a JSON body and this page's own origin.
import { ledger, aiToken, NANO, usd } from './credits.mjs';

const json = (body, status = 200, extra = {}) => new Response(JSON.stringify(body), {
  status, headers: { 'content-type': 'application/json', 'cache-control': 'no-store', ...extra } });
const COOKIE = '__Host-amux_admin';
const admins = env => (env.ADMIN_EMAILS || '').toLowerCase().split(/[\s,]+/).filter(Boolean);
const CON = /^con_[a-z0-9-]{3,48}$/;
export const isConcierge = sub => CON.test(sub || '');
const MAX_ALLOWANCE = 5000, MAX_SERVERS_A_DAY = 10;

async function session(env, req, k) {
  const m = (req.headers.get('cookie') || '').match(/__Host-amux_admin=([^;\s]+)/);
  const c = m && await k.verifyToken(env, m[1]).catch(() => null);
  return c && c.purpose === 'admin' && admins(env).includes(c.email) ? c : null;
}

// `k` is the slice of worker.mjs this needs, passed in so the two files do not import each other.
export async function adminRoute(req, env, p, k) {
  const url = new URL(req.url);
  if (p === '/admin' && req.method === 'GET') return page();
  if (req.method !== 'GET' && (req.headers.get('origin') !== url.origin || !/^application\/json/.test(req.headers.get('content-type') || '')))
    return json({ error: 'Open this from the admin page.' }, 403);
  const b = req.method === 'POST' ? await req.json().catch(() => ({})) : {};

  if (p === '/api/admin/login' && req.method === 'POST') {
    const email = String(b.email || '').trim().toLowerCase();
    if (await k.mailLimited(env, 'admin', email, req.headers.get('cf-connecting-ip') || '')) return json({ error: 'Too many tries. Wait an hour.' }, 429);
    if (admins(env).includes(email)) {
      const t = await k.signToken(env, { purpose: 'admin-link', email, n: crypto.randomUUID(), exp: Date.now() + 15 * 60e3 });
      // After the #, so the link's secret is never in a request or a server log.
      if (!(await k.sendMail(env, email, 'Your amux Cloud admin link', `Open this link within 15 minutes to manage amux Cloud customers. It works once.\r\n\r\n${url.origin}/admin#t=${t}`)))
        return json({ error: 'The email could not be sent.' }, 502);
    } else k.log('admin.unknown_email', {});
    return json({ ok: true });
  }
  if (p === '/api/admin/session' && req.method === 'POST') {
    const c = await k.verifyToken(env, b.t || '').catch(() => null);
    if (!c || c.purpose !== 'admin-link' || !admins(env).includes(c.email)) return json({ error: 'This link has expired. Ask for a new one.' }, 401);
    // The ledger object is the one strongly consistent store here, so a link is spent exactly once.
    if ((await ledger(env, 'admin-links', 'once', { id: c.n })).used) return json({ error: 'This link was already used. Ask for a new one.' }, 401);
    k.log('admin.signed_in', {});
    const t = await k.signToken(env, { purpose: 'admin', email: c.email, exp: Date.now() + 12 * 3600e3 });
    return json({ ok: true }, 200, { 'set-cookie': `${COOKIE}=${t}; Path=/; Max-Age=43200; HttpOnly; Secure; SameSite=Strict` });
  }
  const me = await session(env, req, k);
  if (!me) return json({ error: 'Sign in first.' }, 401);

  if (p === '/api/admin/customers' && req.method === 'GET') {
    const servers = (await k.hetzner(env, 'GET', `/servers?label_selector=amux-standalone=1,amux-mode=${env.MODE}`)).servers;
    const rows = await Promise.all(servers.map(async s => {
      const sub = s.labels['amux-sub'], v = await ledger(env, sub, 'view', { days: 30 }).catch(() => ({ ok: false }));
      return { sub, name: s.labels['amux-slug'], url: `https://${k.host(s.labels['amux-slug'])}`, plan: s.labels['amux-plan'], concierge: isConcierge(sub),
        state: s.labels['amux-ending'] ? 'ending' : s.labels['amux-ready'] === '1' ? 'ready' : 'starting', created: s.created,
        credits: v.ok ? { status: v.status, balance: v.balance, included: v.included, purchased: v.purchased, allowance: v.allowance, spent_30d: v.by_model.reduce((a, x) => a + x.cost, 0), email: v.email } : null };
    }));
    const h = await ledger(env, 'house', 'view', { days: 30 }).catch(() => ({}));
    return json({ mode: env.MODE, me: me.email, customers: rows, plans: k.plans(env).map(x => ({ id: x.id, name: x.name, specs: x.specs })),
      house: { spent_today: h.spent_today || 0, cap: Number(env.HOUSE_DAY_USD || 25) * NANO } });
  }
  if (p === '/api/admin/concierge' && req.method === 'POST') return create(env, b, me, k);
  if (p === '/api/admin/credits' && req.method === 'POST') {
    const r = await ledger(env, String(b.sub), 'view');
    if (!r.ok) return json({ error: 'No credits account for that server.' }, 404);
    const set = {};
    if (b.allowance !== undefined) {
      const a = Number(b.allowance);
      if (!(a >= 0 && a <= MAX_ALLOWANCE)) return json({ error: `Pick a monthly allowance from $0 to $${MAX_ALLOWANCE}.` }, 400);
      if (r.kind !== 'concierge') return json({ error: 'Only concierge servers have an included allowance.' }, 400);
      set.allowance = Math.round(a * NANO);
      set.day_cap = Math.max(50, a) * NANO;
    }
    if (b.status !== undefined) set.status = b.status === 'frozen' ? 'frozen' : 'open';
    const done = await ledger(env, r.sub, 'set', set);
    k.log('admin.credits_set', { sub: r.sub, allowance_usd: b.allowance, status: set.status });
    return json({ ok: done.ok });
  }
  if (p === '/api/admin/delete' && req.method === 'POST') {
    const sub = String(b.sub || '');
    if (!isConcierge(sub)) return json({ error: 'A self-service customer ends their own plan. Cancel it in Stripe if you must.' }, 400);
    const d = await k.hetzner(env, 'GET', `/servers?label_selector=amux-sub=${sub}`);
    const slug = d.servers[0]?.labels['amux-slug'];
    if (!slug || String(b.name || '') !== slug) return json({ error: 'Type the server name exactly as shown to confirm.' }, 400);
    await k.deprovision(env, sub, b.keep_snapshot === false, slug);
    await k.closeCredits(env, sub);
    k.log('admin.deleted', { sub, slug, snapshot: b.keep_snapshot !== false });
    return json({ ok: true, snapshot: b.keep_snapshot !== false });
  }
  return json({ error: 'not found' }, 404);
}

async function create(env, b, me, k) {
  const slug = String(b.name || '').trim().toLowerCase(), email = String(b.email || '').trim().toLowerCase();
  const plan = k.plans(env).find(x => x.id === b.plan), allowance = Number(b.allowance);
  const problem = k.slugProblem(slug) || (!plan && 'Pick a server size.') || (!k.EMAIL_RE.test(email) && 'Enter the customer\'s email address.') ||
    (!k.PW_HASH_RE.test(b.pw_hash || '') && 'The password could not be prepared. Reload and try again.') ||
    (!(allowance >= 0 && allowance <= MAX_ALLOWANCE) && `Pick a monthly AI allowance from $0 to $${MAX_ALLOWANCE}.`);
  if (problem) return json({ error: problem }, 400);
  if (await k.slugTaken(env, slug) || await k.paidOrder(env, slug)) return json({ error: 'That name is taken.' }, 409);
  const today = (await k.hetzner(env, 'GET', '/servers?label_selector=amux-concierge=1')).servers.filter(s => Date.now() - Date.parse(s.created) < 86400e3);
  if (today.length >= MAX_SERVERS_A_DAY) return json({ error: `${MAX_SERVERS_A_DAY} concierge servers were created in the last day, which is the limit.` }, 429);
  const sub = `con_${slug}-${crypto.randomUUID().slice(0, 8)}`;
  // The ledger first: if the server cannot be created, an unused ledger costs nothing.
  await ledger(env, sub, 'open', { sub, slug, email, kind: 'concierge', allowance: Math.round(allowance * NANO), day_cap: Math.max(50, allowance) * NANO });
  const labels = { 'amux-cloud': '1', 'amux-standalone': '1', 'amux-concierge': '1', 'amux-sub': sub, 'amux-slug': slug, 'amux-plan': plan.id, 'amux-mode': env.MODE };
  const user_data = k.userData(env, slug, email, b.pw_hash, await k.entryKey(env, slug), '', await aiToken(env, sub));
  let srv, last;
  for (const location of ['fsn1', 'nbg1', 'hel1']) {
    try {
      srv = (await k.hetzner(env, 'POST', '/servers', { name: `amux-${slug}`, server_type: plan.server_type, image: await k.goldenImage(env), location, labels, user_data, start_after_create: true })).server;
      break;
    } catch (e) { last = e; if (!['resource_unavailable', 'placement_error'].includes(e.code)) throw e; }
  }
  if (!srv) { k.log('admin.no_capacity', { slug, error: String(last).slice(0, 200) }); return json({ error: 'Hetzner has no room for that size right now. Try again in a few minutes, or pick another size.' }, 503); }
  await k.hetzner(env, 'POST', `/servers/${srv.id}/actions/enable_backup`).catch(e => k.log('backup.enable_failed', { slug, error: String(e).slice(0, 200) }));   // the monitor tries again
  await k.ensureDns(env, sub, slug, srv).catch(e => k.log('dns.failed', { slug, error: String(e).slice(0, 200) }));                                             // so does this
  k.log('admin.concierge_created', { sub, slug, server: srv.id, plan: plan.id, allowance_usd: allowance });
  await k.sendMail(env, me.email, `Concierge server ${k.host(slug)} is being created`,
    `https://${k.host(slug)} will be ready in three to six minutes.\r\n\r\nSign-in: ${email}\r\n\r\nIncluded AI: ${usd(allowance * NANO)} a month.\r\n\r\nThe customer has not been emailed. Send them the address and the password yourself.`);
  return json({ ok: true, sub, url: `https://${k.host(slug)}`, email });
}

// ------------------------------------------------------------------ the page
// Self-contained: no outside script or style, so nothing else runs beside the admin cookie.
function page() {
  const nonce = crypto.randomUUID().replace(/-/g, '');
  return new Response(HTML.replaceAll('NONCE', nonce), { headers: { 'content-type': 'text/html; charset=utf-8', 'cache-control': 'no-store', 'x-frame-options': 'DENY',
    'referrer-policy': 'no-referrer', 'x-content-type-options': 'nosniff', 'strict-transport-security': 'max-age=31536000',
    'content-security-policy': `default-src 'none'; script-src 'nonce-${nonce}'; style-src 'nonce-${nonce}'; connect-src 'self'; form-action 'none'; base-uri 'none'; frame-ancestors 'none'` } });
}
const HTML = `<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><meta name="robots" content="noindex">
<title>amux Cloud admin</title>
<style nonce="NONCE">
:root{color-scheme:light dark;--bg:#fff;--fg:#14181f;--dim:#5b6472;--line:#d9dee5;--card:#f6f8fa;--accent:#0969da;--bad:#b42318;--ok:#1a7f37}
@media (prefers-color-scheme:dark){:root{--bg:#0d1117;--fg:#e6edf3;--dim:#9aa4b2;--line:#30363d;--card:#161b22;--accent:#58a6ff;--bad:#ff7b72;--ok:#3fb950}}
*{box-sizing:border-box}body{margin:0;background:var(--bg);color:var(--fg);font:15px/1.5 system-ui,sans-serif}
main{max-width:960px;margin:0 auto;padding:24px 16px 64px}h1{font-size:1.5rem;margin:0 0 4px}h2{font-size:1.1rem;margin:32px 0 8px}
p{margin:6px 0}.dim{color:var(--dim)}.bad{color:var(--bad)}.ok{color:var(--ok)}[hidden]{display:none!important}
label{display:block;font-weight:600;margin:12px 0 4px}input,select,button{font:inherit;min-height:44px;border-radius:8px;border:1px solid var(--line);background:var(--bg);color:var(--fg);padding:0 12px}
input,select{width:100%}button{cursor:pointer;font-weight:600}button.main{background:var(--accent);color:#fff;border-color:var(--accent)}@media (prefers-color-scheme:dark){button.main{color:#0d1117}}
button:disabled{opacity:.55;cursor:default}:focus-visible{outline:2px solid var(--accent);outline-offset:2px}
.grid{display:grid;grid-template-columns:1fr 1fr;gap:0 16px}.card{border:1px solid var(--line);background:var(--card);border-radius:12px;padding:14px 16px;margin:10px 0}
.row{display:flex;gap:8px;flex-wrap:wrap;align-items:center}.row b{overflow-wrap:anywhere}.row .sp{flex:1}.row input{width:130px}code{user-select:all;background:var(--bg);border:1px solid var(--line);border-radius:6px;padding:2px 6px}
@media (max-width:600px){.grid{grid-template-columns:1fr}}
</style></head><body><main>
<h1>amux Cloud admin</h1><p class="dim" id="who"></p><p id="msg" role="status"></p>
<form id="login" hidden><label for="em">Your email</label><input id="em" type="email" autocomplete="email" required><p><button class="main">Email me a sign-in link</button></p></form>
<div id="app" hidden>
<h2>New concierge server</h2>
<p class="dim">Creates a server now, with no Stripe checkout. The customer is not emailed: you send them the address and password.</p>
<form id="new" class="card"><div class="grid">
<div><label for="n">Server name</label><input id="n" placeholder="customer" autocomplete="off" autocapitalize="none" spellcheck="false" required><span class="dim">Becomes name.amux.io</span></div>
<div><label for="e">Customer's email</label><input id="e" type="email" autocomplete="off" required><span class="dim">Their sign-in name</span></div>
<div><label for="pl">Server size</label><select id="pl"></select></div>
<div><label for="a">AI included each month, in dollars</label><input id="a" type="number" min="0" max="5000" step="1" value="100" required><span class="dim">Workers pause at this limit. We pay for it.</span></div>
</div><p><button class="main" id="go">Create server</button></p></form>
<div id="made" class="card" hidden></div>
<h2>Servers</h2><p class="dim" id="house"></p><div id="list"></div>
</div></main>
<script src="/admin/scrypt.js" nonce="NONCE"></script>
<script nonce="NONCE">
const $=i=>document.getElementById(i),money=n=>(n<0?'-$':'$')+(Math.abs(n)/1e9).toFixed(2);
const say=(t,bad)=>{$('msg').textContent=t;$('msg').className=bad?'bad':'ok'};
async function api(path,body){const r=await fetch(path,body?{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify(body)}:{});const d=await r.json().catch(()=>({}));if(!r.ok){const e=new Error(d.error||'Something went wrong.');e.status=r.status;throw e}return d}
const el=(tag,text,cls)=>{const x=document.createElement(tag);if(text!==undefined)x.textContent=text;if(cls)x.className=cls;return x};
async function act(b,f){b.disabled=true;try{await f()}catch(e){say(e.message,true)}finally{b.disabled=false}}
async function load(){
  let d;try{d=await api('/api/admin/customers')}catch(e){if(e.status!==401)throw e;$('login').hidden=false;$('app').hidden=true;return}
  $('login').hidden=true;$('app').hidden=false;$('who').textContent='Signed in as '+d.me+(d.mode==='test'?'. This is the TEST service.':'');
  if(!$('pl').options.length)for(const p of d.plans)$('pl').append(new Option(p.name+': '+p.specs,p.id));
  $('house').textContent='AI spent by every customer today: '+money(d.house.spent_today)+' of our '+money(d.house.cap)+' daily ceiling.';
  $('list').textContent='';if(!d.customers.length)$('list').append(el('p','No servers yet.','dim'));
  for(const c of d.customers){
    const box=el('div',undefined,'card'),top=el('div',undefined,'row'),a=el('a',c.name+'.amux.io');a.href=c.url;a.target='_blank';a.rel='noopener';const b=el('b');b.append(a);
    top.append(b,el('span',(c.concierge?'Concierge':'Self-service')+', '+c.plan+', '+c.state,'dim'));box.append(top);
    const k=c.credits;
    box.append(el('p',k?(k.email?k.email+'. ':'')+'AI credit: '+money(k.balance)+' left'+(c.concierge?' of '+money(k.allowance)+' a month':'')+', '+money(k.spent_30d)+' spent in 30 days.'+(k.status==='open'?'':' Status: '+k.status+'.'):'No AI credits account.'));
    const row=el('div',undefined,'row');
    if(k&&k.status!=='closed'){const s=el('button',k.status==='open'?'Pause AI':'Resume AI');s.onclick=()=>act(s,async()=>{await api('/api/admin/credits',{sub:c.sub,status:k.status==='open'?'frozen':'open'});await load()});row.append(s)}
    if(c.concierge){
      if(k&&k.status!=='closed'){const i=el('input');i.type='number';i.min=0;i.max=5000;i.value=k.allowance/1e9;i.setAttribute('aria-label','Monthly AI allowance for '+c.name);const s=el('button','Set allowance');
      s.onclick=()=>act(s,async()=>{await api('/api/admin/credits',{sub:c.sub,allowance:Number(i.value)});say('Allowance set.');await load()});row.append(i,s)}
      const x=el('button','Delete server');x.onclick=()=>{x.hidden=true;const i=el('input');i.placeholder=c.name;i.setAttribute('aria-label','Type '+c.name+' to confirm');
        const keep=el('button','Delete, keep a 30-day snapshot'),all=el('button','Erase everything','bad'),no=el('button','Keep server');
        const del=(b,k)=>act(b,async()=>{await api('/api/admin/delete',{sub:c.sub,name:i.value,keep_snapshot:k});say(c.name+' is being deleted.');await load()});
        keep.onclick=()=>del(keep,true);all.onclick=()=>del(all,false);no.onclick=load;row.append(el('span','Type the name to confirm:'),i,keep,all,no);i.focus()};
      if(c.state!=='ending')row.append(x);
    }
    box.append(row);$('list').append(box)}
}
$('login').onsubmit=ev=>{ev.preventDefault();const b=ev.target.querySelector('button');act(b,async()=>{await api('/api/admin/login',{email:$('em').value});say('If that address may sign in, a link is on its way.')})};
$('new').onsubmit=ev=>{ev.preventDefault();act($('go'),async()=>{
  say('Creating the server…');
  const abc='abcdefghjkmnpqrstuvwxyz23456789',r=crypto.getRandomValues(new Uint32Array(20)),pw=[...r].map(x=>abc[x%abc.length]).join('').replace(/(.{5})(?=.)/g,'$1-');
  const d=await api('/api/admin/concierge',{name:$('n').value,email:$('e').value,plan:$('pl').value,allowance:Number($('a').value),pw_hash:await amuxPwHash(pw)});
  const m=$('made');m.hidden=false;m.textContent='';m.append(el('b','Server ready in three to six minutes'));
  for(const [k,v] of [['Address',d.url],['Sign-in',d.email],['Password',pw]]){const p=el('p',k+': ');p.append(el('code',v));m.append(p)}
  m.append(el('p','Copy the password now. It is shown only here, and we keep only a scrambled copy.','dim'));say('Created.');$('new').reset();await load()})};
(async()=>{const t=new URLSearchParams(location.hash.slice(1)).get('t');
  if(t){history.replaceState(null,'','/admin');try{await api('/api/admin/session',{t})}catch(e){say(e.message,true)}}
  await load()})().catch(e=>say(e.message,true));
</script></body></html>`;
