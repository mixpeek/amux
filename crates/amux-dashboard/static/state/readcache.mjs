// Everything amux shows is kept on this device as it is used, so it opens again
// with no connection (docs/design/offline.md). One rule for every read, in place of
// a copy that each screen had to remember to make: ask the network first; when it
// cannot be reached, answer with the last good answer to the same question.
//
// Never kept: secrets, sign-in, live streams and diagnostics. The worker list and
// the board keep their own copies, and their answers are how the page knows amux is
// reachable, so a saved one must never stand in for them.
const NEVER = /^\/api\/(vault|connection|auth|share|stripe|chatgpt-app|gmail\/auth|gateway|push|settings\/env|connectors\/[^/]+\/\w+|client-debug|debug|health|logs?|log-search|otel|sql|events|rt|sync|interactions|ops|terminal|sessions\/login|speedtest|tts|presence|computer|browser\/(screenshot|state|trace|status|inspect)|bluetooth\/live|inference\/runners|boxes\/|session-renames|offline-origin|pull|file\/raw)(?=\/|$)/;
const OWN = /^\/api\/(sessions|board|board\/changes)$/;
const VOLATILE = new Set(['_', '_token', 't', 'ts', 'cb', 'nocache', '_fresh']);
export const MAX_ONE = 12 * 1024 * 1024;

// "The last 14 days" is a new number every second and the same question every time.
function rolling(v, now) {
  if (!/^\d{10}(\d{3})?(\.\d+)?$/.test(v)) return v;
  const ms = v.split('.')[0].length > 10 ? Number(v) : Number(v) * 1000, days = Math.round((now - ms) / 86400000);
  return Math.abs(days) < 800 ? '~' + days + 'd' : v;
}
export function cacheKey(input, origin, method = 'GET', now = Date.now()) {
  if (method !== 'GET') return null;
  let url;
  try { url = new URL(String(input), origin); } catch (_) { return null; }
  if (url.origin !== origin || !url.pathname.startsWith('/api/') || NEVER.test(url.pathname) || OWN.test(url.pathname)) return null;
  const q = [...url.searchParams].filter(([k]) => !VOLATILE.has(k)).map(([k, v]) => [k, rolling(v, now)]).sort(([a], [b]) => a < b ? -1 : a > b ? 1 : 0);
  return url.pathname + (q.length ? '?' + new URLSearchParams(q) : '');
}

// A name for an answer that came without a tag (an older server, a proxy).
function nameOf(text) { let h = 5381; for (let i = 0; i < text.length; i++) h = (h * 33 ^ text.charCodeAt(i)) >>> 0; return 'h-' + h.toString(36) + '-' + text.length; }

/** IndexedDB, apart from the outbox's database: a slow write here never holds a send. */
export function idbStore(name = 'amux-reads') {
  let opening = null;
  const open = () => opening ||= new Promise((ok, no) => {
    const r = indexedDB.open(name, 1);
    r.onupgradeneeded = () => { for (const s of ['body', 'meta', 'big']) r.result.createObjectStore(s); };
    r.onsuccess = () => { r.result.onclose = r.result.onversionchange = () => { r.result.close(); opening = null; }; ok(r.result); };
    r.onerror = () => { opening = null; no(r.error); };
    // WebKit can leave an open hanging for good.
    setTimeout(() => { opening = null; no(new Error('device storage did not open')); }, 5000);
  });
  const run = async (stores, mode, work) => {
    const db = await open();
    return new Promise((ok, no) => {
      const tx = db.transaction(stores, mode); let out;
      const r = work(tx);
      if (r) r.onsuccess = () => { out = r.result; };
      tx.oncomplete = () => ok(out);
      tx.onerror = tx.onabort = () => no(tx.error || new Error('device storage refused'));
    });
  };
  return {
    body: key => run(['body'], 'readonly', tx => tx.objectStore('body').get(key)),
    meta: () => run(['meta'], 'readonly', tx => tx.objectStore('meta').getAll()),
    put: (key, body, meta) => run(['body', 'meta'], 'readwrite', tx => { tx.objectStore('body').put(body, key); tx.objectStore('meta').put(meta, key); }),
    touch: (key, meta) => run(['meta'], 'readwrite', tx => { tx.objectStore('meta').put(meta, key); }),
    drop: keys => run(['body', 'meta'], 'readwrite', tx => { for (const k of keys) { tx.objectStore('body').delete(k); tx.objectStore('meta').delete(k); } }),
    clear: () => run(['body', 'meta', 'big'], 'readwrite', tx => { for (const s of ['body', 'meta', 'big']) tx.objectStore(s).clear(); }),
    // Outbox bodies too long for localStorage's 5 MB (a photo in the journal).
    putBig: (id, text) => run(['big'], 'readwrite', tx => { tx.objectStore('big').put(text, id); }),
    getBig: id => run(['big'], 'readonly', tx => tx.objectStore('big').get(id)),
    dropBig: id => run(['big'], 'readwrite', tx => { tx.objectStore('big').delete(id); }),
  };
}

const within = (p, ms) => Promise.race([p, new Promise((_, no) => setTimeout(() => no(new Error('device storage did not answer')), ms))]);

export function createReadCache({store, origin, device = () => true, server = () => true, now = Date.now, diagnostic = () => {},
  maxBytes = 300 * 1024 * 1024, maxEntries = 6000, everyMs = 20000, waitMs = 2500, onServe = () => {}, freshMs = 5000, maxHot = 24 * 1024 * 1024}) {
  const meta = new Map(), saving = new Map();
  // What the open screens last read, in memory: a poll is answered from here when the
  // server says "same as before". given: the tag of what the page itself was last handed.
  let wroteAt = -1;   // when the last change finished: what was read before it may be out of date
  const hot = new Map(), given = new Map(), offered = new Map(), stats = {asked:0, same:0, bytes:0, saved:0};
  function heat(key, m) {
    hot.delete(key); hot.set(key, m);
    let n = 0; for (const h of hot.values()) n += h.body.length;
    for (const k of [...hot.keys()]) { if (n <= maxHot || k === key) break; n -= hot.get(k).body.length; hot.delete(k); }
  }
  const hand = (key, tag) => { if (tag) { given.delete(key); given.set(key, tag); if (given.size > 500) given.delete(given.keys().next().value); } };
  const made = (m, more = {}) => new Response(m.body, {status:200, headers:{'Content-Type':m.type || 'application/json', ...(m.tag ? {ETag:m.tag} : {}), ...more}});
  const tagged = r => r.headers.get('etag') || '';
  // Ask for a thing we hold: the server answers "same" in a few bytes or sends the new one.
  async function conditional(key, init, ask) {
    const mine = new Headers(init?.headers || {}).has('if-none-match');
    let held = mine ? null : hot.get(key);
    if (!held && !mine && meta.get(key)?.tag) held = {tag:meta.get(key).tag, type:meta.get(key).type, body:null};
    if (!held?.tag) return ask();
    const r = await ask({'If-None-Match':held.tag});
    if (r.status !== 304) return r;
    if (held.body === null) { try { held.body = await within(store.body(key), 3000); } catch (_) { held.body = undefined; } }
    // The copy went (cleared, or replaced by another tab): ask again for all of it.
    if (held.body === undefined || (meta.get(key)?.tag && !hot.has(key) && meta.get(key).tag !== held.tag)) return ask();
    stats.same++; stats.saved += held.body.length;
    return made(held, {'X-Amux-Same':'1'});
  }
  let ready = null, told = 0;
  const index = () => ready ||= within(store.meta(), 5000).then(rows => { for (const m of rows) if (!meta.has(m.key)) meta.set(m.key, m); })
    .catch(e => { ready = null; diagnostic({verdict:'read_cache_unreadable', error:String(e?.message || e), measured:false, n_considered:0}); });
  function trim() {
    let bytes = 0; for (const m of meta.values()) bytes += m.size;
    if (bytes <= maxBytes && meta.size <= maxEntries) return [];
    const gone = [];
    // Least recently used first, down to nine tenths so that it is not run on every save.
    for (const m of [...meta.values()].sort((a, b) => a.used - b.used)) {
      if (bytes <= maxBytes * .9 && meta.size <= maxEntries * .9) break;
      bytes -= m.size; meta.delete(m.key); gone.push(m.key);
    }
    return gone;
  }
  async function save(key, response) {
    const had = meta.get(key), wait = Math.max(everyMs, (had?.size || 0) / 1024 * 30);
    // A list that is polled every few seconds is written every so often, not every time.
    if (saving.has(key) || (had && now() - had.at < wait)) return;
    saving.set(key, 1);
    try {
      const type = response.headers.get('content-type') || '';
      if (!/json|text\/(plain|markdown|csv)/.test(type) || /event-stream/.test(type) || /no-store/.test(response.headers.get('x-amux-cache-control') || '')) return;
      const body = await response.text();
      if (!body || body.length > MAX_ONE) return;
      await index();
      const m = {key, at:now(), used:now(), size:body.length, type, tag:tagged(response)};
      await store.put(key, body, m);
      meta.set(key, m);
      const gone = trim();
      if (gone.length) await store.drop(gone);
    } catch (e) {
      if (e?.name === 'QuotaExceededError') { maxBytes = Math.max(10 * 1024 * 1024, maxBytes / 2); const gone = trim(); if (gone.length) await store.drop(gone).catch(() => {}); }
      if (now() - told > 60000) { told = now(); diagnostic({verdict:'read_cache_save_failed', error:String(e?.name || e), measured:true, n_considered:1}); }
    } finally { saving.delete(key); }
  }
  async function saved(key) {
    try {
      const body = await within(store.body(key), 3000);
      if (body === undefined) return null;
      const m = meta.get(key) || {key, at:0, size:body.length, type:'application/json'};
      m.used = now(); store.touch(key, m).catch(() => {});
      onServe(m.at);
      return new Response(body, {status:200, headers:{'Content-Type':m.type, 'X-Amux-Cache':'device', 'X-Amux-Cached-At':String(m.at)}});
    } catch (_) { return null; }
  }
  // A page in front of amux (a proxy, a tunnel) saying that amux is not there.
  const gone = r => [502, 504].includes(r.status) && !/json/.test(r.headers.get('content-type') || '');
  return {
    async read(input, init, ask) {
      const key = cacheKey(input, origin, (init?.method || 'GET').toUpperCase());
      if (!key) return ask();
      if (!device()) return await saved(key) || ask();
      // The refresh that found something new has just read it: that is this answer.
      const offer = offered.get(key); offered.delete(key);
      if (offer && now() - offer < freshMs && hot.has(key)) { const m = hot.get(key); hand(key, m.tag); return made(m); }
      const net = conditional(key, init, ask);
      try {
        let r;
        if (server()) r = await net;
        else {
          // amux was not answering a moment ago: do not make a person wait to find out again.
          const first = await Promise.race([net.catch(() => null), new Promise(ok => setTimeout(() => ok(null), waitMs))]);
          r = first || await saved(key) || await net;
        }
        if (r.headers.get('X-Amux-Cache')) return r;
        if (gone(r)) return await saved(key) || r;
        if (r.status === 200) {
          if (tagged(r)) hand(key, tagged(r)); else void r.clone().text().then(t => hand(key, nameOf(t)), () => {});
           if (!r.headers.get('X-Amux-Same')) { hot.delete(key); void save(key, r.clone()); } }
        return r;
      } catch (e) {
        // The caller stopped it on purpose. A time limit is not that.
        if (init?.signal?.aborted && init.signal.reason?.name !== 'TimeoutError') throw e;
        const r = await saved(key);
        if (!r) throw e;
        return r;
      }
    },
    /**
     * What an open screen asks on its timer (state/pace.mjs): has this changed? The
     * answer is kept for the screen's own read, which follows at once when it has.
     */
    async probe(input, init, ask) {
      const key = cacheKey(input, origin, 'GET') || String(input), t0 = now();
      stats.asked++;
      const r = await conditional(key, init, ask), tookMs = now() - t0;
      if (r.status !== 200) return {ok:false, status:r.status, tookMs};
      if (r.headers.get('X-Amux-Same')) return {ok:true, tag:tagged(r), bytes:200, tookMs};
      const keep = r.clone(), body = await r.text(), tag = tagged(r) || nameOf(body);
      heat(key, {tag, body, type:r.headers.get('content-type') || ''});
      if (cacheKey(input, origin, 'GET')) { if (t0 > wroteAt) offered.set(key, now()); void save(key, keep); }
      stats.bytes += body.length;
      return {ok:true, tag, bytes:body.length, tookMs};
    },
    /** A change was sent. The screen's next read asks amux, so a deleted file is not listed again. */
    wrote() { wroteAt = now(); offered.clear(); },
    shown: input => given.get(cacheKey(input, origin, 'GET') || ''),
    stats,
    has: async key => { await index(); return meta.get(key) || null; },
    async info() { await index(); let bytes = 0; for (const m of meta.values()) bytes += m.size; return {entries:meta.size, bytes}; },
    async clear() { meta.clear(); hot.clear(); given.clear(); offered.clear(); await store.clear(); },
  };
}
