// Managing an HTML app: the APIs list and the per-app detail view (overview,
// design (apps-studio.js), API with its gateway (api/page_gateway.rs), logs, metrics, database, users, versions, settings). One module draws
// both places, the Apps tab and a worker's Apps tab, so they cannot drift.
// Loaded by app.js _appsUi() and written against its globals.
window.AmuxApps = (() => {
  const TABS = [['overview', 'Overview'], ['design', 'Design'], ['api', 'API'], ['logs', 'Logs'], ['metrics', 'Metrics'],
    ['database', 'Database'], ['users', 'Users'], ['versions', 'Versions'], ['settings', 'Settings']];
  const RANGES = [[1, 'Last hour'], [24, 'Last 24 hours'], [168, 'Last 7 days'], [720, 'Last 30 days']];
  const HIDDEN_TABLES = ['_amux_meta', 'sqlite_sequence'];
  // Kept by amux in every app's database, so the app's own tables come first.
  const AMUX_TABLES = ['_amux', 'api_calls', 'api_keys', 'asks', 'response_chunks', 'sessions', 'users'];
  const SECRET_COLUMNS = ['password_hash', 'key_hash'];
  const HANDLERS = { worker: 'Worker answers', sql: 'SQL', auth: 'Sign-in', upload: 'Keeps a file', file: 'Gives a file back', proxy: 'Another service' };
  const SIGN_IN = [['POST', '/auth/signup', 'Create an account'], ['POST', '/auth/login', 'Sign in'], ['GET', '/auth/me', 'Who is signed in'], ['GET', '/auth/amux', 'Sign in with an amux account']];
  const views = new Map();   // root element -> its state

  const enc = encodeURIComponent;
  const get = async (path, init) => {
    const r = await fetch(API + path, Object.assign({ _skipOutbox: true, headers: _authHeaders({ 'Content-Type': 'application/json' }) }, init || {}));
    let d = null;
    try { d = await r.json(); } catch (e) { console.warn('[apps] reply is not JSON', path, r.status, e.message); }
    if (!r.ok) throw new Error((d && (d.error || d.detail)) || 'HTTP ' + r.status);
    return d;
  };
  const send = (method, path, body) => get(path, { method, body: body === undefined ? undefined : JSON.stringify(body) });
  const sql = (name, q) => send('POST', '/api/pages/' + enc(name) + '/sql', { sql: q });
  const utc = t => { const ms = Date.parse(/Z|[+-]\d\d:\d\d$/.test(t || '') ? t : t + 'Z'); return Number.isFinite(ms) ? ms : null; };
  const ago = t => { const ms = t && utc(t); return ms ? '<span title="' + esc(new Date(ms).toLocaleString()) + '">' + esc(timeAgo(ms / 1000)) + '</span>' : 'never'; };
  const ms = v => v == null ? '-' : v >= 1000 ? (v / 1000).toFixed(1) + ' s' : v + ' ms';
  const act = (a, label, opts = {}) => '<button type="button" class="btn' + (opts.cls ? ' ' + opts.cls : '') + '" data-ax="' + a + '"'
    + (opts.arg !== undefined ? ' data-arg="' + esc(String(opts.arg)) + '"' : '') + (opts.label ? ' aria-label="' + esc(opts.label) + '"' : '') + '>' + label + '</button>';
  const stat = (n, label) => '<div class="ax-stat"><b>' + n + '</b><span class="ui-help">' + label + '</span></div>';
  const empty = (title, text) => '<div class="ax-empty"><b>' + title + '</b><span class="ui-help">' + text + '</span></div>';
  const section = (title, body, actions = '') => '<section class="ax-section"><div class="ax-section-head"><h3>' + title + '</h3>' + actions + '</div>' + body + '</section>';
  const table = (heads, rows) => '<div class="ax-scroll"><table class="ax-table"><thead><tr>' + heads.map(h => '<th>' + h + '</th>').join('')
    + '</tr></thead><tbody>' + rows.join('') + '</tbody></table></div>';
  const code = s => s == null ? '<span class="ax-code">no status</span>'
    : '<span class="ax-code ' + (s >= 500 ? 'is-err' : s >= 400 ? 'is-warn' : 'is-ok') + '">' + s + '</span>';
  const errors = t => t.calls ? Math.round((t.client_errors + t.server_errors) * 1000 / t.calls) / 10 + '%' : '-';
  const options = (list, on) => list.map(([v, l]) => '<option value="' + esc(String(v)) + '"' + (String(v) === String(on) ? ' selected' : '') + '>' + esc(l) + '</option>').join('');
  const range = v => '<select class="input" data-ax-set="since" aria-label="Time range">' + options(RANGES, v.since) + '</select>';
  const publicLink = name => (_pubLinks || []).find(l => l.kind === 'page' && l.file === name) || null;
  const publicBase = l => _pubAbs((l.url || l.path || '').replace(/\/$/, '')) + '/api';

  // ── Domains: the hostnames a public app is served on ──
  // The same panel for every kind of public link, in its Manage view.
  const DOMAIN_STATE = { active: ['is-ok', 'Live'], setup: ['is-warn', 'Setting up'], dns: ['is-warn', 'Add the DNS record'],
    certificate: ['is-warn', 'Making its certificate'], error: ['is-err', 'Needs attention'], manual: ['', 'Your own proxy'] };
  const domainRow = d => {
    const [cls, label] = DOMAIN_STATE[d.status] || ['', 'Checking'];
    const wait = ['setup', 'dns', 'certificate', 'error'].includes(d.status);
    return '<div class="ax-domain"><div class="ax-line"><span class="ax-grow">' + (d.status === 'active' ? '<a href="' + esc(d.url) + '" target="_blank" rel="noopener"><b>' + esc(d.host) + '</b></a>' : '<b>' + esc(d.host) + '</b>')
      + '<span class="ui-help"><span class="ax-code ' + cls + '">' + label + '</span>' + (d.primary ? ' &middot; Main domain' : '') + '</span></span>'
      + (wait ? act('domcheck', 'Check now', { arg: d.host, label: 'Check ' + d.host + ' now' }) : '')
      + (d.primary ? '' : act('dommain', 'Make main', { arg: d.host, label: 'Make ' + d.host + ' the main domain' }))
      + act('domdel', 'Remove', { cls: 'danger', arg: d.host, label: 'Remove ' + d.host }) + '</div>'
      + ((d.records || []).length && d.status !== 'active' ? '<p class="ui-help">Add this record where ' + esc(d.host.split('.').slice(-2).join('.')) + '\'s DNS is managed. On Cloudflare, set it to DNS only. It is usually live within a few minutes.</p>'
        + d.records.map(r => '<dl class="ax-record"><div><dt>Type</dt><dd>' + esc(r.type) + '</dd></div><div><dt>Name</dt><dd><code>' + esc(r.name) + '</code>' + act('copy', 'Copy', { arg: r.name, label: 'Copy the name' }) + '</dd></div><div><dt>Points to</dt><dd><code>' + esc(r.value) + '</code>' + act('copy', 'Copy', { arg: r.value, label: 'Copy where it points' }) + '</dd></div></dl>').join('') : '')
      + (d.detail && d.status !== 'active' && d.status !== 'setup' ? '<p class="ui-help">' + esc(d.detail) + '</p>' : '') + '</div>';
  };
  async function domains(l) {
    if (!l || l.pending) return section('Domains', '<p class="ui-help">Make the app public first. Then it can have an address of its own, such as app.example.com.' + (l && (l.domains_requested || []).length ? ' Its worker asks for ' + esc(l.domains_requested.join(', ')) + ', which approving the app adds.' : '') + '</p>');
    const d = await get('/api/page-links/' + enc(l.id) + '/domains'), live = d.domains.some(x => x.status === 'active');
    const folder = l.kind === 'file' && !/\.[^/]+$/.test(l.file || ''), ends = (_pubLinks || []).filter(x => x.kind === 'endpoint' && !x.pending);
    const check = (k, on, text, off) => '<label class="ax-check"><input type="checkbox" data-ax-site="' + k + '"' + (on ? ' checked' : '') + (off ? ' disabled' : '') + '> <span>' + text + '</span></label>';
    return section('Domains', d.domains.map(domainRow).join('')
      + d.requested.map(h => '<div class="ax-domain"><div class="ax-line"><span class="ax-grow"><b>' + esc(h) + '</b><span class="ui-help"><span class="ax-code is-warn">Not added yet</span> &middot; asked for by the worker</span></span>'
        + act('domadd', 'Add', { arg: h, label: 'Add ' + h }) + act('domdel', 'Decline', { cls: 'danger', arg: h, label: 'Decline ' + h }) + '</div></div>').join('')
      + '<form class="ax-line" data-ax-form="domadd"><input class="input ax-grow" name="host" placeholder="' + esc(d.suffix ? 'name.' + d.suffix + ' or app.example.com' : 'app.example.com') + '" aria-label="Domain" autocapitalize="none" autocomplete="off" spellcheck="false" inputmode="url">'
        + '<button type="submit" class="btn primary">Add domain</button></form>'
      + '<p class="ui-help">' + (d.suffix ? 'A name ending in .' + esc(d.suffix) + ' needs nothing else from you. ' : '') + 'Use a domain you own by adding the one DNS record shown here.</p>'
      + (l.kind === 'file' || l.kind === 'app' ? '<div class="ax-line"><span class="ax-grow">' + check('analytics', l.analytics, 'Count visits in Analytics, with no cookies') + '</span>' + (l.analytics ? act('analytics', 'Open analytics', { arg: l.analytics_app }) : '') + '</div>' : '')
      + check('domains_only', d.domains_only, 'Send people who open the amux link to the domain', !live)
      + (folder ? check('locked', l.locked, 'Keep search engines and outside content out of this site')
        + (ends.length ? '<label class="ui-field">Visits and questions go to<select class="input" data-ax-site="visitors">' + options([['', 'Nobody'], ...ends.map(e => [e.id, (e.title || e.id) + ' (' + ((e.endpoint || {}).worker || '') + ')'])], l.visitors) + '</select></label>' : '') : ''));
  }
  const redraw = root => { const v = views.get(root); return v && show(root, v.tab); };
  // While a domain is on its way, look again, so "Live" shows up by itself.
  function watch(root) {
    const v = views.get(root);
    if (!v || !root.querySelector('.ax-domain .is-warn') || v.watching) return;
    v.watching = setTimeout(() => {
      v.watching = 0;
      if (views.get(root) !== v || !root.offsetParent || !root.querySelector('.ax-domain')) return;
      if (root.contains(document.activeElement) && /INPUT|SELECT/.test(document.activeElement.tagName)) return watch(root);
      redraw(root);
    }, 8000);
  }
  const linkOf = v => v.link || (publicLink(v.name) || {}).id;
  const person = (what, method, path, body) => _pubAsPerson(what, () => send(method, path, body));

  // ── The APIs list: one row per app that answers requests ──
  async function apis(box, worker) {
    box.innerHTML = '<div class="ui-help">Loading…</div>';
    let list, traffic, links;
    try {
      [list, traffic, links] = await Promise.all([get('/api/page-api'), get('/api/page-api/metrics?since_h=24'), get('/api/page-links')]);
    } catch (e) { box.innerHTML = '<div class="ui-error">APIs could not be loaded: ' + esc(e.message) + '</div>'; return 0; }
    _pubLinks = links.links || _pubLinks;
    const seen = Object.fromEntries((traffic.pages || []).map(t => [t.name, t]));
    const apps = (list.pages || []).filter(p => p.route_count && (!worker || p.worker === worker));
    const ends = (links.links || []).filter(l => l.kind === 'endpoint' && (!worker || (l.endpoint || {}).worker === worker || _pubWorker(l) === worker));
    const rows = apps.map(p => {
      const t = seen[p.name] || { calls: 0 }, l = publicLink(p.name);
      return '<tr class="ax-row" tabindex="0" data-ax="open" data-arg="' + esc(p.name) + '" data-tab="api" data-search="' + esc((p.title + ' ' + p.name + ' ' + p.worker).toLowerCase()) + '">'
        + '<td><b>' + esc(p.title) + '</b><span class="ui-help">/pages/' + esc(p.name) + '/api</span></td>'
        + '<td><span class="pub-chip">' + esc(p.worker) + '</span></td><td>' + p.route_count + '</td><td>' + t.calls + '</td><td>' + errors(t) + '</td><td>' + ms(t.p95_ms) + '</td>'
        + '<td>' + (!l ? 'Only you' : l.pending ? '<span class="pub-status pub-status-wait">Waiting on you</span>' : 'Public') + '</td></tr>';
    });
    box.innerHTML = (rows.length ? table(['App', 'Worker', 'Routes', 'Requests, 24 h', 'Errors', 'p95', 'Who can call it'], rows) : '')
      + (ends.length ? section('Worker endpoints', ends.map(_pubEndpointRow).join('')) : '')
      + (rows.length || ends.length ? '' : empty('No APIs yet', 'Ask an app\'s worker to add API routes, or add them from the app\'s Manage view.'));
    return apps.length + ends.length;
  }

  // ── Detail ──
  // `name` is an HTML app, or @<id> for any other link: an app on a port, a site, an endpoint.
  function open(root, name, tab = 'overview', onClose) {
    stopLive(root);
    const link = name[0] === '@' ? name.slice(1) : '', tabs = link ? [] : TABS;
    if (link) tab = 'link';
    const v = { name, link, tab, since: 24, method: '', status: '', q: '', live: false, table: '', onClose, gen: 0 };
    views.set(root, v);
    root.innerHTML = '<div class="ax-head">' + act('close', '&lsaquo; Apps', { label: 'Back to apps' })
      + '<div class="ax-title"><b data-ax-title>' + esc(name) + '</b><span class="ui-help" data-ax-sub></span></div>' + act('launch', 'Open app', { cls: 'primary' }) + '</div>'
      + '<div class="ax-tabs" role="tablist" aria-label="Manage ' + esc(name) + '"' + (link ? ' hidden' : '') + '>' + tabs.map(([k, l]) => '<button type="button" role="tab" data-ax="tab" data-arg="' + k + '">' + l + '</button>').join('') + '</div>'
      + '<div class="ax-body" role="tabpanel" data-ax-body></div>';
    if (!root._axBound) { root._axBound = true; bind(root); }
    return show(root, tab);
  }
  function close(root) {
    const v = views.get(root);
    leave(root);
    if (v && v.onClose) v.onClose();
    _syncUrlHash();
  }
  // The view was closed around it: forget it, without calling back.
  function leave(root) { stopLive(root); const v = views.get(root); if (v && v.studio) v.studio.leave(); views.delete(root); root.innerHTML = ''; }
  function stopLive(root) { const v = views.get(root); if (v && v.timer) { clearInterval(v.timer); v.timer = 0; } }

  async function show(root, tab) {
    const v = views.get(root);
    if (!v) return;
    if (tab !== 'logs') { stopLive(root); v.live = false; }
    if (v.studio) { v.studio.leave(); v.studio = null; }
    v.tab = tab;
    _syncUrlHash();
    const gen = ++v.gen, body = root.querySelector('[data-ax-body]');
    root.querySelectorAll('[role="tab"]').forEach(t => { const on = t.dataset.arg === tab; t.classList.toggle('active', on); t.setAttribute('aria-selected', on); });
    body.innerHTML = '<div class="ui-help">Loading…</div>';
    let html;
    try {
      const [app, links] = await Promise.all([v.link ? null : get('/api/pages/' + enc(v.name)), get('/api/page-links')]);
      _pubLinks = links.links || _pubLinks;
      if (v.link && !_pubLinks.some(l => l.id === v.link)) return close(root);
      const l = v.link && _pubLinks.find(x => x.id === v.link);
      v.app = app || { title: _pubName(l), worker: _pubWorker(l) || 'No worker' };
      root.querySelector('[data-ax-title]').textContent = v.app.title || v.name;
      root.querySelector('[data-ax-sub]').innerHTML = '<span class="pub-chip">' + esc(v.app.worker) + '</span> ' + (l ? esc(l.file || (l.port ? 'port ' + l.port : 'endpoint')) : '/pages/' + esc(v.name)) + ' &middot; ' + audience(l || publicLink(v.name));
      _navSoon();
      html = await draw[tab](v);
    } catch (e) { html = '<div class="ui-error">Could not be loaded: ' + esc(e.message) + '</div>'; }
    if (views.get(root) === v && v.gen === gen) {
      body.innerHTML = html; watch(root);
      const box = body.querySelector('[data-ax-studio]');
      if (box) v.studio = window.AmuxStudio.mount(box, v.name);
    }
  }
  const audience = l => !l ? 'Only you' : l.pending ? 'Waiting for your approval to be public' : 'Anyone with the link';

  const callRow = c => '<tr class="ax-row" tabindex="0" data-ax="call" data-arg="' + c.id + '"><td>' + ago(c.responded_at) + '</td><td>' + code(c.status) + '</td><td><b>' + esc(c.method)
    + '</b> <code>/' + esc(String(c.path).replace(/^\//, '')) + '</code></td><td>' + ms(c.duration_ms) + '</td><td>' + esc(c.caller || '') + '</td></tr>';
  const CALL_HEADS = ['When', 'Status', 'Request', 'Took', 'Caller'];
  const callsPath = (v, extra = '') => '/api/page-api/calls?page=' + enc(v.name) + '&limit=50&since_h=' + v.since + (v.method ? '&method=' + v.method : '')
    + (v.status ? '&status=' + v.status : '') + (v.q ? '&q=' + enc(v.q) : '') + extra;

  // Studio loads the first time a Design tab opens.
  let studioLoading = null;
  function studio() {
    if (window.AmuxStudio) return Promise.resolve(window.AmuxStudio);
    return studioLoading = studioLoading || new Promise((resolve, reject) => {
      const s = document.createElement('script');
      s.src = '/apps-studio.js';
      s.onload = () => resolve(window.AmuxStudio);
      s.onerror = () => { studioLoading = null; s.remove(); reject(new Error('apps-studio.js did not load')); };
      document.head.appendChild(s);
    });
  }

  // ── Gateway: policies on an API, and routes answered by another service ──
  const routeName = r => r.method + ' ' + r.path;
  const policy = (g, name) => g.catalog.find(c => c.name === name) || { title: name, fields: [] };
  // Every policy with where it sits: `at` is '' for every route, or the route's place in the list.
  const policies = r => (r.plugins || []).map((p, i) => ({ p, i, at: '' })).concat(...r.routes.map((x, n) => (x.plugins || []).map((p, i) => ({ p, i, at: n }))));
  const scopeOf = (r, k, x) => (x.at === '' ? 'Every route' : routeName(r.routes[x.at])) + (x.p.key ? ', key ' + ((k.keys.find(y => y.id === x.p.key) || {}).name || x.p.key) : '');
  function told(g, p) {
    const c = p.config || {};
    return policy(g, p.name).fields.map(f => {
      const val = c[f.key];
      if (val == null || val === '' || (Array.isArray(val) && !val.length)) return '';
      const shown = f.type === 'select' ? (f.options.find(o => o[0] === val) || [0, val])[1] : f.type === 'bool' ? (val ? 'yes' : 'no') : f.key === 'add_headers' ? val.map(h => h.split(':')[0]).join(', ') : Array.isArray(val) ? val.join(', ') : val;
      return f.label + ': ' + shown;
    }).filter(Boolean).join(' · ') || 'As set by default';
  }
  function gateway(r, k, g) {
    const c = g.counts, list = policies(r);
    const did = [['rate-limiting', 'over the limit'], ['ip-restriction', 'from a blocked address'], ['request-termination', 'turned away'], ['cache-hit', 'answered from the cache'], ['upstream-failed', 'service did not answer'], ['misconfigured', 'policy unreadable']].filter(([n]) => c[n]);
    return section('Policies', (list.length ? table(['Policy', 'Applies to', 'Settings', 'State', ''], list.map((x, n) => '<tr><td><b>' + esc(policy(g, x.p.name).title) + '</b></td><td>' + esc(scopeOf(r, k, x)) + '</td><td>' + esc(told(g, x.p)) + '</td><td>' + (x.p.enabled === false ? 'Off' : 'On') + '</td><td class="ax-end">'
        + act('polflip', x.p.enabled === false ? 'Turn on' : 'Turn off', { arg: n, label: (x.p.enabled === false ? 'Turn on ' : 'Turn off ') + policy(g, x.p.name).title }) + act('poledit', 'Edit', { arg: n, label: 'Edit ' + policy(g, x.p.name).title }) + act('poldel', 'Remove', { cls: 'danger', arg: n, label: 'Remove ' + policy(g, x.p.name).title }) + '</td></tr>'))
        : empty('No policies', 'Limit how often it is called, cache answers, block addresses, or change requests, for every route, one route or one key.'))
      + (did.length ? '<p class="ui-help">Since the server started: ' + did.map(([n, l]) => c[n] + ' ' + l).join(' &middot; ') + '</p>' : ''), (g.cached ? act('uncache', 'Clear ' + g.cached + ' cached') : '') + act('poledit', 'Add policy', { arg: '' }))
      + (g.targets.length ? section('Services behind it', table(['Route', 'Address', 'State'], g.targets.map(t => '<tr><td><code>' + esc(t.route) + '</code></td><td>' + esc(t.url) + '</td><td>' + (t.out_for_s ? '<span class="ax-code is-err">Left alone for ' + t.out_for_s + ' s</span>' : t.failures ? '<span class="ax-code is-warn">' + t.failures + ' failed in a row</span>' : '<span class="ax-code is-ok">In use</span>') + '</td></tr>'))) : '');
  }
  const loadApi = v => Promise.all([get('/api/page-api/' + enc(v.name) + '/routes'), get('/api/page-api/' + enc(v.name) + '/api-keys'), get('/api/page-api/' + enc(v.name) + '/gateway')]);
  const saveApi = (v, r) => send('PUT', '/api/page-api/' + enc(v.name) + '/routes', { routes: r.routes, plugins: r.plugins || [] });
  const lines = s => s.split('\n').map(x => x.trim()).filter(Boolean);
  const inForm = k => document.getElementById('modal-msg').querySelector('[data-gw="' + k + '"]');
  const labeled = (label, inner, help) => '<label class="ui-field">' + label + inner + (help ? '<span class="ui-help">' + help + '</span>' : '') + '</label>';
  function policyFields(g, name, c) {
    const p = policy(g, name);
    return '<p class="ui-help">' + esc(p.help) + '</p>' + p.fields.map(f => {
      const val = c && f.key in c ? c[f.key] : c ? (f.type === 'number' ? null : f.default) : f.default, a = ' data-gw="f:' + f.key + '"';
      if (f.type === 'bool') return '<label class="ax-check"><input type="checkbox"' + a + (val ? ' checked' : '') + '> ' + esc(f.label) + '</label>';
      return labeled(esc(f.label), f.type === 'select' ? '<select class="input"' + a + '>' + options(f.options, val) + '</select>'
        : f.type === 'list' ? '<textarea class="input" rows="2"' + a + '>' + esc((val || []).join('\n')) + '</textarea>'
        : '<input class="input"' + (f.type === 'number' ? ' type="number" min="1"' : '') + a + ' value="' + esc(String(val == null ? '' : val)) + '">', esc(f.help));
    }).join('');
  }

  const draw = {
    async design() { await studio(); return '<div data-ax-studio></div>'; },
    async link(v) {
      const l = _pubLinks.find(x => x.id === v.link), at = _pubAbs(_pubAddr(l));
      return section('Address', '<div class="ax-line"><code class="ax-grow">' + esc(at) + '</code>' + act('copy', 'Copy', { arg: at }) + '</div>'
          + (l.running === false ? '<p class="ui-help">Not running: nothing answers on port ' + esc(String(l.port)) + '.</p>' : ''))
        + await domains(l)
        + section('Worker', '<div class="ax-line"><span class="ax-grow"><span class="pub-chip">' + esc(v.app.worker) + '</span></span>' + act('assign', _pubWorker(l) ? 'Change worker' : 'Assign worker') + (_pubWorker(l) ? act('worker', 'Open worker') : '') + '</div>')
        + (l.port > 0 ? section('Repository', '<div class="ax-line"><span class="ax-grow ui-help">Release this app from a git repository, checked on this server.</span>' + act('repo', 'Repository and releases') + '</div>') : '')
        + section('Turn off', '<div class="ax-line"><span class="ax-grow ui-help">Nobody can open it any more, here or at its domains. What it serves stays on this machine.</span>' + act('unpublish', 'Turn off', { cls: 'danger', arg: l.id }) + '</div>');
    },
    async overview(v) {
      const [parts, m, calls, routes, users, asks] = await Promise.all([get('/api/page-api/' + enc(v.name) + '/parts'),
        get('/api/page-api/metrics?since_h=24&page=' + enc(v.name)), get('/api/page-api/calls?limit=5&page=' + enc(v.name)),
        get('/api/page-api/' + enc(v.name) + '/routes'), get('/api/page-api/' + enc(v.name) + '/users'),
        sql(v.name, "SELECT COUNT(*) AS n FROM asks WHERE status='new'").catch(() => null)]);
      const t = m.total;
      return (v.app.description ? '<p class="ax-desc">' + esc(v.app.description) + '</p>' : '')
        + '<div class="ax-stats">' + stat(t.calls, 'requests, 24 h') + stat(errors(t), 'errors, 24 h') + stat(ms(t.p95_ms), 'p95 response')
        + stat(routes.routes.length, 'API routes') + stat(users.enabled ? users.n_considered : '-', 'users')
        + stat(asks && asks.rows[0] ? asks.rows[0].n : '-', 'asks with the worker') + '</div>'
        + section('Parts', partsList(v, parts))
        + section('Latest requests', calls.calls.length ? table(CALL_HEADS, calls.calls.map(callRow)) : empty('No requests yet', 'Requests to this app\'s API show here.'), act('tab', 'All logs', { arg: 'logs' }))
        + '<p class="ui-help">HTML changed ' + ago(v.app.updated_at) + ' &middot; data changed ' + ago(v.app.data_updated_at) + '</p>';
    },
    async api(v) {
      const [r, k, g] = await loadApi(v);
      const l = publicLink(v.name), base = l && !l.pending ? publicBase(l) : location.origin + '/pages/' + v.name + '/api';
      const who = x => x.user_auth ? 'Signed-in user' : x.auth_required ? 'API key' : 'Open';
      return section('Address', '<div class="ax-line"><code class="ax-grow">' + esc(base) + '</code>' + act('copy', 'Copy', { arg: base }) + '</div>'
          + (l && !l.pending ? '' : '<p class="ui-help">Only you can call it, signed in. Make the app public in Settings for outside callers.</p>'))
        + section('Routes', r.routes.length ? table(['Method', 'Path', 'Answered by', 'Who can call it', 'What it does', ''], r.routes.map((x, n) => '<tr><td><b>' + esc(x.method) + '</b></td><td><code>' + esc(x.path)
          + '</code></td><td>' + esc(HANDLERS[x.handler] || x.handler) + '</td><td>' + who(x) + '</td><td>' + esc(x.description || '') + '</td><td class="ax-end">' + act('try', 'Try', { arg: n, label: 'Try ' + routeName(x) }) + act('route', 'Edit', { arg: n, label: 'Edit ' + routeName(x) }) + '</td></tr>'))
          : empty('No API routes', 'Ask the worker to add some, or add one here: from the app\'s own data, or from another service.'), act('route', 'Add route', { arg: '' }) + act('routes', 'Edit as JSON') + (r.routes.length ? act('openapi', 'Copy OpenAPI') : ''))
        + gateway(r, k, g)
        + section('API keys', k.keys.length ? table(['Name', 'Created', 'Last used', ''], k.keys.map(x => '<tr><td><b>' + esc(x.name) + '</b></td><td>' + ago(x.created_at) + '</td><td>' + ago(x.last_used_at) + '</td><td class="ax-end">'
          + (x.revoked_at ? '<span class="ui-help">Revoked ' + ago(x.revoked_at) + '</span>' : act('revoke', 'Revoke', { cls: 'danger', arg: x.id, label: 'Revoke ' + x.name })) + '</td></tr>'))
          : empty('No keys', 'A caller outside amux sends a key as Authorization: Bearer.'), act('newkey', 'Create key'));
    },
    async logs(v) {
      const d = await get(callsPath(v));
      v.last = d.calls.length ? d.calls[d.calls.length - 1].id : 0;
      return '<div class="ax-filters">' + '<input class="input" type="search" data-ax-set="q" placeholder="Part of the path" aria-label="Part of the path" value="' + esc(v.q) + '">'
        + '<select class="input" data-ax-set="status" aria-label="Status">' + options([['', 'Any status'], ['2xx', '2xx'], ['4xx', '4xx'], ['5xx', '5xx']], v.status) + '</select>'
        + '<select class="input" data-ax-set="method" aria-label="Method">' + options([['', 'Any method'], ...['GET', 'POST', 'PUT', 'PATCH', 'DELETE'].map(x => [x, x])], v.method) + '</select>' + range(v)
        + '<button type="button" class="btn" data-ax="live" aria-pressed="' + v.live + '">Live</button></div>'
        + (d.calls.length ? table(CALL_HEADS, d.calls.map(callRow)) + (d.calls.length === 50 ? act('older', 'Load older') : '')
          : empty('No requests match', 'Requests refused before they reach a route (no key, unknown path, a policy) are not logged here.'));
    },
    async metrics(v) {
      const m = await get('/api/page-api/metrics?page=' + enc(v.name) + '&since_h=' + v.since), t = m.total;
      const top = Math.max(1, ...m.buckets.map(b => b.calls)), step = v.since * 3600e3 / m.buckets.length, start = Date.now() - v.since * 3600e3;
      const bars = m.buckets.map((b, i) => {
        const bad = b.client_errors + b.server_errors, tip = new Date(start + i * step).toLocaleString([], { month: 'short', day: 'numeric', hour: 'numeric', minute: '2-digit' }) + ': ' + b.calls + ' requests, ' + bad + ' errors';
        const all = b.calls * 100 / top, err = bad * 100 / top;
        return '<svg class="ax-bar" viewBox="0 0 1 100" preserveAspectRatio="none"><title>' + esc(tip) + '</title><rect width="1" height="100" fill="none" pointer-events="all"></rect><rect class="ax-ok" width="1" y="' + (100 - all) + '" height="' + all + '"></rect><rect class="is-err" width="1" y="' + (100 - all) + '" height="' + err + '"></rect></svg>';
      }).join('');
      return '<div class="ax-filters">' + range(v) + '</div><div class="ax-stats">' + stat(t.calls, 'requests') + stat(errors(t), 'errors') + stat(t.server_errors, 'server errors') + stat(ms(t.p50_ms), 'p50 response') + stat(ms(t.p95_ms), 'p95 response') + '</div>'
        + (t.calls ? section('Requests over time', '<div class="ax-chart" role="img" aria-label="' + t.calls + ' requests, ' + (t.client_errors + t.server_errors) + ' of them errors">' + bars + '</div><p class="ui-help"><span class="ax-key"></span> answered &nbsp; <span class="ax-key is-err"></span> errors &middot; tallest bar ' + top + '</p>')
          + section('By route', table(['Request', 'Requests', 'Errors', 'p50', 'p95'], m.routes.map(x => '<tr><td><code>' + esc(x.name) + '</code></td><td>' + x.calls + '</td><td>' + errors(x) + '</td><td>' + ms(x.p50_ms) + '</td><td>' + ms(x.p95_ms) + '</td></tr>')))
          : empty('No requests in this time', 'Pick a longer range, or call the API.'))
        + (m.truncated ? '<p class="ui-help">Counted over the newest ' + m.n_considered + ' requests only.</p>' : '')
        + (t.no_status ? '<p class="ui-help">' + t.no_status + ' older requests were saved without a status, so they are not counted as errors.</p>' : '');
    },
    async database(v) {
      const names = (await sql(v.name, "SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")).rows.map(r => r.name).filter(n => !HIDDEN_TABLES.includes(n))
        .sort((a, b) => AMUX_TABLES.includes(a) - AMUX_TABLES.includes(b));
      if (!names.includes(v.table)) v.table = names[0] || '';
      const quoted = '"' + v.table.replace(/"/g, '""') + '"';
      const [rows, count] = v.table ? await Promise.all([sql(v.name, 'SELECT * FROM ' + quoted + ' ORDER BY rowid DESC LIMIT 100').catch(() => sql(v.name, 'SELECT * FROM ' + quoted + ' LIMIT 100')), sql(v.name, 'SELECT COUNT(*) AS n FROM ' + quoted)]) : [null, null];
      return (names.length ? '<div class="ax-filters"><select class="input" data-ax-set="table" aria-label="Table">' + options(names.map(n => [n, n]), v.table) + '</select><span class="ui-help">' + count.rows[0].n + ' rows' + (count.rows[0].n > 100 ? ', newest 100 shown' : '') + '</span></div>' + grid(rows)
        : empty('No tables yet', 'The app\'s worker creates the tables it needs.'))
        + section('Run SQL', '<textarea class="input ax-sql" data-ax-sql rows="3" spellcheck="false" aria-label="SQL" placeholder="SELECT ..."></textarea><div class="ax-line">' + act('runsql', 'Run') + '</div><div data-ax-sqlout></div>');
    },
    async users(v) {
      const d = await get('/api/page-api/' + enc(v.name) + '/users');
      const r = await get('/api/page-api/' + enc(v.name) + '/routes'), on = r.routes.some(x => x.handler === 'auth');
      if (!on && !d.users.length) return empty('This app has no sign-in', 'Turn it on and people can make an account in this app, or use their account on this amux. Users are kept in the app\'s own database.') + act('signinon', 'Turn on sign-in', { cls: 'primary' });
      if (!d.users.length) return empty('Nobody has signed up yet', 'People who sign up to this app show here.');
      return '<p class="ui-help">' + d.n_considered + ' user' + (d.n_considered === 1 ? '' : 's') + (d.n_considered > d.users.length ? ', newest ' + d.users.length + ' shown' : '') + '. Changes apply to their next request.</p>'
        + '<div class="ax-users">' + table(['User', 'Role', 'Joined', 'Last sign-in', ''], d.users.map(u => '<tr><td><b>' + esc(u.email) + '</b><span class="ui-help">' + esc(u.name || '') + (u.blocked_at ? ' <span class="ax-code is-err">Blocked</span>' : '') + '</span></td><td>' + act('role', esc(u.role), { arg: u.id, label: 'Change role of ' + u.email }) + '</td><td data-label="Joined">' + ago(u.created_at) + '</td><td data-label="Last sign-in">' + ago(u.last_sign_in_at) + '</td><td class="ax-end">'
          + act('signout', 'Sign out', { arg: u.id, label: 'Sign out ' + u.email }) + act(u.blocked_at ? 'unblock' : 'block', u.blocked_at ? 'Unblock' : 'Block', { arg: u.id, label: (u.blocked_at ? 'Unblock ' : 'Block ') + u.email })
          + act('deluser', 'Delete', { cls: 'danger', arg: u.id, label: 'Delete ' + u.email }) + '</td></tr>')) + '</div>';
    },
    async versions(v) {
      const d = await get('/api/pages/' + enc(v.name) + '/snapshots');
      const why = { 'before-asks': 'Before the worker answered', 'before-html-edit': 'Before an HTML edit', 'before-publish': 'Before Design published', 'before-restore': 'Before a restore', 'before-part': 'Before a part was added', manual: 'Saved by hand' };
      const at = ts => { const m = /^(\d{4})(\d\d)(\d\d)T(\d\d)(\d\d)(\d\d)/.exec(ts); return m ? new Date(Date.UTC(+m[1], m[2] - 1, +m[3], +m[4], +m[5], +m[6])).toLocaleString() : ts; };
      return section('Versions', '<p class="ui-help">Restoring brings back the app\'s HTML and data. The current state is saved first, so a restore can be undone.</p>'
        + (d.snapshots.length ? table(['Saved', 'Why', ''], d.snapshots.map(s => '<tr><td>' + esc(at(s.ts)) + '</td><td>' + esc(why[s.reason] || s.reason) + '</td><td class="ax-end">' + act('restore', 'Restore', { arg: s.id }) + '</td></tr>')) : empty('No versions yet', 'amux saves one before each delivery to the worker.')), act('snapshot', 'Save a version now'));
    },
    async settings(v) {
      const [r, site] = await Promise.all([get('/api/page-api/' + enc(v.name) + '/routes'), get('/api/page-api/' + enc(v.name) + '/site')]), l = publicLink(v.name);
      const vis = !l ? act('publish', 'Make public') : l.pending ? act('approve', 'Approve', { cls: 'primary', arg: l.id }) + act('unpublish', 'Decline', { cls: 'danger', arg: l.id })
        : act('copy', 'Copy link', { arg: _pubAbs(_pubAddr(l)) }) + act('unpublish', 'Turn off', { cls: 'danger', arg: l.id });
      const field = (k, label, val, help) => '<label class="ui-field">' + label + '<input class="input" data-ax-cfg="' + k + '" value="' + esc(String(val == null ? '' : val)) + '" autocomplete="off"><span class="ui-help">' + help + '</span></label>';
      return section('Who can open it', '<div class="ax-line"><span class="ax-grow">' + audience(l) + '</span>' + vis + '</div>')
        + await domains(l)
        + section('Embed', (l && !l.pending ? '<p class="ui-help">Paste this where the app should show on another website.</p><pre class="ax-embed">' + esc(embedCode(v, l)) + '</pre>' + act('copy', 'Copy code', { arg: embedCode(v, l) }) : '<p class="ui-help">Make the app public first, then its code is here.</p>')
          + '<label class="ui-field">Websites that may show it<input class="input" data-ax-embed value="' + esc(site.embed ? site.embed.join(', ') || 'none' : '') + '" autocomplete="off"><span class="ui-help">Comma-separated, such as https://example.com. Empty means any website. Write none to turn embedding off.</span></label>' + act('saveembed', 'Save websites'))
        + section('Analytics', '<div class="ax-line"><span class="ax-grow ui-help">' + (site.analytics ? 'Visits to the public page are counted, with no cookies.' : 'Visits are not counted.') + '</span>' + (site.analytics ? act('analytics', 'Open analytics') : '') + act('counting', site.analytics ? 'Stop counting' : 'Count visits', { arg: site.analytics ? 'off' : 'on' }) + '</div>')
        + section('Worker', '<div class="ax-line"><span class="ax-grow"><span class="pub-chip">' + esc(v.app.worker) + '</span> builds this app and answers its API.</span>' + act('worker', 'Open worker') + '</div>')
        + section('Repository', '<div class="ax-line"><span class="ax-grow ui-help">Release this app from a git repository, checked on this server.</span>' + act('repo', 'Repository and releases') + '</div>')
        + section('API limits', '<div class="ax-form">' + field('rate_limit_rpm', 'Requests a minute, per key', r.rate_limit_rpm, 'Empty means 600 for the public. 0 means no limit.')
          + field('timeout_secs', 'Seconds to wait for the worker', r.timeout_secs, 'Empty means 30. The most is 120.') + field('max_body_bytes', 'Largest request, in bytes', r.max_body_bytes, 'Empty means 1048576 (1 MB).')
          + field('cors_origins', 'Websites that may call it', (r.cors_origins || []).join(', '), 'Comma-separated origins, such as https://example.com. Empty means none.') + '</div>' + act('savecfg', 'Save', { cls: 'primary' }))
        + section('Delete this app', '<div class="ax-line"><span class="ax-grow ui-help">Its HTML and data move to the trash folder. Its worker stays.</span>' + act('delapp', 'Delete app', { cls: 'danger' }) + '</div>');
    },
  };
  // What the app is built from. Each part is added in one press and is ordinary routes and tables after.
  function partsList(v, p) {
    const l = publicLink(v.name), row = (icon, name, about, on, button) => '<div class="ax-line ax-part"><span class="ax-part-ico" aria-hidden="true">' + _icon(icon) + '</span><span class="ax-grow"><b>' + name + '</b><span class="ui-help">' + about + '</span></span>'
      + (on ? '<span class="ax-code is-ok">On</span>' : '') + button + '</div>';
    const names = p.tables.map(t => esc(t.name) + (t.api ? '' : ' (no API)')).join(', ');
    return row('table-2', 'Database and API', names || 'Store records, with an API to read and change them', !!p.tables.length, act('addtable', 'Add table'))
      + row('users', 'Sign-in', 'Accounts for this app, or people\'s amux accounts', p.sign_in, p.sign_in ? act('tab', 'Users', { arg: 'users', label: 'Open users' }) : act('addpart', 'Add', { arg: 'sign-in', label: 'Add sign-in' }))
      + row('image', 'Files', 'Photos and PDFs people send', p.files, p.files ? '' : act('addpart', 'Add', { arg: 'files', label: 'Add files' }))
      + row('sparkles', 'AI answers', 'Questions the app\'s worker answers', p.ask, p.ask ? '' : act('addpart', 'Add', { arg: 'ask', label: 'Add AI answers' }))
      + row('chart-column', 'Analytics', 'Visits to the public page', p.analytics, p.analytics ? act('analytics', 'Open', { label: 'Open analytics' }) : act('tab', 'Settings', { arg: 'settings', label: 'Turn on in Settings' }))
      + row('globe', 'Public link, domain and embed', audience(l), !!l && !l.pending, act('tab', 'Settings', { arg: 'settings', label: 'Open link settings' }));
  }
  const embedCode = (v, l) => '<iframe src="' + _pubAbs(_pubAddr(l)) + '" title="' + esc(v.app.title || v.name) + '" width="100%" height="640" frameborder="0" loading="lazy"></iframe>';
  function grid(d) {
    const rows = d.rows || [], cols = d.columns || Object.keys(rows[0] || {});
    if (!rows.length) return empty('No rows', 'Nothing here yet.');
    const cell = (c, x) => SECRET_COLUMNS.includes(c) ? '<span class="ui-help">hidden</span>' : x == null ? '<span class="ui-help">null</span>' : esc(String(typeof x === 'object' ? JSON.stringify(x) : x).slice(0, 300));
    return table(cols.map(esc), rows.map(r => '<tr>' + cols.map(c => '<td>' + cell(c, r[c]) + '</td>').join('') + '</tr>'));
  }

  // ── Actions ──
  const actions = {
    async domadd(v, host, el, root) {
      host = String(host || '').trim();
      if (!host) return;
      const d = await person('add a domain', 'POST', '/api/page-links/' + enc(linkOf(v)) + '/domains', { host });
      showToast(d.status === 'dns' ? 'Added. Now add its DNS record.' : 'Added ' + d.host);
      return redraw(root);
    },
    async domcheck(v, host, el, root) {
      const d = await person('check a domain', 'POST', '/api/page-links/' + enc(linkOf(v)) + '/domains/' + enc(host), { verify: true });
      showToast(d.status === 'active' ? host + ' is live' : d.status === 'dns' ? 'The DNS record is not visible yet' : 'Still setting up'); return redraw(root);
    },
    async dommain(v, host, el, root) { await person('change the main domain', 'POST', '/api/page-links/' + enc(linkOf(v)) + '/domains/' + enc(host), { primary: true }); showToast(host + ' is the main domain'); return redraw(root); },
    async domdel(v, host, el, root) {
      if (!await showConfirm('Remove ' + host + '? The app stops opening there at once. If you added a DNS record for it, remove that too.', 'Remove', true)) return;
      await person('remove a domain', 'DELETE', '/api/page-links/' + enc(linkOf(v)) + '/domains/' + enc(host)); showToast('Removed'); return redraw(root);
    },
    close: (v, arg, el, root) => close(root),
    tab: (v, arg, el, root) => show(root, arg),
    async assign(v, arg, el, root) { await _pubAssignWorker(v.link); return redraw(root); },
    repo: async v => (await _appCicd()).open(v.link || v.name),
    launch: v => { if (v.link) { window.open(_pubAbs(_pubAddr(_pubLinks.find(l => l.id === v.link))), '_blank', 'noopener'); return; } if (peekSession) { closePeek(); switchView('pages'); } _pagesOpen(v.name); },
    worker: v => (sessions || []).some(s => s.name === v.app.worker) ? openPeek(v.app.worker) : showToast('No worker named ' + v.app.worker),
    copy: (v, arg) => _copyTextWithToast(arg, 'Copied'),
    analytics: (v, arg) => _analyticsForApp(arg || v.name),
    async addpart(v, part, el, root) {
      const d = await send('POST', '/api/page-api/' + enc(v.name) + '/parts', { part });
      showToast('Added: ' + d.routes.length + ' API routes'); return show(root, 'overview');
    },
    async addtable(v, arg, el, root) {
      const p = await get('/api/page-api/' + enc(v.name) + '/parts');
      const who = (p.sign_in ? [['each', 'Signed-in people, each their own'], ['everyone', 'Signed-in people, all of it']] : []).concat([['key', 'Anyone with an API key']]);
      if (!await showFormModal('Add a table', '<label class="ui-field">Name<input class="input" id="ax-t-name" placeholder="repairs" autocomplete="off" autocapitalize="none"></label>'
        + '<label class="ui-field">Fields, one on each line<textarea class="input" id="ax-t-fields" rows="5" placeholder="unit: text&#10;cost: number&#10;done: yes-no" spellcheck="false" autocapitalize="none"></textarea><span class="ui-help">Each is text, number, whole, yes-no or date.</span></label>'
        + '<label class="ui-field">Who can use it<select class="input" id="ax-t-who">' + options(who, who[0][0]) + '</select>' + (p.sign_in ? '' : '<span class="ui-help">Add sign-in first to give people their own records.</span>') + '</label>', 'Add table')) return;
      const val = id => document.getElementById(id).value.trim(), fields = {};
      for (const line of val('ax-t-fields').split('\n').map(x => x.trim()).filter(Boolean)) { const [k, t] = line.split(':'); fields[k.trim()] = (t || 'text').trim(); }
      const d = await send('POST', '/api/page-api/' + enc(v.name) + '/parts', { part: 'table', table: val('ax-t-name'), fields, who: val('ax-t-who') });
      showToast('Added, with ' + d.routes.length + ' API routes'); return show(root, 'overview');
    },
    async counting(v, arg, el, root) { await send('PUT', '/api/page-api/' + enc(v.name) + '/site', { analytics: arg === 'on' }); showToast(arg === 'on' ? 'Visits are counted' : 'Visits are no longer counted'); return show(root, 'settings'); },
    async saveembed(v, arg, el, root) {
      const t = root.querySelector('[data-ax-embed]').value.trim();
      await send('PUT', '/api/page-api/' + enc(v.name) + '/site', { embed: !t ? null : /^none$/i.test(t) ? [] : t.split(',').map(x => x.trim()).filter(Boolean) });
      showToast('Saved'); return show(root, 'settings');
    },
    async call(v, id, el) {
      if (el.nextElementSibling && el.nextElementSibling.classList.contains('ax-call')) { el.nextElementSibling.remove(); return; }
      const c = await get('/api/page-api/calls/' + enc(id)), pretty = s => { try { return JSON.stringify(JSON.parse(s), null, 2); } catch (_) { return s; } };
      const block = (t, s) => '<div class="ui-help">' + t + '</div><pre>' + (s ? esc(pretty(s)) : 'empty or not kept') + '</pre>';
      const row = document.createElement('tr');
      row.className = 'ax-call';
      row.innerHTML = '<td colspan="5"><div class="ui-help">' + esc(new Date(utc(c.created_at)).toLocaleString()) + ' &middot; answered by ' + esc(({ 'builtin:sql': 'SQL', 'builtin:auth': 'Sign-in', 'builtin:proxy': 'Another service' })[c.worker] || c.worker || '?')
        + (c.api_key_id ? ' &middot; key ' + esc(c.api_key_id) : '') + '</div>' + block('Request', c.request_body) + block('Response', c.response_body) + act('onlypath', 'Only this path', { arg: c.path }) + '</td>';
      if (el.isConnected && !(el.nextElementSibling && el.nextElementSibling.classList.contains('ax-call'))) el.after(row);
    },
    onlypath: (v, arg, el, root) => { v.q = arg; return show(root, 'logs'); },
    async older(v, arg, el) {
      const d = await get(callsPath(v, '&before=' + v.last));
      if (d.calls.length) { v.last = d.calls[d.calls.length - 1].id; el.previousElementSibling.querySelector('tbody').insertAdjacentHTML('beforeend', d.calls.map(callRow).join('')); }
      if (d.calls.length < 50) el.remove();
    },
    live(v, arg, el, root) {
      v.live = !v.live; el.setAttribute('aria-pressed', v.live); stopLive(root);
      if (v.live) v.timer = setInterval(async () => {
        if (!root.isConnected || !root.offsetParent) return stopLive(root);
        if (root.querySelector('.ax-call')) return;   // someone is reading a request
        const body = root.querySelector('tbody');
        try { const d = await get(callsPath(v)); if (v.live && v.tab === 'logs') { if (body) body.innerHTML = d.calls.map(callRow).join(''); else if (d.calls.length) show(root, 'logs'); } } catch (e) { console.warn('[apps] live logs: this refresh failed, the next is in 3 s', e.message); }
      }, 3000);
    },
    async newkey(v, arg, el, root) {
      const name = await showPrompt('Name this key after who will use it.', 'e.g. website');
      if (!name) return;
      const k = await send('POST', '/api/page-api/' + enc(v.name) + '/api-keys', { name });
      await show(root, 'api');
      if (await showFormModal('Key created: ' + k.name, '<p>Copy it now. It is not shown again.</p><code class="ax-newkey">' + esc(k.key) + '</code>', 'Copy key')) _copyTextWithToast(k.key, 'Key copied');
    },
    revoke: (v, id, el, root) => sure('Revoke this key? Anything using it stops working at once.', 'Revoke', () => send('DELETE', '/api/page-api/' + enc(v.name) + '/api-keys/' + enc(id)), 'Key revoked', root),
    async routes(v, arg, el, root) {
      const r = await get('/api/page-api/' + enc(v.name) + '/routes');
      if (!await showFormModal('API routes', '<textarea id="ax-routes" class="input ax-sql" rows="16" spellcheck="false" aria-label="Routes as JSON">' + esc(JSON.stringify(r.routes, null, 2)) + '</textarea><p class="ui-help">Each route has a method, path and handler: worker, sql, auth, upload, file or proxy.</p>')) return;
      await send('PUT', '/api/page-api/' + enc(v.name) + '/routes', { routes: JSON.parse(document.getElementById('ax-routes').value) });
      showToast('Routes saved'); return show(root, 'api');
    },
    async route(v, arg, el, root) {
      const [r] = await loadApi(v), old = arg === '' ? null : r.routes[+arg], x = old || { method: 'GET', path: '/', handler: 'proxy', auth_required: true };
      const up = x.upstream || {}, inp = (k, val, more = '') => '<input class="input" data-gw="' + k + '" value="' + esc(String(val == null ? '' : val)) + '" autocomplete="off" autocapitalize="off" spellcheck="false"' + more + '>';
      const done = showFormModal(old ? 'Edit route' : 'Add route', labeled('Method', '<select class="input" data-gw="method">' + options(['GET', 'POST', 'PUT', 'PATCH', 'DELETE', '*'].map(m => [m, m === '*' ? 'Any' : m]), x.method) + '</select>')
        + labeled('Path', inp('path', x.path), ':name matches one part, and a last * matches the rest.')
        + labeled('Answered by', '<select class="input" data-gw="handler">' + options(Object.entries(HANDLERS), x.handler) + '</select>')
        + '<div data-gw="for:proxy">' + labeled('Service addresses', '<textarea class="input" rows="3" data-gw="targets" spellcheck="false" placeholder="https://api.example.com/v1/:name">' + esc((up.targets || []).map(t => t.url + (t.weight != null ? ' ' + t.weight : '')).join('\n')) + '</textarea>', 'One per line. With several, calls are shared and a failing one is skipped; a number after the address is its share.')
        + labeled('Seconds to wait', inp('timeout', up.timeout_secs, ' type="number" min="1" max="120"'), 'Empty means 30.') + labeled('Tries after a failure', inp('retries', up.retries, ' type="number" min="0" max="5"'), 'Empty means 2. A POST or PATCH that may have arrived is not sent again.') + '</div>'
        + '<div data-gw="for:sql">' + labeled('SQL', '<textarea class="input ax-sql" rows="4" data-gw="sql" spellcheck="false">' + esc(x.sql_template || '') + '</textarea>', ':name takes the value from the path, the body or the query.') + '</div>'
        + labeled('Who can call it', '<select class="input" data-gw="who">' + options([['key', 'Callers with an API key'], ['user', 'Signed-in users of the app'], ['open', 'Anyone']], x.user_auth ? 'user' : x.auth_required === false ? 'open' : 'key') + '</select>')
        + labeled('What it does', inp('description', x.description)));
      const swap = () => ['proxy', 'sql'].forEach(h => { inForm('for:' + h).hidden = inForm('handler').value !== h; });
      inForm('handler').onchange = swap; swap();
      if (!await done) return;
      const val = k => inForm(k).value.trim(), who = val('who'), n = Object.assign({}, x, { method: val('method'), path: val('path'), handler: val('handler'), description: val('description') });
      // Unchanged, what the route asked for stays: a route can need a key and a sign-in both.
      if (!old || who !== (x.user_auth ? 'user' : x.auth_required === false ? 'open' : 'key')) Object.assign(n, { auth_required: who === 'key', user_auth: who === 'user' });
      delete n.upstream;
      if (n.handler === 'proxy') {
        n.upstream = Object.assign({}, up, { targets: lines(val('targets')).map(l => { const [url, w] = l.split(/\s+/); return w === undefined ? { url } : { url, weight: +w }; }) });
        for (const [k, f] of [['timeout_secs', 'timeout'], ['retries', 'retries']]) { if (val(f) === '') delete n.upstream[k]; else n.upstream[k] = +val(f); }
      }
      n.sql_template = n.handler === 'sql' ? val('sql') : null;
      if (old) r.routes[+arg] = n; else r.routes.push(n);
      await saveApi(v, r); showToast('Route saved'); return show(root, 'api');
    },
    async try(v, n) {
      const r = (await get('/api/page-api/' + enc(v.name) + '/routes')).routes[+n], body = !['GET', 'DELETE'].includes(r.method);
      const done = showFormModal('Try ' + routeName(r), labeled('Path and query', '<input class="input" data-gw="path" value="' + esc(r.path) + '" autocapitalize="off" spellcheck="false">', 'Put values in place of :name or *.')
        + (body ? labeled('Body, as JSON', '<textarea class="input ax-sql" rows="4" data-gw="body" spellcheck="false">{}</textarea>') : '') + '<button type="button" class="btn primary" data-gw="go">Send</button><div data-gw="out" role="status"></div><p class="ui-help">Sent as you, so it needs no key. Limits and other policies apply.</p>', 'Close');
      inForm('go').onclick = async () => {
        const out = inForm('out'), t = performance.now(); out.textContent = 'Waiting…';
        try {
          const a = await fetch(API + '/pages/' + enc(v.name) + '/api/' + inForm('path').value.trim().replace(/^\//, ''), { method: r.method === '*' ? 'GET' : r.method, _skipOutbox: true, headers: _authHeaders({ 'Content-Type': 'application/json' }), body: body ? inForm('body').value : undefined });
          let text = await a.text();
          try { text = JSON.stringify(JSON.parse(text), null, 2); } catch (_) { /* not JSON: shown as it came */ }
          const heads = ['content-type', 'x-cache-status', 'ratelimit-limit', 'ratelimit-remaining', 'retry-after', 'x-request-id'].filter(h => a.headers.get(h)).map(h => h + ': ' + a.headers.get(h));
          out.innerHTML = '<p>' + code(a.status) + ' <span class="ui-help">in ' + ms(Math.round(performance.now() - t)) + '</span></p><pre class="ax-out">' + esc(heads.join('\n') + '\n\n' + text.slice(0, 20000)) + '</pre>';
        } catch (e) { out.innerHTML = '<div class="ui-error">' + esc(e.message) + '</div>'; }
      };
      await done;
    },
    async poledit(v, arg, el, root) {
      const [r, k, g] = await loadApi(v), old = arg === '' ? null : policies(r)[+arg];
      const done = showFormModal(old ? 'Edit policy' : 'Add policy', labeled('Policy', '<select class="input" data-gw="name"' + (old ? ' disabled' : '') + '>' + options(g.catalog.map(c => [c.name, c.title]), old && old.p.name) + '</select>')
        + labeled('Applies to', '<select class="input" data-gw="at">' + options([['', 'Every route'], ...r.routes.map((x, n) => [n, routeName(x)])], old ? old.at : '') + '</select>', 'The most specific one wins: a key on a route, then a key, then a route, then every route.')
        + labeled('Callers', '<select class="input" data-gw="key">' + options([['', 'Everyone'], ...k.keys.filter(x => !x.revoked_at).map(x => [x.id, 'Only the key ' + x.name])], (old && old.p.key) || '') + '</select>') + '<div data-gw="fields"></div>');
      const fill = () => { inForm('fields').innerHTML = policyFields(g, inForm('name').value, old && old.p.config); };
      inForm('name').onchange = fill; fill();
      if (!await done) return;
      const name = inForm('name').value, at = inForm('at').value, key = inForm('key').value, p = Object.assign({}, old ? old.p : {}, { name, config: {} });
      for (const f of policy(g, name).fields) {
        const i = inForm('f:' + f.key), val = f.type === 'bool' ? i.checked : f.type === 'list' ? lines(i.value) : f.type === 'number' ? (i.value === '' ? null : +i.value) : i.value.trim();
        if (val !== null && !(Array.isArray(val) && !val.length)) p.config[f.key] = val;
      }
      delete p.key; if (key) p.key = key;
      const list = n => { const o = n === '' ? r : r.routes[+n]; return o.plugins = o.plugins || []; };
      if (old && String(old.at) === at) list(at)[old.i] = p; else { if (old) list(old.at).splice(old.i, 1); list(at).push(p); }
      await saveApi(v, r); showToast('Policy saved'); return show(root, 'api');
    },
    async polflip(v, arg, el, root) { const [r] = await loadApi(v), x = policies(r)[+arg]; x.p.enabled = x.p.enabled === false; await saveApi(v, r); return show(root, 'api'); },
    poldel: (v, arg, el, root) => sure('Remove this policy? It stops applying at once.', 'Remove', async () => { const [r] = await loadApi(v), x = policies(r)[+arg]; (x.at === '' ? r : r.routes[x.at]).plugins.splice(x.i, 1); await saveApi(v, r); }, 'Policy removed', root),
    async uncache(v, arg, el, root) { await send('DELETE', '/api/page-api/' + enc(v.name) + '/gateway/cache'); showToast('Cached answers cleared'); return show(root, 'api'); },
    openapi: async v => _copyTextWithToast(JSON.stringify(await get('/api/page-api/' + enc(v.name) + '/openapi'), null, 2), 'OpenAPI copied'),
    async runsql(v, arg, el, root) {
      const q = root.querySelector('[data-ax-sql]').value.trim(), out = root.querySelector('[data-ax-sqlout]');
      if (!q) return;
      if (!/^(select|explain|pragma\s+\w+(\(\w+\))?\s*;?$)/i.test(q) && !await showConfirm('This statement can change the app\'s data. Run it?', 'Run', true)) return;
      try { const d = await sql(v.name, q); out.innerHTML = d.rows ? grid(d) : '<p class="ui-help">' + (d.changes || 0) + ' rows changed</p>'; } catch (e) { out.innerHTML = '<div class="ui-error">' + esc(e.message) + '</div>'; }
    },
    async role(v, id, el, root) {
      const role = await showPrompt('Role. The app decides what each role may do.', 'user', el.textContent);
      if (role && role !== el.textContent) { await user(v, id, { role }); showToast('Role changed'); return show(root, 'users'); }
    },
    async signinon(v, arg, el, root) {
      const r = await get('/api/page-api/' + enc(v.name) + '/routes');
      const add = SIGN_IN.filter(([m, p]) => !r.routes.some(x => x.method === m && x.path === p)).map(([method, path, description]) => ({ method, path, description, handler: 'auth', auth_required: false }));
      await send('PUT', '/api/page-api/' + enc(v.name) + '/routes', { routes: [...add, ...r.routes] });
      showToast('Sign-in is on. Ask the worker to add it to the page.'); return show(root, 'users');
    },
    signout: async (v, id, el, root) => { await user(v, id, { sign_out: true }); showToast('Signed out everywhere'); },
    block: (v, id, el, root) => sure('Block this user? They are signed out and cannot sign in.', 'Block', () => user(v, id, { blocked: true }), 'Blocked', root),
    unblock: async (v, id, el, root) => { await user(v, id, { blocked: false }); showToast('Unblocked'); return show(root, 'users'); },
    deluser: (v, id, el, root) => sure('Delete this user? This cannot be undone. Rows they own in the app\'s tables stay.', 'Delete', () => send('DELETE', '/api/page-api/' + enc(v.name) + '/users/' + enc(id)), 'Deleted', root),
    snapshot: async (v, arg, el, root) => { await send('POST', '/api/pages/' + enc(v.name) + '/snapshots', {}); showToast('Version saved'); return show(root, 'versions'); },
    restore: (v, id, el, root) => sure('Restore this version? The app\'s HTML and data go back to it; the current state is saved first.', 'Restore', () => send('POST', '/api/pages/' + enc(v.name) + '/restore', { id }), 'Restored', root),
    async publish(v, arg, el, root) {
      if (!await showConfirm('Make ' + (v.app.title || v.name) + ' public? Anyone with the link can open it, without signing in to amux, until you turn it off.', 'Make public')) return;
      const r = await send('POST', '/api/page-links', { kind: 'page', path: v.name, title: v.app.title || v.name }), l = r.link || r;
      // The yes was just given. A browser with no owner sign-in yet asks for it here.
      if (l.pending) await person('publish', 'POST', '/api/page-links/' + enc(l.id) + '/approve');
      return show(root, 'settings');
    },
    approve: async (v, id, el, root) => { await _pubApprove(id); return show(root, 'settings'); },
    unpublish: async (v, id, el, root) => { await _pubRevoke(id); return show(root, v.link ? 'link' : 'settings'); },
    async savecfg(v, arg, el, root) {
      const val = k => root.querySelector('[data-ax-cfg="' + k + '"]').value.trim(), cfg = {};
      for (const k of ['rate_limit_rpm', 'timeout_secs', 'max_body_bytes']) {
        if (val(k) && !/^[1-9]\d*$/.test(val(k))) throw new Error('limits are whole numbers above 0');
        cfg[k] = val(k) ? +val(k) : null;
      }
      cfg.cors_origins = val('cors_origins').split(',').map(s => s.trim()).filter(Boolean);
      const r = await get('/api/page-api/' + enc(v.name) + '/routes');
      await send('PUT', '/api/page-api/' + enc(v.name) + '/routes', { routes: r.routes, ...cfg });
      showToast('Saved'); return show(root, 'settings');
    },
    async delapp(v, arg, el, root) {
      if (await showPrompt('Delete ' + v.name + '? Type its name to confirm.', v.name) !== v.name) return;
      const l = publicLink(v.name);
      if (l) await _pubAsPerson('unpublish', () => send('DELETE', '/api/page-links/' + enc(l.id)));
      await send('DELETE', '/api/pages/' + enc(v.name)); showToast('Moved to trash'); close(root);
    },
  };
  const user = (v, id, change) => send('PATCH', '/api/page-api/' + enc(v.name) + '/users/' + enc(id), change);
  async function sure(ask, label, run, done, root) {
    if (!await showConfirm(ask, label, true)) return;
    await run(); showToast(done);
    return show(root, views.get(root).tab);
  }

  function bind(root) {
    const run = async el => {
      const v = views.get(root), f = actions[el.dataset.ax];
      if (!v || !f) return;
      try { await f(v, el.dataset.arg, el, root); } catch (e) { showToast('Not done: ' + e.message); }
    };
    root.addEventListener('click', e => { const el = e.target.closest('[data-ax]'); if (el && root.contains(el)) run(el); });
    root.addEventListener('keydown', e => { if (e.key === 'Enter' && e.target.matches('tr[data-ax]')) { e.preventDefault(); run(e.target); } });
    root.addEventListener('submit', e => {
      const f = e.target.closest('[data-ax-form]'), v = views.get(root);
      if (!f || !v) return;
      e.preventDefault();
      const b = f.querySelector('button'); b.disabled = true;
      actions[f.dataset.axForm](v, f.elements.host.value, f, root).catch(x => showToast('Not done: ' + x.message)).finally(() => { b.disabled = false; });
    });
    root.addEventListener('change', async e => {
      const k = e.target.dataset && e.target.dataset.axSite, v = views.get(root);
      if (!k || !v) return;
      try { await person('change this', 'PATCH', '/api/page-links/' + enc(linkOf(v)), { [k]: e.target.type === 'checkbox' ? e.target.checked : e.target.value }); showToast('Saved'); }
      catch (x) { showToast('Not done: ' + x.message); }
      return redraw(root);
    });
    root.addEventListener('change', e => { const k = e.target.dataset && e.target.dataset.axSet, v = views.get(root); if (k && v) { v[k] = e.target.value; show(root, v.tab); } });
  }
  // The open Manage view as a layer below the Apps tab (_navSubs.pages): app=<name>&tab=<tab>, or nothing.
  const address = root => { const v = root && !root.hidden && views.get(root); return v ? 'app=' + v.name + (v.link ? '' : '&tab=' + v.tab) : ''; };
  // Its breadcrumb: the app, then the tab when it is not the first one.
  const crumbs = (root, sub) => {
    const [, name, tab] = /^app=([^&]+)(?:&tab=([a-z]+))?$/.exec(sub) || [], v = views.get(root);
    if (!name) return [];
    const label = (v && v.name === name && v.app && v.app.title) || name.replace(/^@/, ''), t = TABS.find(x => x[0] === tab);
    return [{ label, sub: 'app=' + name + (tab ? '&tab=overview' : '') }].concat(t && tab !== 'overview' ? [{ label: t[1], sub }] : []);
  };
  // Apps > Build a page (apps-studio.js).
  const create = async open => (await studio()).create(open);
  return { apis, open, leave, address, crumbs, create };
})();
