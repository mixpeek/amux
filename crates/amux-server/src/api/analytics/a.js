// amux analytics, for a website. No cookies: an id in localStorage.
// <script async src="https://HOST/pub/t/a.js" data-key="amx_..."></script>
(() => {
  const el = document.currentScript, key = el && el.dataset.key, host = el && new URL('.', el.src).href;
  // An amux app already has a window.amux of its own (its database), so there this is amuxAnalytics.
  const as = (el && el.dataset.as) || 'amux';
  if (!key || window[as]) return;
  const id = () => (crypto.randomUUID ? crypto.randomUUID() : ([1e7] + -1e3 + -4e3 + -8e3 + -1e11).replace(/[018]/g, c => (c ^ crypto.getRandomValues(new Uint8Array(1))[0] & 15 >> c / 4).toString(16)));
  const mem = {};
  const get = k => { try { return localStorage.getItem('amux_' + k); } catch (_) { return mem[k] || null; } };
  const put = (k, v) => { mem[k] = v; try { localStorage.setItem('amux_' + k, v); } catch (_) { /* private window: kept for this page */ } };
  if (!get('id')) put('id', id());
  // A visit ends after 30 minutes with nothing happening.
  const visit = () => {
    const [s, at] = (get('visit') || '').split('|'), now = Date.now(), v = s && now - at < 18e5 ? s : id();
    put('visit', v + '|' + now);
    return v;
  };
  const ua = navigator.userAgent;
  const browser = /Edg\//.test(ua) ? 'Microsoft Edge' : /OPR\//.test(ua) ? 'Opera' : /Firefox\//.test(ua) ? 'Firefox' : /Chrome\//.test(ua) ? 'Chrome' : /Safari\//.test(ua) ? 'Safari' : 'Other';
  const ref = () => { try { const h = new URL(document.referrer).host; return h && h !== location.host ? h : '$direct'; } catch (_) { return '$direct'; } };
  const page = () => {
    const p = { $current_url: location.href, $host: location.host, $pathname: location.pathname, $referrer: document.referrer || '$direct', $referring_domain: ref(), $browser: browser,
      $device_type: /iPad|Tablet/.test(ua) ? 'Tablet' : /Mobi/.test(ua) ? 'Mobile' : 'Desktop', $screen_width: screen.width, $lib: 'amux' };
    for (const [k, v] of new URLSearchParams(location.search)) if (/^utm_(source|medium|campaign|term|content)$/.test(k)) p[k] = v;
    return p;
  };
  let queue = [], timer = 0;
  const flush = () => {
    clearTimeout(timer); timer = 0;
    if (!queue.length) return;
    const body = JSON.stringify({ api_key: key, sent_at: new Date().toISOString(), batch: queue.splice(0) });
    // text/plain needs no preflight, and keepalive outlives the page.
    fetch(host + 'batch/', { method: 'POST', body, keepalive: body.length < 6e4, credentials: 'omit' }).catch(() => {});
  };
  const capture = (event, props) => {
    queue.push({ uuid: id(), event, distinct_id: get('id'), timestamp: new Date().toISOString(), properties: Object.assign(page(), { $session_id: visit() }, props) });
    if (queue.length > 20) flush(); else if (!timer) timer = setTimeout(flush, 1500);
  };
  let flags = {}, ready = null;
  const loadFlags = () => (ready = fetch(host + 'flags/', { method: 'POST', credentials: 'omit', body: JSON.stringify({ api_key: key, distinct_id: get('id') }) })
    .then(r => r.json()).then(d => (flags = d.featureFlags || {})).catch(() => flags));
  window[as] = {
    capture,
    identify(who, set) {
      if (!who || who === get('id')) return;
      const anon = get('id'); put('id', String(who));
      capture('$identify', { $anon_distinct_id: anon, $set: set || {} }); flush(); ready = null;
    },
    reset() { put('id', id()); put('visit', ''); ready = null; },
    flags: () => ready || loadFlags(),
    flag: k => (ready || loadFlags()).then(f => f[k]),
  };
  // One view per address, including pages a single-page app changes itself.
  let at = '';
  const view = () => { if (location.pathname + location.search !== at) { at = location.pathname + location.search; capture('$pageview', { title: document.title }); } };
  for (const m of ['pushState', 'replaceState']) { const f = history[m]; history[m] = function () { const r = f.apply(this, arguments); setTimeout(view); return r; }; }
  addEventListener('popstate', view);
  // What was clicked, never what was typed.
  if (el.dataset.clicks !== 'off') addEventListener('click', e => {
    const t = e.target.closest && e.target.closest('a,button,[role=button],input[type=submit]');
    if (t && !t.closest('[data-amux-off]')) capture('$autocapture', { $event_type: 'click', $el_text: (t.innerText || t.getAttribute('aria-label') || '').trim().slice(0, 80), $el_tag: t.tagName.toLowerCase(), $el_href: t.href || undefined });
  }, true);
  document.addEventListener('visibilitychange', () => { if (document.visibilityState === 'hidden') { capture('$pageleave'); flush(); } });
  view();
})();
