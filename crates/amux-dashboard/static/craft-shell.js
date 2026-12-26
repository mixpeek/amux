// The shell around a Craft app, on Craft's own origin (api/tools.rs, docs/design/
// external-tools.md "Where an app's page runs"). The dashboard frames this page
// and this page frames the app, because an app talks only to a parent on its own
// origin. Between them pass the craft-web-host messages named here and no others.
//
//   dashboard -> app   open, saved; `run`: one of three file commands
//   app -> dashboard   starting, ready, save, dirty, failed, handoff
//   shell -> dashboard load (has the app's program arrived), result (of a run)
//
// The app shares this page's origin and could change it, so nothing here is a
// safeguard for the dashboard: that is the origin, the policy on every response,
// and the dashboard's own check of each message (_toolMessage in app.js).
(() => {
  const me = document.currentScript, app = me.dataset.app, dashboards = me.dataset.dashboards.split(' ').filter(Boolean);
  if (window.parent === window) { document.body.textContent = 'Open this app from amux.'; return; }
  let from = location.ancestorOrigins && location.ancestorOrigins[0];
  if (!from) { try { from = new URL(document.referrer).origin; } catch (e) { from = ''; } }   // Firefox has no ancestorOrigins
  const home = dashboards.includes(from) ? from : dashboards[0];
  if (!home) return;
  // The server refuses service workers here, so one in control is not amux's doing:
  // no file goes past it (api/tools.rs `serve`).
  const watched = () => !!(navigator.serviceWorker && navigator.serviceWorker.controller);
  const frame = document.createElement('iframe');
  frame.title = app;
  frame.allow = 'clipboard-read; clipboard-write; fullscreen';
  const tell = (kind, fields, transfer) => window.parent.postMessage(Object.assign({}, fields, { type: app + ':' + kind }), home, transfer || []);

  // CSV goes through the app's page API, which only its own origin can call.
  const RUN = ['file.open', 'file.saveBytes', 'file.close'];
  const run = async m => {
    try {
      if (!RUN.includes(m.command)) throw new Error('not a file command');
      const api = frame.contentWindow[app];
      if (!api || typeof api.execute !== 'function') throw new Error('this build has no page API');
      tell('result', { id: m.id, ok: true, value: await api.execute(m.command, m.params) });
    } catch (e) { tell('result', { id: m.id, ok: false, error: String((e && e.message) || e).slice(0, 500) }); }
  };
  const UP = ['starting', 'ready', 'save', 'dirty', 'failed', 'handoff'], DOWN = ['open', 'saved'];
  window.addEventListener('message', ev => {
    const m = ev.data;
    if (!m || typeof m !== 'object' || typeof m.type !== 'string' || !m.type.startsWith(app + ':')) return;
    const kind = m.type.slice(app.length + 1), bytes = m.bytes instanceof ArrayBuffer ? [m.bytes] : [];
    if (ev.source === frame.contentWindow) {
      if (ev.origin === location.origin && UP.includes(kind)) tell(kind, m, bytes);
    } else if (ev.origin === home) {   // by origin: the sender is the dashboard's page, two frames up
      if (watched()) tell(kind === 'run' ? 'result' : 'failed', { id: m.id, ok: false, error: 'amux did not give this app your file: a service worker is running at its address. Clear that address\'s site data in the browser and reload.' });
      else if (kind === 'run') run(m);
      else if (DOWN.includes(kind)) frame.contentWindow.postMessage(m, location.origin, bytes);
    }
  });

  // 'loading', 'failed' (the program did not arrive) or 'loaded', once a second
  // so the dashboard also knows this page is still there.
  const load = () => {
    try {
      const w = frame.contentWindow, d = w.document;
      if (d.readyState !== 'complete' || w.location.href === 'about:blank') return 'loading';
      if (!d.documentElement.innerHTML.includes('.wasm')) return 'loaded';
      const got = w.performance.getEntriesByType('resource').filter(e => /\.wasm(\?|$)/.test(e.name));
      if (!got.length) return 'loading';
      return got.some(e => e.decodedBodySize !== 0) ? 'loaded' : 'failed';
    } catch (e) { return 'loaded'; }
  };
  setInterval(() => tell('load', { state: load() }), 1000);
  tell('load', { state: 'loading' });
  const author = new URLSearchParams(location.search).get('author') || '';
  frame.src = 'index.html?host=parent&save=managed&author=' + encodeURIComponent(author);
  document.body.append(frame);
})();
