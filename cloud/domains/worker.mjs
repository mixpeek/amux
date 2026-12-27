// amux domains: gives an app on an amux server a hostname of its own, with a certificate.
//
// It exists so the Cloudflare token stays here. An amux server runs AI workers, so it gets a key
// that manages only its own names instead of a token that can rewrite the zone's DNS.
//
//   GET    /v1/domains                 this server's hostnames
//   PUT    /v1/domains/<host>          add one (safe to repeat)
//   GET    /v1/domains/<host>          {host, status, detail, managed, records}
//   POST   /v1/domains/<host>/verify   ask Cloudflare to check again now
//   DELETE /v1/domains/<host>          remove it, and the DNS record made for it
//
// Two kinds of name:
//   - <name>.<suffix>, a suffix this server owns, or one of its exact `names`: the DNS record is
//     made here (managed: true).
//   - anyone's own domain: they add the one CNAME in `records`.
// Both are Cloudflare custom hostnames on ZONE. The origin saved with each is the server that
// owns it, so ownership needs no database and one server cannot touch another's names.
//
// Secrets and vars: CF_TOKEN (SSL and DNS edit on the zone), CF_ZONE_ID, ZONE, MAX_HOSTNAMES,
// SERVERS = {"<name>": {"sha256": "<hex of its key>", "origin": "host", "suffixes": ["host"],
// "names": ["host"]}}.
const LABEL = /^(?!-)[a-z0-9-]{1,63}(?<!-)$/;
const SSL = { method: 'http', type: 'dv', settings: { min_tls_version: '1.2' } };

class Refused extends Error { constructor(status, code, message) { super(message); this.status = status; this.code = code; } }
const json = (o, status = 200) => new Response(JSON.stringify(o), { status, headers: { 'content-type': 'application/json', 'cache-control': 'no-store' } });
const log = (verdict, o = {}) => console.log(JSON.stringify({ verdict, measured: true, ...o }));

export function validHost(h) {
  const p = String(h).split('.');
  return h.length <= 253 && p.length >= 2 && p.every(l => LABEL.test(l)) && !/^\d+$/.test(p[p.length - 1]);
}

async function serverOf(req, env) {
  const key = (req.headers.get('authorization') || '').replace(/^Bearer /, '');
  if (key.length < 32) return null;
  const hash = [...new Uint8Array(await crypto.subtle.digest('SHA-256', new TextEncoder().encode(key)))].map(b => b.toString(16).padStart(2, '0')).join('');
  for (const [name, s] of Object.entries(JSON.parse(env.SERVERS || '{}'))) if (s.sha256 === hash) return { name, ...s };
  return null;
}

async function cf(env, method, path, body) {
  const r = await fetch(`https://api.cloudflare.com/client/v4/zones/${env.CF_ZONE_ID}${path}`, { method,
    headers: { authorization: `Bearer ${env.CF_TOKEN}`, 'content-type': 'application/json' }, body: body ? JSON.stringify(body) : undefined });
  const d = await r.json().catch(() => ({}));
  if (!r.ok || d.success === false) {
    log('cloudflare_error', { method, path: path.split('?')[0], status: r.status, codes: (d.errors || []).map(e => e.code) });
    throw new Refused(502, 'cloudflare', (d.errors || []).map(e => e.message).join('; ') || `Cloudflare answered ${r.status}`);
  }
  return d;
}

const find = async (env, host) => (await cf(env, 'GET', `/custom_hostnames?hostname=${host}`)).result.find(h => h.hostname === host) || null;
const records = async (env, host) => (await cf(env, 'GET', `/dns_records?name=${host}`)).result;
const mark = s => `amux-domains:${s.name}`;
const suffixOf = (s, host) => (s.names || []).includes(host) ? host : (s.suffixes || []).find(x => host.endsWith('.' + x) && !host.slice(0, -x.length - 1).includes('.'));

/** What a person needs to know: is it live, and if not, whose move is it. */
export function describe(h, server) {
  const managed = !!suffixOf(server, h.hostname), ssl = h.ssl || {};
  const why = [...(h.verification_errors || []), ...(ssl.validation_errors || []).map(e => e.message || String(e))]
    .map(e => /does not CNAME to this zone/i.test(e) ? 'The record has not been seen yet.' : e).join(' ');
  const live = h.status === 'active' && ssl.status === 'active';
  const failed = ['blocked', 'moved', 'deleted'].includes(h.status) || /timed_out|expired|deleted/.test(ssl.status || '');
  const status = live ? 'active' : failed ? 'error' : h.status === 'active' ? 'certificate' : managed ? 'setup' : 'dns';
  return { host: h.hostname, status, detail: live ? '' : why, managed,
    records: managed ? [] : [{ type: 'CNAME', name: h.hostname, value: server.origin }] };
}

async function add(env, server, host) {
  const suffix = suffixOf(server, host);
  if (!suffix && (host === env.ZONE || host.endsWith('.' + env.ZONE))) throw new Refused(403, 'not_yours', `names under ${env.ZONE} are not open to this server`);
  if (host === server.origin) throw new Refused(409, 'in_use', 'that is this server\'s own address');
  let h = await find(env, host);
  if (h && h.custom_origin_server !== server.origin) throw new Refused(409, 'in_use', 'that domain is already used by another app');
  if (suffix) {
    // A name that already means something (a site, a mail record) is never taken over.
    const have = await records(env, host);
    if (have.some(r => r.comment !== mark(server))) throw new Refused(409, 'in_use', 'that name is already in use');
    if (!have.length) await cf(env, 'POST', '/dns_records', { type: 'CNAME', name: host, content: server.origin, proxied: true, comment: mark(server) });
  }
  if (!h) {
    // The free plan includes 100. Refusing below that is what keeps this from ever costing money.
    const total = (await cf(env, 'GET', '/custom_hostnames?per_page=5')).result_info?.total_count;
    if (!(total < Number(env.MAX_HOSTNAMES))) {
      log('hostname_limit', { server: server.name, total });
      if (suffix) await dropRecords(env, server, host);
      throw new Refused(409, 'limit', `all ${env.MAX_HOSTNAMES} custom domains are in use; remove one first`);
    }
    h = (await cf(env, 'POST', '/custom_hostnames', { hostname: host, custom_origin_server: server.origin, ssl: SSL })).result;
    log('domain_added', { server: server.name, host });
  }
  return describe(h, server);
}

async function dropRecords(env, server, host) {
  for (const r of await records(env, host)) if (r.comment === mark(server)) await cf(env, 'DELETE', `/dns_records/${r.id}`);
}

async function handle(req, env) {
  const url = new URL(req.url);
  if (url.pathname === '/health') return json({ ok: true });
  const server = await serverOf(req, env);
  if (!server) return json({ error: 'unknown server key', code: 'unauthorized' }, 401);
  if (url.pathname === '/v1/domains' && req.method === 'GET') {
    const all = (await cf(env, 'GET', '/custom_hostnames?per_page=100')).result.filter(h => h.custom_origin_server === server.origin);
    return json({ domains: all.map(h => describe(h, server)), origin: server.origin, suffixes: server.suffixes || [] });
  }
  const m = url.pathname.match(/^\/v1\/domains\/([^/]+)(\/verify)?$/);
  if (!m) return json({ error: 'not found' }, 404);
  const host = decodeURIComponent(m[1]).toLowerCase();
  if (!validHost(host)) throw new Refused(400, 'invalid', 'that is not a domain name');
  if (req.method === 'PUT' && !m[2]) return json(await add(env, server, host));
  const h = await find(env, host);
  if (!h || h.custom_origin_server !== server.origin) {
    // Removing is also how a half-made name is cleaned up.
    if (req.method === 'DELETE') { if (suffixOf(server, host)) await dropRecords(env, server, host); return json({ ok: true, already: true }); }
    return json({ error: 'no such domain', code: 'missing' }, 404);
  }
  if (req.method === 'GET' && !m[2]) return json(describe(h, server));
  if (req.method === 'POST' && m[2]) {
    if (describe(h, server).status === 'active') return json(describe(h, server));
    return json(describe((await cf(env, 'PATCH', `/custom_hostnames/${h.id}`, { ssl: SSL })).result, server));
  }
  if (req.method === 'DELETE' && !m[2]) {
    await cf(env, 'DELETE', `/custom_hostnames/${h.id}`);
    if (suffixOf(server, host)) await dropRecords(env, server, host);
    log('domain_removed', { server: server.name, host });
    return json({ ok: true });
  }
  return json({ error: 'method not allowed' }, 405);
}

export default {
  async fetch(req, env) {
    try { return await handle(req, env); } catch (e) {
      if (e instanceof Refused) return json({ error: e.message, code: e.code }, e.status);
      log('unexpected', { error: String(e && e.message) });
      return json({ error: 'the domain service failed', code: 'failed' }, 500);
    }
  },
};
