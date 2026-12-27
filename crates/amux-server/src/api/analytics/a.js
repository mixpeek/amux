// amux analytics, for a website. No cookies: an id in localStorage.
// <script async src="https://HOST/pub/t/a.js" data-key="amx_..."></script>
// Options: data-clicks, data-heatmap, data-errors, data-speed, data-replay = "off";
// data-domains="app.example.com" (other sites of yours a visitor moves to);
// data-mirror="posthog" (also take the events the page already sends PostHog).
// Hide a part of a page from recordings with data-amux-off, its words with data-amux-mask.
(() => {
  const el = document.currentScript, key = el && el.dataset.key, host = el && new URL('.', el.src).href;
  // An amux app already has a window.amux of its own (its database), so there this is amuxAnalytics.
  const as = (el && el.dataset.as) || 'amux';
  // The heatmap view opens the page itself, in a frame it names: that is not a visit.
  if (!key || window[as] || window.name === 'amux-heatmap') return;
  const off = k => el.dataset[k] === 'off', here = new URL(location.href), Q = here.searchParams;
  const id = () => (crypto.randomUUID ? crypto.randomUUID() : ([1e7] + -1e3 + -4e3 + -8e3 + -1e11).replace(/[018]/g, c => (c ^ crypto.getRandomValues(new Uint8Array(1))[0] & 15 >> c / 4).toString(16)));
  const mem = {};
  const get = k => { try { return localStorage.getItem('amux_' + k); } catch (_) { return mem[k] || null; } };
  const put = (k, v) => { mem[k] = v; try { localStorage.setItem('amux_' + k, v); } catch (_) { /* private window, or full: kept for this page */ } };
  // Your own visits: open the site once with ?amux_ignore=1 (0 counts you again).
  if (Q.has('amux_ignore')) put('ignore', Q.get('amux_ignore') === '0' ? '' : '1');
  const quiet = !!get('ignore');
  // The last two parts of a name, near enough: docs.example.com and example.com are one site.
  const root = h => h.split('.').slice(/\.(co|com|org|net|gov|ac|edu)\.\w{2}(:|$)/.test(h) ? -3 : -2).join('.');
  const mine = (el.dataset.domains || '').split(/[\s,]+/).filter(Boolean);
  const ours = h => h !== location.host && (root(h) === root(location.host) || mine.some(m => h === m || h.endsWith('.' + m)));
  const ref = () => { try { const h = new URL(document.referrer).host; return h && h !== location.host ? h : '$direct'; } catch (_) { return '$direct'; } };
  // Moving between your own sites: the id came along in the address, for two minutes.
  const carried = (Q.get('_amx') || '').split('.');
  if (carried.length === 3) {
    if (ours(ref()) && Math.abs(Date.now() / 1e3 - parseInt(carried[2], 36)) < 120 && /^[\w-]{8,80}$/.test(carried[0])) { put('id', carried[0]); put('visit', carried[1] + '|' + Date.now()); }
    Q.delete('_amx'); try { history.replaceState(history.state, '', here.href); } catch (_) { /* a page that may not change its address keeps it */ }
  }
  if (!get('id')) put('id', id());
  // A visit ends after 30 minutes with nothing happening.
  let fresh = false;
  const visit = () => {
    const [s, at] = (get('visit') || '').split('|'), now = Date.now(), live = s && now - at < 18e5, v = live ? s : id();
    if (!live) fresh = true;
    put('visit', v + '|' + now);
    return v;
  };
  const ua = navigator.userAgent;
  const browser = /Edg\//.test(ua) ? 'Microsoft Edge' : /OPR\//.test(ua) ? 'Opera' : /Firefox\//.test(ua) ? 'Firefox' : /Chrome\//.test(ua) ? 'Chrome' : /Safari\//.test(ua) ? 'Safari' : 'Other';
  const os = /iPhone|iPad/.test(ua) ? 'iOS' : /Android/.test(ua) ? 'Android' : /Mac OS/.test(ua) ? 'macOS' : /Windows/.test(ua) ? 'Windows' : /Linux/.test(ua) ? 'Linux' : 'Other';
  const device = /iPad|Tablet/.test(ua) ? 'Tablet' : /Mobi/.test(ua) ? 'Mobile' : 'Desktop';
  // Campaign names, ad click ids, and amux's own link token.
  const TAGS = /^(utm_(source|medium|campaign|term|content)|amx|gclid|gbraid|wbraid|gad_source|dclid|msclkid|fbclid|li_fat_id|twclid|ttclid|rdt_cid|igshid|epik|qclid|sccid|oppref|irclid|mc_cid|_kx)$/;
  let always = {};
  const page = () => {
    const p = { $current_url: location.href, $host: location.host, $pathname: location.pathname, $referrer: document.referrer || '$direct', $referring_domain: ref(), $browser: browser, $os: os, $device_type: device, $screen_width: screen.width, $lib: 'amux' };
    for (const [k, v] of new URLSearchParams(location.search)) if (TAGS.test(k)) p[k] = v.slice(0, 300);
    return p;
  };

  // ── Sending ──
  let queue = [], timer = 0;
  // The version of each thing this person is seeing, on everything they do after: $feature/<flag>.
  const seeing = {};
  const send = batch => fetch(host + 'batch/', { method: 'POST', body: JSON.stringify({ api_key: key, sent_at: new Date().toISOString(), batch }), keepalive: JSON.stringify(batch).length < 5e4, credentials: 'omit' });
  // What did not arrive waits for the next page, up to 200 events: a server that is away
  // for a while loses nothing. An event sent twice is kept once.
  const later = batch => { let old = []; try { old = JSON.parse(get('wait') || '[]'); } catch (_) { old = []; } put('wait', JSON.stringify(old.concat(batch).slice(-200))); };
  const deliver = batch => send(batch).then(r => { if (r.status >= 500 || r.status === 429) later(batch); }, () => later(batch));
  const flush = () => { clearTimeout(timer); timer = 0; if (queue.length) deliver(queue.splice(0)); };
  const capture = (event, props) => {
    if (quiet) return;
    const s = visit();
    queue.push({ uuid: id(), event, distinct_id: get('id'), timestamp: new Date().toISOString(), properties: Object.assign(page(), always, { $session_id: s }, seeing, props) });
    if (queue.length > 20) flush(); else if (!timer) timer = setTimeout(flush, 1500);
    seen(event);
  };
  const again = () => { const w = get('wait'); if (!w || quiet) return; put('wait', ''); try { const b = JSON.parse(w); if (b.length) deliver(b); } catch (_) { /* not readable: nothing to send */ } };

  let flags = {}, ready = null, told = {};
  const loadFlags = () => (ready = fetch(host + 'flags/', { method: 'POST', credentials: 'omit', body: JSON.stringify({ api_key: key, distinct_id: get('id') }) })
    .then(r => r.json()).then(d => (flags = d.featureFlags || {})).catch(() => flags));
  const api = window[as] = {
    capture,
    // Sent with every event from now on this page, like the visitor's plan.
    register(props) { Object.assign(always, props); },
    identify(who, set) {
      if (!who) return;
      if (String(who) === get('id')) { if (set) capture('$set', { $set: set }); return; }
      const anon = get('id'); put('id', String(who));
      capture('$identify', { $anon_distinct_id: anon, $set: set || {} }); flush(); ready = null;
    },
    reset() { put('id', id()); put('visit', ''); ready = null; },
    flags: () => ready || loadFlags(),
    // Asking for a version is seeing it: an A/B test counts from here, once a page.
    flag: k => (ready || loadFlags()).then(f => {
      if (k in f) seeing['$feature/' + k] = f[k];
      if (typeof f[k] === 'string' && !told[k]) { told[k] = 1; capture('$exposure', { $flag: k, $variant: f[k] }); }
      return f[k];
    }),
    // An error your code caught.
    error: (e, props) => fail(e, true, props),
    ignore(on) { put('ignore', on === false ? '' : '1'); },
  };

  // ── Pages ──
  // One view per address, including pages a single-page app changes itself.
  let at = '';
  // Where clicks land, and how far down the page someone got: sent once, when they leave it.
  const heat = !off('heatmap'), doc = document.documentElement;
  let points = [], deep = 0, was = null, near = [];
  // Only once the page is all there: in the page head this runs before there is anything to
  // scroll, and an empty page is "seen to the bottom".
  const reach = () => { if (document.readyState === 'complete') deep = Math.max(deep, Math.min(1, (scrollY + innerHeight + 1) / Math.max(1, doc.scrollHeight))); };
  const sendHeat = () => {
    if (heat && was && (points.length || deep)) capture('$heatmap', Object.assign({}, was, { $points: points, $scroll_depth: +deep.toFixed(3), $viewport_width: innerWidth, $page_height: doc.scrollHeight }));
    points = []; deep = 0;
  };
  const hidden = t => t.closest && t.closest('[data-amux-off]');
  const words = t => (t.innerText || t.getAttribute('aria-label') || '').trim().slice(0, 80);
  if (heat) {
    addEventListener('load', reach);
    addEventListener('scroll', reach, { passive: true });
    addEventListener('click', e => {
      if (!e.isTrusted || points.length >= 500 || hidden(e.target)) return;
      // Three quick clicks on one spot is someone clicking a thing that does not work.
      const now = Date.now(); near = near.filter(n => now - n[2] < 1000 && Math.hypot(n[0] - e.pageX, n[1] - e.pageY) < 30).concat([[e.pageX, e.pageY, now]]);
      points.push([+(e.pageX / Math.max(1, doc.scrollWidth)).toFixed(4), Math.round(e.pageY), near.length > 2 ? 1 : 0]);
      if (near.length === 3) capture('$rageclick', { $el_text: words(e.target), $el_tag: e.target.tagName.toLowerCase() });
    }, true);
  }
  let first = true;
  const view = () => {
    if (location.pathname + location.search === at) return;
    sendHeat(); told = {}; at = location.pathname + location.search; was = { $current_url: location.href, $pathname: location.pathname }; reach();
    // Only the first view on a page came from its referrer; the next ones came from it.
    visit(); const p = { title: document.title }; if (fresh) p.$entry = true; else if (!first) { p.$referrer = location.origin; p.$referring_domain = location.host; }
    fresh = first = false; capture('$pageview', p);
  };
  for (const m of ['pushState', 'replaceState']) { const f = history[m]; history[m] = function () { const r = f.apply(this, arguments); setTimeout(view); return r; }; }
  addEventListener('popstate', view);

  // What was clicked, never what was typed. And a click that did nothing.
  if (!off('clicks')) addEventListener('click', e => {
    const t = e.target.closest && e.target.closest('a,button,[role=button],input[type=submit]');
    if (!t || hidden(t)) return;
    capture('$autocapture', { $event_type: 'click', $el_text: words(t), $el_tag: t.tagName.toLowerCase(), $el_href: t.href || undefined, $el_id: t.id || undefined });
    if (t.tagName !== 'BUTTON' || !e.isTrusted || t.type === 'submit') return;
    let did = false; const yes = () => { did = true; }, w = new MutationObserver(yes), from = location.href, y = scrollY;
    w.observe(doc, { childList: true, subtree: true, attributes: true, characterData: true }); addEventListener('blur', yes, { once: true });
    setTimeout(() => { w.disconnect(); removeEventListener('blur', yes); if (!did && location.href === from && scrollY === y) capture('$dead_click', { $el_text: words(t), $el_tag: 'button' }); }, 2500);
  }, true);

  // The id goes along to your other sites, which share no storage with this one.
  const carry = e => {
    const t = e.target.closest && e.target.closest('a[href]'); if (!t || quiet) return;
    try { const u = new URL(t.href); if (!/^https?:$/.test(u.protocol) || !ours(u.host)) return; u.searchParams.set('_amx', get('id') + '.' + visit() + '.' + Math.floor(Date.now() / 1e3).toString(36)); if (/^[\w-]{8,80}$/.test(get('id'))) t.href = u.href; } catch (_) { /* not an address */ }
  };
  addEventListener('mousedown', carry, true); addEventListener('touchstart', carry, { capture: true, passive: true }); addEventListener('keydown', e => { if (e.key === 'Enter') carry(e); }, true);

  // ── Errors ──
  let failed = 0;
  const frames = s => String(s || '').split('\n').map(l => {
    const m = /^\s*at (?:(.+?) \()?(.+?):(\d+):(\d+)\)?$/.exec(l) || /^(.*?)@(.+?):(\d+):(\d+)$/.exec(l);
    return m && { platform: 'web:javascript', function: m[1] || '?', filename: m[2].split('?')[0], lineno: +m[3], colno: +m[4], in_app: !/node_modules|extension:/.test(m[2]) };
  }).filter(Boolean).slice(0, 30).reverse();
  function fail(e, handled, props) {
    if (failed++ >= 10) return;   // one broken loop is one problem, not a flood
    const o = e && typeof e === 'object' ? e : {}, value = String(o.message || e || 'Unknown').slice(0, 500), f = frames(o.stack);
    // A visitor's browser extension is not your site.
    if (f.length && f.every(x => /extension:/.test(x.filename)) || value === 'Script error.' || /^ResizeObserver loop/.test(value)) return;
    capture('$exception', Object.assign({ $exception_list: [{ type: o.name || 'Error', value, mechanism: { handled: !!handled }, stacktrace: { type: 'raw', frames: f } }], $exception_level: 'error' }, props));
  }
  if (!off('errors')) {
    addEventListener('error', e => { if (e.error || e.message) fail(e.error || e.message); });
    addEventListener('unhandledrejection', e => fail(e.reason));
  }

  // ── Speed: how the page loaded and answered, once, when it is left ──
  const speed = {}, start = location.pathname; let sped = false;
  const watch = (type, on, o) => { try { new PerformanceObserver(l => l.getEntries().forEach(on)).observe(Object.assign({ type, buffered: true }, o)); } catch (_) { /* this browser does not measure it */ } };
  if (!off('speed') && window.PerformanceObserver) {
    watch('largest-contentful-paint', e => { speed.LCP = Math.round(e.startTime); });
    watch('paint', e => { if (e.name === 'first-contentful-paint') speed.FCP = Math.round(e.startTime); });
    let win = 0, from = 0, last = 0;
    watch('layout-shift', e => { if (e.hadRecentInput) return; if (e.startTime - last > 1000 || e.startTime - from > 5000) { win = 0; from = e.startTime; } last = e.startTime; win += e.value; speed.CLS = +Math.max(speed.CLS || 0, win).toFixed(4); });
    watch('event', e => { if (e.interactionId) speed.INP = Math.max(speed.INP || 0, e.duration); }, { durationThreshold: 40 });
    const n = performance.getEntriesByType && performance.getEntriesByType('navigation')[0]; if (n) speed.TTFB = Math.round(n.responseStart);
  }
  const sendSpeed = () => {
    if (sped || !speed.FCP) return; sped = true; if (speed.CLS == null) speed.CLS = 0;
    const p = { $pathname: start }; for (const k in speed) p['$web_vitals_' + k + '_value'] = speed[k];
    capture('$web_vitals', p);
  };

  // ── Recordings: only when the project asks, for its share of visits ──
  let film = [], filming = false;
  const cut = async last => {
    if (!film.length) return;
    let tab = ''; try { tab = sessionStorage.getItem('amux_tab') || id(); sessionStorage.setItem('amux_tab', tab); } catch (_) { tab = 'one'; }
    const text = JSON.stringify({ api_key: key, session: visit(), tab, seq: Date.now(), distinct_id: get('id'), url: location.href, events: film.splice(0) });
    let body = text;
    if (!last && window.CompressionStream) try { body = await new Response(new Blob([text]).stream().pipeThrough(new CompressionStream('gzip'))).arrayBuffer(); } catch (_) { body = text; }
    fetch(host + 's/', { method: 'POST', body, credentials: 'omit', keepalive: last && text.length < 6e4 }).then(r => { if (r.status === 403 || r.status === 413) { filming = false; if (stop) stop(); } }, () => {});
  };
  let stop = null;
  const record = percent => {
    // Somebody who asked not to be tracked is not recorded.
    if (off('replay') || quiet || navigator.globalPrivacyControl || !(percent > 0)) return;
    // The whole visit is in or out, on every page of it.
    let n = 0; for (const c of visit()) n = (n * 31 + c.charCodeAt(0)) >>> 0;
    if (n % 1e4 >= percent * 100) return;
    const s = document.createElement('script'); s.async = true; s.src = host + 'r.js';
    s.onload = () => {
      const r = window.rrwebRecord && (window.rrwebRecord.record || window.rrwebRecord); if (typeof r !== 'function') return;
      filming = true; let size = 0;
      stop = r({ emit(e) { if (!filming) return; film.push(e); size += e.type === 2 ? 1e6 : 200; if (size > 2e5) { size = 0; cut(); } }, maskAllInputs: true, blockSelector: '[data-amux-off],.ph-no-capture', maskTextSelector: '[data-amux-mask],[data-private],.ph-mask', sampling: { mousemove: 100, scroll: 200, input: 'last' }, checkoutEveryNms: 3e5, slimDOMOptions: 'all' });
      setInterval(() => cut(), 5000);
    };
    document.head.append(s);
  };

  // ── Surveys ──
  let surveys = [], showing = false, did = new Set();
  const seen = event => { did.add(event); if (surveys.length) setTimeout(offer); };
  const offer = () => {
    if (showing || quiet || document.visibilityState === 'hidden') return;
    const s = surveys.find(s => {
      if (get('sv_' + s.id) || (s.path && !location.pathname.includes(s.path)) || (s.after && !did.has(s.after)) || (s.device && s.device !== (innerWidth < 600 ? 'phone' : 'desktop'))) return false;
      if (Date.now() - (get('sv_last') || 0) < (s.wait_days || 0) * 864e5) return false;
      let n = 0; for (const c of get('id') + s.id) n = (n * 31 + c.charCodeAt(0)) >>> 0; return n % 1e4 < s.percent * 100;
    });
    if (!s) return;
    showing = true; const path = location.pathname;
    setTimeout(() => { if (location.pathname !== path && s.path) { showing = false; return; } ask(s); }, (s.delay || 0) * 1000);
  };
  const ask = s => {
    const box = document.createElement('div'), sh = box.attachShadow({ mode: 'open' }), css = new CSSStyleSheet(), a = {}; let i = 0;
    const mk = (t, p, ...k) => { const e = Object.assign(document.createElement(t), p); e.append(...k); return e; };
    css.replaceSync(':host{all:initial}form{position:fixed;right:16px;bottom:16px;z-index:2147483000;width:min(340px,calc(100vw - 32px));box-sizing:border-box;padding:16px;border-radius:12px;background:#fff;color:#1a1a1a;border:1px solid #ddd;box-shadow:0 8px 30px rgba(0,0,0,.18);font:15px/1.4 system-ui,sans-serif}b{display:block;margin:0 28px 12px 0}button,textarea{font:inherit;color:inherit;border:1px solid #bbb;border-radius:8px;background:#fff;padding:10px;cursor:pointer;min-height:44px;box-sizing:border-box}textarea{width:100%;min-height:80px;cursor:text}.r{display:flex;flex-wrap:wrap;gap:4px}.r button{flex:1 1 32px;padding:0}.c button{display:block;width:100%;margin:0 0 6px;text-align:left}[aria-pressed=true]{background:#1a1a1a;color:#fff}.x{position:absolute;top:4px;right:4px;border:0;width:44px}.e{display:flex;justify-content:space-between;font-size:12px;color:#666;margin-top:6px}.go{margin-top:10px;background:#1a1a1a;color:#fff;width:100%}:focus-visible{outline:2px solid #0a66c2;outline-offset:2px}@media(prefers-color-scheme:dark){form,button,textarea{background:#1e1e1e;color:#f2f2f2;border-color:#555}.go,[aria-pressed=true]{background:#f2f2f2;color:#1a1a1a}.e{color:#aaa}}');
    sh.adoptedStyleSheets = [css];
    const meta = { $survey_id: s.id, $survey_name: s.name }, end = () => { showing = false; box.remove(); };
    const next = v => { a['$survey_response' + (i ? '_' + i : '')] = v; i++; if (i < s.questions.length) return draw(); capture('survey sent', Object.assign({}, meta, a)); f.replaceChildren(mk('b', { textContent: s.thanks || 'Thank you.' })); f.setAttribute('role', 'status'); setTimeout(end, 2500); };
    const f = mk('form', { onsubmit: e => e.preventDefault() }); f.setAttribute('aria-label', s.name);
    const draw = () => {
      const q = s.questions[i], x = mk('button', { type: 'button', className: 'x', textContent: '×', onclick: () => { capture('survey dismissed', meta); end(); } }); x.setAttribute('aria-label', 'Close');
      const body = mk('div', { className: q.kind === 'rating' ? 'r' : 'c' }), more = [];
      if (q.kind === 'rating') { for (let n = 0; n <= 10; n++) body.append(mk('button', { type: 'button', textContent: n, onclick: () => next(n) })); more.push(mk('div', { className: 'e' }, mk('span', { textContent: q.low || '' }), mk('span', { textContent: q.high || '' }))); }
      else if (q.kind === 'choice') q.choices.forEach(c => body.append(mk('button', { type: 'button', textContent: c, onclick: () => next(c) })));
      else if (q.kind === 'many') { const on = new Set(); q.choices.forEach(c => { const b = mk('button', { type: 'button', textContent: c, onclick: () => { if (!on.delete(c)) on.add(c); b.setAttribute('aria-pressed', on.has(c)); } }); b.setAttribute('aria-pressed', 'false'); body.append(b); }); more.push(mk('button', { type: 'button', className: 'go', textContent: 'Send', onclick: () => next([...on]) })); }
      else { const t = mk('textarea', { maxLength: 2000 }); t.setAttribute('aria-label', q.ask); body.append(t); more.push(mk('button', { type: 'button', className: 'go', textContent: 'Send', onclick: () => next(t.value) })); }
      f.replaceChildren(mk('b', { textContent: q.ask }), x, body, ...more);
    };
    box.setAttribute('data-amux-off', ''); draw(); sh.append(f); document.body.append(box);
    put('sv_' + s.id, '1'); put('sv_last', String(Date.now())); capture('survey shown', meta);
  };

  // ── The events a page already sends PostHog, so nothing has to be written twice ──
  const mirror = left => {
    const ph = window.posthog;
    if (!ph || !ph.__loaded || !ph.on) { if (left) setTimeout(() => mirror(left - 1), 500); return; }
    // Use PostHog's id for this browser, so what it hears from your other apps and servers
    // about the same visitor is the same person here.
    const know = () => { const to = ph.get_distinct_id && ph.get_distinct_id(), was = get('id'); if (!to || to === was) return; put('id', String(to)); capture('$join', { $anon_distinct_id: was }); };
    know();
    ph.on('eventCaptured', d => {
      if (!d || !d.event) return;
      const p = d.properties || {};
      if (d.event === '$identify') return api.identify(p.distinct_id || ph.get_distinct_id(), d.$set || p.$set || {});
      if (d.event === '$set') return capture('$set', { $set: d.$set || p.$set || {} });
      if (d.event[0] === '$') return;
      const keep = { $mirrored: 'posthog' }; for (const k in p) if (k[0] !== '$' && k !== 'token' && k !== 'distinct_id' && !/^utm_/.test(k)) keep[k] = p[k];
      capture(d.event, keep);
    });
  };

  document.addEventListener('visibilitychange', () => { if (document.visibilityState === 'hidden') { sendHeat(); sendSpeed(); capture('$pageleave'); flush(); cut(true); } });
  view(); again();
  if (el.dataset.mirror === 'posthog') mirror(120);
  // An app inside amux has no settings of its own to ask for.
  if (!/\/_amux\/t\/$/.test(host) && !quiet) fetch(host + 'c?k=' + encodeURIComponent(key), { credentials: 'omit' }).then(r => r.json()).then(c => { record(c.replay); surveys = c.surveys || []; offer(); }).catch(() => {});
})();
