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
  maxBytes = 300 * 1024 * 1024, maxEntries = 6000, everyMs = 20000, waitMs = 2500, onServe = () => {}}) {
  const meta = new Map(), saving = new Map();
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
      const m = {key, at:now(), used:now(), size:body.length, type};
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
      const net = ask();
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
        if (r.status === 200) void save(key, r.clone());
        return r;
      } catch (e) {
        // The caller stopped it on purpose. A time limit is not that.
        if (init?.signal?.aborted && init.signal.reason?.name !== 'TimeoutError') throw e;
        const r = await saved(key);
        if (!r) throw e;
        return r;
      }
    },
    has: async key => { await index(); return meta.get(key) || null; },
    async info() { await index(); let bytes = 0; for (const m of meta.values()) bytes += m.size; return {entries:meta.size, bytes}; },
    async clear() { meta.clear(); await store.clear(); },
  };
}
