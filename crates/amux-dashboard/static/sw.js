const CACHE = 'amux-v__AMUX_ASSET_VER__';   // same derived hash as APP_VER, stamped at serve time
// The shell's own script and stylesheet, by the versioned URLs index.html asks
// for. Without them a page loaded before this worker took control (the first
// load after every deploy) had nothing to start from when the SERVER was down
// and the browser was online: the cached '/' came back, app.js and app.css did
// not, and the page read "Failed to load", so the unsent messages in its
// outbox could not be resent until a reload after the server was back (owner,
// 2026-11-28: "anything that weren't sent ... automatically resent").
const SHELL_URLS = ['/', '/app.js?v=__AMUX_ASSET_VER__', '/artifact.js?v=__AMUX_ASSET_VER__', '/app.css?v=__AMUX_ASSET_VER__', '/map.js?v=__AMUX_ASSET_VER__', '/map.css?v=__AMUX_ASSET_VER__', '/state/kernel.js', '/state/control-registry.json', '/vendor/md.js', '/vendor/yjs.js', '/state/feedback.css', '/manifest.json', '/icon.svg', '/icon.png', '/icon-192.png', '/icon-512.png', '/icon-notification-192.png', '/icon-badge-96.png'];

// Every CDN library and stylesheet index.html loads. Pre-cached one by one at
// install so the WHOLE app works offline, including features not opened yet
// (2026-10-01: an offline start with the browser HTTP cache evicted had no
// editor, charts, workspace grid, terminal, map, calendar or drag-sort, because
// only 3 of 23 CDN files were ever in this cache). Each needs
// crossorigin="anonymous" in index.html so the response is CORS, not opaque;
// tests/dashboard_assets.rs keeps the two lists in step.
const CDN_URLS = [
  'https://cdn.jsdelivr.net/npm/gridstack@7/dist/gridstack.min.css',
  'https://cdn.jsdelivr.net/npm/quill@2.0.3/dist/quill.snow.css',
  'https://cdn.jsdelivr.net/npm/quilljs-markdown@latest/dist/quilljs-markdown-common-style.css',
  'https://unpkg.com/leaflet@1.9.4/dist/leaflet.css',
  'https://unpkg.com/leaflet.markercluster@1.5.3/dist/MarkerCluster.css',
  'https://unpkg.com/leaflet.markercluster@1.5.3/dist/MarkerCluster.Default.css',
  'https://cdn.jsdelivr.net/npm/@xterm/xterm@5.5.0/css/xterm.min.css',
  'https://cdnjs.cloudflare.com/ajax/libs/highlight.js/11.9.0/styles/github-dark.min.css',
  'https://cdn.jsdelivr.net/npm/papaparse@5.4.1/papaparse.min.js',
  'https://cdn.jsdelivr.net/npm/sortablejs@1.15.6/Sortable.min.js',
  'https://cdn.jsdelivr.net/npm/chart.js@4.4.4/dist/chart.umd.min.js',
  'https://cdn.jsdelivr.net/npm/xlsx@0.18.5/dist/xlsx.full.min.js',
  'https://cdn.jsdelivr.net/npm/motion@11.11.17/dist/motion.min.js',
  'https://cdn.jsdelivr.net/npm/gridstack@7/dist/gridstack-all.js',
  'https://cdn.jsdelivr.net/npm/@xterm/xterm@5.5.0/lib/xterm.min.js',
  'https://cdn.jsdelivr.net/npm/@xterm/addon-fit@0.10.0/lib/addon-fit.min.js',
  'https://cdn.jsdelivr.net/npm/@xterm/addon-web-links@0.11.0/lib/addon-web-links.min.js',
  // The terminal's optional addons (app.js _LAZY_LIBS xtermExtras).
  'https://cdn.jsdelivr.net/npm/@xterm/addon-webgl@0.18.0/lib/addon-webgl.min.js',
  'https://cdn.jsdelivr.net/npm/@xterm/addon-unicode11@0.8.0/lib/addon-unicode11.min.js',
  'https://cdn.jsdelivr.net/npm/@xterm/addon-search@0.15.0/lib/addon-search.min.js',
  'https://cdnjs.cloudflare.com/ajax/libs/highlight.js/11.9.0/highlight.min.js',
  'https://unpkg.com/leaflet@1.9.4/dist/leaflet.js',
  'https://unpkg.com/leaflet.markercluster@1.5.3/dist/leaflet.markercluster.js',
  'https://cdn.jsdelivr.net/npm/fullcalendar@6.1.15/index.global.min.js',
  // Office viewers (app.js _LAZY_LIBS docx, pptx, jszip).
  'https://cdn.jsdelivr.net/npm/jszip@3.10.1/dist/jszip.min.js',
  'https://cdn.jsdelivr.net/npm/docx-preview@0.4.1/dist/docx-preview.min.js',
  'https://cdn.jsdelivr.net/npm/pptx-preview@1.0.7/dist/pptx-preview.umd.js',
];

// Install: pre-cache the app shell (atomic), then the CDN libraries (best
// effort: a CDN hiccup must not block the install, so a miss is counted and
// reported instead).
self.addEventListener('install', e => {
  e.waitUntil(
    caches.open(CACHE).then(async c => {
      await c.addAll(SHELL_URLS);
      const results = await Promise.allSettled(CDN_URLS.map(u => c.add(new Request(u, { mode: 'cors' }))));
      const failed = CDN_URLS.filter((u, i) => results[i].status !== 'fulfilled');
      // The Draw tab's editor is vendored under /vendor/draw/ with hashed chunk
      // names, so its core file list comes from the manifest the build writes
      // (scripts/build-draw.mjs). Best effort, like the CDN list: the tab
      // still loads online, and lazy chunks are cached on first use below.
      let drawTotal = 0, drawFailed = [];
      try {
        const m = await (await fetch('/vendor/draw/precache.json')).json();
        const files = Array.isArray(m.files) ? m.files : [];
        drawTotal = files.length;
        const r = await Promise.allSettled(files.map(u => c.add(u)));
        drawFailed = files.filter((u, i) => r[i].status !== 'fulfilled');
      } catch (_) { drawFailed = ['/vendor/draw/precache.json']; }
      // Log signal: a sweep can see an install that left libraries uncached.
      try {
        await fetch('/api/client-debug', { method: 'POST', headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ kind: 'sw-precache', cache: CACHE, cdn_total: CDN_URLS.length,
            cdn_cached: CDN_URLS.length - failed.length, cdn_failed: failed.slice(0, 5),
            draw_total: drawTotal, draw_cached: drawTotal - drawFailed.length, draw_failed: drawFailed.slice(0, 5),
            verdict: failed.length || drawFailed.length ? 'cdn_precache_partial' : 'cdn_precache_complete', measured: true }) });
      } catch (_) {}
    })
  );
  self.skipWaiting();
});

// Activate: clean old caches, take control immediately
self.addEventListener('activate', e => {
  e.waitUntil(
    caches.keys().then(keys =>
      Promise.all(keys.filter(k => k !== CACHE).map(k => caches.delete(k)))
    ).then(() => self.clients.claim())
  );
});

// Web Push: a push message from the server arrives here even when the PWA is
// fully closed. We MUST call showNotification (userVisibleOnly), or the browser
// penalises the subscription.
// A push carries no content, only a single-use token (push/mod.rs): its
// encryption is P-256, which a quantum computer could read later, while this
// fetch runs over post-quantum TLS. If the fetch fails (offline, server
// restarted) a generic notification still shows, so no alert is lost.
const _PUSH_GENERIC = { title: 'amux', body: 'Something needs you. Open amux to see it.', tag: 'amux-push' };
async function _pushContent(d) {
  if (!d || d.title) return d || {};
  if (!d.id) return d.v === 2 ? _PUSH_GENERIC : d;
  try {
    const r = await fetch('/api/share/push/' + encodeURIComponent(d.id), { cache: 'no-store', signal: AbortSignal.timeout(6000) });
    if (r.ok) return await r.json();
    console.warn('[sw] push content not fetched', r.status);
  } catch (err) { console.warn('[sw] push content fetch failed', err); }
  return _PUSH_GENERIC;
}
self.addEventListener('push', e => {
  let raw = {};
  try { raw = e.data ? e.data.json() : {}; } catch(_) { raw = { title: 'amux', body: e.data ? e.data.text() : '' }; }
  e.waitUntil(_pushContent(raw).then(d => _pushShow(d)));
});
function _pushShow(d) {
  const title = d.title || 'amux';
  const tag = d.tag || 'amux-push';
  // The page may already have shown this goal under the same tag (a desktop
  // tab in the background sees a goal met before the server's push lands):
  // replace it without a second alert. A notification must still be shown.
  // ONLY the same goal: every other tag (urgent, goal-stall) is shared by
  // separate events, and each of those must alert.
  const start = t => Array.from(String(t || '')).slice(0, 180).join('');   // goal_keeper sends 180 chars
  const repeat = n => tag.startsWith('goal-met:') && start(n.body) === start(d.body);
  return self.registration.getNotifications({ tag }).catch(() => []).then(shown => self.registration.showNotification(title, {
    body: d.body || '',
    // The mark without its app-icon background, and a one-colour badge
    // (Android draws the badge from its alpha only, so the full-colour square
    // icon showed as a blank square). iOS ignores both and uses the app icon.
    icon: '/icon-notification-192.png',
    badge: '/icon-badge-96.png',
    tag,
    renotify: !shown.some(repeat),
    requireInteraction: true,
    data: { url: d.url || '/', session: d.session || '' },
  }));
}

// Focus the app (or open it) when a notification is tapped — required for the
// click to do anything on iOS, where notifications are shown via the SW.
// The notification's own url wins: a card notification carries /#issue=<id>,
// a worker one /#peek=<name>. An open window is focused and told to go there
// (a hash change, no reload); with none, a window opens at the url.
self.addEventListener('notificationclick', e => {
  e.notification.close();
  const d = e.notification.data || {};
  let url = d.url && d.url !== '/' ? d.url : (d.card ? '/#issue=' + encodeURIComponent(d.card)
    : (d.session ? '/#peek=' + encodeURIComponent(d.session) : '/'));
  e.waitUntil(
    clients.matchAll({ type: 'window', includeUncontrolled: true }).then(cl => {
      for (const c of cl) {
        if ('focus' in c) {
          if (url !== '/') c.postMessage({ type: 'amux-open-url', url });
          return c.focus();
        }
      }
      if (clients.openWindow) return clients.openWindow(url);
    })
  );
});

// A SHELL IS CACHED ONLY UNDER ITS OWN VERSION (MSG-159203). The shell names
// its asset version in `/app.js?v=<ver>`, the same hash this worker's CACHE is
// named for. During a deploy the old worker's background refresh of '/' got
// the NEW page and stored it in the OLD cache, so the next load paired a shell
// with a worker (and cached app.js) from another version. A shell whose
// version differs is not stored; the worker asks for its own update instead,
// which installs the matching worker and cache. Beaconed as
// kind=sw-shell-version verdict=sw_shell_version_mismatch.
const SW_VER = CACHE.slice('amux-v'.length);
function _shellVer(html) {
  const m = /\/app\.js\?v=([^"'&\s>]+)/.exec(html || '');
  return m ? m[1] : null;
}
async function _shellPutIfCurrent(cache, req, html, src) {
  const ver = _shellVer(html);
  if (ver === SW_VER) {
    await cache.put(req, new Response(html, { headers: { 'Content-Type': 'text/html; charset=utf-8' } }));
    return true;
  }
  try { self.registration.update().catch(err => console.warn('[sw] update after shell mismatch failed', err)); }
  catch (err) { console.warn('[sw] update after shell mismatch failed', err); }
  try {
    await fetch('/api/client-debug', { method: 'POST', headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ kind: 'sw-shell-version', verdict: 'sw_shell_version_mismatch', measured: true,
        n_considered: 1, src, sw_ver: SW_VER, html_ver: ver || '' }) });
  } catch (err) { console.warn('[sw] shell mismatch beacon not sent', err); }
  return false;
}

self.addEventListener('message', e => {
  if (e.data && e.data.type === 'SKIP_WAITING') self.skipWaiting();
  // Client can push HTML into SW for localStorage-backed fallback
  if (e.data && e.data.type === 'CACHE_HTML') {
    e.waitUntil(caches.open(CACHE).then(cache => _shellPutIfCurrent(cache, '/', String(e.data.html || ''), 'cache_html')));
  }
});

// The front door redirected `/`: tell every open window (the one this load is
// creating may not exist yet, so all of them) to sign in again. Each window
// decides when to navigate; the message carries no credential.
async function _signinRequired(clientId) {
  const all = await clients.matchAll({ type: 'window', includeUncontrolled: true });
  for (const c of all) c.postMessage({ type: 'amux-signin-required', forClient: clientId || '' });
}

self.addEventListener('fetch', e => {
  const url = new URL(e.request.url);
  if (e.request.method !== 'GET') return;
  // Only handle http/https (skip chrome-extension:// etc.)
  if (!url.protocol.startsWith('http')) return;

  // Business is a separate shell with its own hashed bundle. Never serve its
  // authentication bootstrap or connection health from the developer cache.
  if (url.pathname === '/business' || url.pathname.startsWith('/business/') ||
      url.pathname === '/health') return;

  // API requests: network only (app JS handles offline queue)
  if (url.pathname.startsWith('/api/')) return;


  // Main HTML (SPA): network-first, always cache as canonical '/' key
  // Hash fragments (#path=...) are client-side only — SW sees bare '/' regardless
  if (url.pathname === '/') {
    // A remote owner reaches the public shell with `?_token=...`, which the
    // server exchanges for an HttpOnly owner-session cookie and redirects to
    // a clean URL. Never answer that one-time exchange from the canonical `/`
    // cache: doing so drops the query before the server sees it and leaves the
    // correct owner credential looking exactly like an unauthenticated peer.
    // The browser takes these loads itself: it applies Set-Cookie, and follows
    // a sign-in proxy's redirect to another site. Answered from here, that
    // redirect failed in WebKit ("internal error", nightly run 50329640463)
    // and left the saved copy up with no login page.
    if (url.searchParams.has('_token') || url.searchParams.has('_fresh')) return;
    const canonical = new Request('/', { headers: { 'Accept': 'text/html' } });
    // STALE-WHILE-REVALIDATE, not network-first. The shell is ~1.6MB of inline
    // HTML/CSS/JS; network-first meant every single load blocked on that full
    // download before rendering a pixel, even holding a byte-identical cached
    // copy — measured transferSize 1679111 on a WARM load, which is what
    // produced a "Loading amux..." wait on a local app.
    //
    // Cached shell is served IMMEDIATELY and the update is fetched in the
    // background. Staleness is bounded: CACHE carries the derived APP_VER, so a
    // real deploy installs a new SW, whose activate wipes the old cache and
    // whose install re-fetches '/' fresh, then controllerchange reloads. The
    // worst case is being one load behind within a single version.
    //
    // A sign-in proxy in front (Cloudflare Access) answers an expired sign-in
    // with a redirect to its own login site. amux never redirects a plain `/`,
    // so a redirect here means "sign in again". Followed inside this fetch it
    // fails as a cross-origin error and the app kept opening its saved copy
    // with nothing behind it and no login prompt (Android app, 2026-12-15).
    // Fetch with redirect:'manual' instead and tell the open windows, which
    // navigate to the login page at the top level (app.js).
    e.respondWith(
      caches.open(CACHE).then(c => c.match(canonical).then(cached => {
        const net = fetch(canonical, { redirect: 'manual' }).then(response => {
          if (response.type === 'opaqueredirect') {
            // Returned, so waitUntil(net) keeps the worker alive until the
            // message is posted (land gate F1, 2026-12-15).
            return _signinRequired(e.resultingClientId || e.clientId).then(() => null, () => null);
          }
          if (response.ok) {
            const put = response.clone().text().then(html => _shellPutIfCurrent(c, canonical, html, 'refresh'))
              .catch(err => console.warn('[sw] shell refresh not saved', err));
            try { e.waitUntil(put); } catch (err) { console.warn('[sw] shell refresh not kept alive', err); }
          }
          return response;
        }).catch(() => null);
        if (cached) {
          e.waitUntil(net);   // keep the SW alive for the background refresh
          return cached;
        }
        // Nothing saved: a navigation can take the redirect itself.
        return net.then(r => r || (e.request.mode === 'navigate'
          ? fetch(e.request).catch(() => null) : null))
          .then(r => r || new Response('Offline — please reload when connected', {
            status: 503, headers: { 'Content-Type': 'text/plain' }
          }));
      }))
    );
    return;
  }

  // Static assets (icons, manifest): cache-first, refresh in background
  e.respondWith(
    caches.open(CACHE).then(cache =>
      cache.match(e.request).then(cached => {
        const networkUpdate = fetch(e.request).then(response => {
          // `response.ok` is FALSE for an OPAQUE cross-origin response (status 0),
          // so this gate silently declined to cache every CDN asset — which is why
          // an offline PWA got no syntax highlighting despite the cache-first
          // strategy looking like it covered everything (AMUX-2460).
          //
          // Fixed at the request, not here: the hljs <script>, its theme <link>
          // and the lazily loaded grammars now carry crossorigin="anonymous", and
          // cdnjs serves access-control-allow-origin:* on all three (verified), so
          // the responses are real and this gate stores them. Deliberately NOT
          // relaxed to cache opaque responses — an opaque 404 is indistinguishable
          // from an opaque 200, so that would cache failures as confidently as
          // successes.
          if (response.ok) cache.put(e.request, response.clone());
          return response;
        }).catch(() => null);

        if (cached) return cached;
        return networkUpdate.then(r => r || new Response('Offline — please reload when connected', {
          status: 503, headers: { 'Content-Type': 'text/plain' }
        }));
      })
    )
  );
});

// NOTE: no Background Sync replay here — deliberately. The page-side flush
// (runSyncBanner, triggered by online/visibilitychange/startup) is the SINGLE
// replayer. A second SW-side replayer raced it: both fired at reconnect, the
// SW replayed from a stale IDB snapshot (duplicate-delivery risk) and its
// SYNC_COMPLETE→IDB merge resurrected ops the page had already settled
// (observed live in the AMUX-1825 e2e). iOS never supported Background Sync
// anyway, so page-side-only is also the one behavior that works everywhere.
