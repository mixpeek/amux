// The Analytics tab: what people do on your sites and apps (api/analytics,
// docs/design/analytics.md). Mounted by app.js (_analyticsEnter).
// Laid out after PostHog's own screens (the owner, 2026-12-26: "mirror posthog ux"), in
// amux's colors and icons: a side menu (one picker on a narrow screen), a title row on every section, tables with filters.
(function () {
  'use strict';
  const { h, icon, btn, call, press, dialog, field, input, select, check, tabs, empty, table, chart, num, pct, mins, stat, copy, isPrivate } = window.AmuxKit;
  const A = '/api/analytics';
  // [section, name, icon, the line under its title]. The last is for sections drawn by analytics-growth.js.
  const MENU = [['', [['', 'Web analytics', 'globe'], ['activity', 'Activity', 'clock'], ['people', 'People', 'users'], ['groups', 'Groups', 'layers', 'People who did, or are, the same thing. Use one as a filter anywhere.']]],
    ['Acquisition', [['channels', 'Channels', 'compass', 'Which channel, source or campaign brought people, and what they did next.'], ['reach', 'Outreach and posts', 'send', 'What you sent and posted, and the visits and goals it brought.'], ['links', 'Links', 'link', 'Make a link that says where a visit came from.'], ['goals', 'Goals', 'target', 'What you want people to do, and what it is worth.']]],
    ['Product analytics', [['insights', 'Insights', 'trending-up'], ['dashboards', 'Dashboards', 'chart-column'], ['sql', 'SQL editor', 'terminal']]],
    ['Experience', [['heatmaps', 'Heatmaps', 'flame'], ['recordings', 'Recordings', 'video', 'Watch a visit as it happened. What people type is never recorded.'], ['errors', 'Errors', 'triangle-alert', 'What broke, how often and for how many people.'], ['speed', 'Speed', 'zap', 'How fast your pages feel to the people who open them.'], ['surveys', 'Surveys', 'clipboard-list', 'Ask people on your site, and read what they say.']]],
    ['Releases', [['flags', 'Feature flags', 'flag'], ['tests', 'A/B tests', 'git-branch']]],
    ['Settings', [['setup', 'Setup', 'settings']]]];
  const SECTIONS = MENU.flatMap(g => g[1]), More = window.AmuxAnalyticsMore;
  const KINDS = [['trends', 'Trends'], ['funnel', 'Funnel'], ['retention', 'Retention'], ['paths', 'Paths'], ['stickiness', 'Stickiness'], ['lifecycle', 'Lifecycle']];
  const RANGES = [[1, 'Today'], [7, 'Last 7 days'], [14, 'Last 14 days'], [30, 'Last 30 days'], [90, 'Last 90 days'], [180, 'Last 180 days'], [365, 'Last year']];
  const OPS = [['is', 'is'], ['is_not', 'is not'], ['contains', 'contains'], ['not_contains', 'does not contain'], ['gt', 'is more than'], ['lt', 'is less than'], ['set', 'is set'], ['not_set', 'is not set']];
  const MATH = [['total', 'Total count'], ['people', 'Unique people'], ['sessions', 'Unique visits'], ['sum', 'Sum of'], ['average', 'Average of']];
  const NAMES = { $pageview: 'Page view', $pageleave: 'Page leave', $autocapture: 'Click', $identify: 'Signed in', $heatmap: 'Heatmap', $exposure: 'Saw a version', $exception: 'Error', $rageclick: 'Angry clicks', $dead_click: 'Click that did nothing', $web_vitals: 'Page speed', $set: 'Details changed', $join: 'Same visitor, two ids' };
  let el = null, nav = null, at = '', rec = '', all = null, p = null, meta = { events: [], props: [], people: [], cohorts: [] }, days = 7, webFilters = [], webMetric = 'people', webBy = '', webWas = true, webLists = {}, gen = 0, q = null, open = null, again = null;
  const api = (path, m, b) => call(A + '/' + p.id + path, m, b), label = e => NAMES[e] || e || 'Any event';
  const stamp = t => new Date(t).toLocaleString(undefined, { month: 'short', day: 'numeric', hour: 'numeric', minute: '2-digit' });
  const mark = (t, by) => new Date(t).toLocaleString(undefined, Object.assign({ timeZone: p.tz }, by === 'hour' ? { month: 'short', day: 'numeric', hour: 'numeric' } : by === 'month' ? { month: 'short', year: 'numeric' } : { month: 'short', day: 'numeric' }));
  // How long ago, with the exact time on hover.
  const ago = t => { const s = (Date.now() - t) / 1000, u = [[60, 'second'], [3600, 'minute', 60], [86400, 'hour', 3600], [2592000, 'day', 86400], [31536000, 'month', 2592000], [Infinity, 'year', 31536000]].find(x => s < x[0]), n = Math.floor(s / (u[2] || 1)); return h('span', { class: 'an-ago', title: stamp(t) }, s < 10 ? 'just now' : n + ' ' + u[1] + (n === 1 ? '' : 's') + ' ago'); };
  // The title row: what this is, one line about it, and what you can do here.
  const head = (id, about, ...acts) => { const m = SECTIONS.find(x => x[0] === id); return h('div', { class: 'an-head' }, h('div', { class: 'an-head-top' }, h('h2', {}, icon(m[2]), m[1]), h('div', { class: 'ck-row' }, acts)), h('p', { class: 'craft-dim' }, about)); };
  // A table in a card: small capital headings, one line per row. `sm` columns hide on a phone.
  const grid = (heads, rows, o) => h('div', { class: 'ck-card an-table ck-scroll' }, h('table', { class: 'ck-table' }, h('thead', {}, h('tr', {}, heads.map((t, i) => h('th', { class: cls(o, i) }, t)))), h('tbody', {}, rows.map(r => r instanceof Node ? r : h('tr', {}, r.map((c, i) => h('td', { class: cls(o, i) }, c)))))));
  const cls = (o, i) => [(o && o.num || []).includes(i) && 'ck-num', (o && o.sm || []).includes(i) && 'an-sm'].filter(Boolean).join(' ') || null;
  const tag = (text, tone) => h('span', { class: 'an-tag' + (tone ? ' an-' + tone : '') }, text);
  // The same person always gets the same color.
  const face = (id, name) => { let n = 0; for (const c of String(id)) n = (n * 31 + c.charCodeAt(0)) >>> 0; return h('span', { class: 'an-face', style: '--tone:var(--s' + (n % 8 + 1) + ')', 'aria-hidden': 'true' }, String(name || id).slice(0, 1).toUpperCase()); };
  const who = (id, name) => h('span', { class: 'an-who' }, face(id, name), h('button', { type: 'button', class: 'ck-link', title: id, onclick: () => go('people', id) }, name || id));
  const seek = (label, on) => h('div', { class: 'an-seek' }, icon('search'), input('', { type: 'search', placeholder: label, 'aria-label': label, oninput: e => on(e.target.value.trim().toLowerCase()) }));
  // Event addresses come from anyone, so only a web address becomes a link.
  const link = u => { let ok = false; try { ok = /^https?:$/.test(new URL(u).protocol); } catch (e) { /* not an address: shown as text */ } return ok ? h('a', { class: 'an-url', href: u, target: '_blank', rel: 'noopener noreferrer' }, u, icon('external-link')) : String(u || '—'); };
  const go = (s, r) => { at = s; rec = r || ''; nav(s + (rec ? '/' + encodeURIComponent(rec) : '')); draw(); };

  async function load() {
    const my = ++gen;
    try {
      const r = await call(A); if (my !== gen || !el) return;
      all = r;
      let last = ''; try { last = localStorage.getItem('amux_analytics_project') || ''; } catch (e) { console.warn('[analytics] last project not read', e); }
      // Nobody has picked one here yet: the site heard from last, not the oldest project.
      p = r.projects.find(x => x.id === (p ? p.id : last)) || r.projects.reduce((a, x) => !a || (x.last || 0) > (a.last || 0) ? x : a, null);
      if (p) meta = await api('/meta');
      if (my === gen && el) draw();
    } catch (e) { if (my === gen && el) el.replaceChildren(empty('Analytics could not load', e.message, btn('Try again', load))); }
  }
  function draw() {
    again = null; if (!el || !all) return;
    if (!p) { el.replaceChildren(h('h1', {}, 'Analytics'), empty('See what people do on your site', 'Add one line to your website, or point a PostHog library at amux. The data stays on this machine.', btn('New project', newProject, { cls: 'primary', icon: 'plus' }))); return; }
    const pickP = select(p.id, [...all.projects.map(x => [x.id, x.name]), ['+', 'New project…']], { 'aria-label': 'Project', onchange: e => { if (e.target.value === '+') { e.target.value = p.id; newProject(); return; } p = all.projects.find(x => x.id === e.target.value); try { localStorage.setItem('amux_analytics_project', p.id); } catch (x) { console.warn('[analytics] project not remembered', x); } q = open = null; webFilters = []; rec = ''; nav(at); load(); } });
    const box = h('div', { class: 'ck-list an-main' }), view = { '': web, ...Object.fromEntries(Object.entries(More).map(([k, f]) => [k, b => { const inner = h('div', { class: 'ck-list' }); b.append(head(k, SECTIONS.find(s => s[0] === k)[3]), inner); f(inner, x, rec); }])), insights, dashboards, activity, people, heatmaps, tests, flags, sql, setup }[at] || web;
    const menu = h('nav', { class: 'an-menu', 'aria-label': 'Analytics section' }, MENU.map(([t, items]) => h('div', { class: 'an-group' }, t && h('div', { class: 'an-group-t' }, t), items.map(([k, name, ic]) => h('button', { type: 'button', class: 'an-nav', 'data-section': k || 'web', 'aria-current': k === at ? 'page' : null, onclick: () => go(k) }, icon(ic), h('span', {}, name))))));
    const picker = h('div', { class: 'ck-sections' }, h('select', { class: 'input', 'aria-label': 'Analytics section', onchange: e => go(e.target.value) }, MENU.map(([t, items]) => h('optgroup', { label: t || 'Overview' }, items.map(([k, name]) => h('option', { value: k, selected: k === at }, name))))));
    el.replaceChildren(h('h1', {}, 'Analytics'), h('div', { class: 'an' }, h('div', { class: 'an-side' }, h('div', { class: 'an-pick' }, pickP), picker, menu), box));
    if (!p.last && !['setup', 'flags', 'tests', 'goals', 'links', 'surveys', 'groups', 'reach'].includes(at)) { box.append(empty('No events yet', 'Put the snippet on your site and open a page. Events show up here within seconds.', btn('Set it up', () => go('setup'), { cls: 'primary' }))); return; }
    view(box);
  }
  // What the other half of the tab (analytics-growth.js) works with.
  const x = { api, fill: (...a) => fill(...a), go, label, stamp, range: on => range(on), partial: r => partial(r), filters: (...a) => filters(...a), lists: () => lists(), days: () => days, p: () => p, live: f => { again = f; } };
  // Fill a box from the server: say it is loading, draw, or say why not. An answer that
  // comes after a newer question is dropped.
  const fill = async (box, ask, paint) => {
    const my = box._n = (box._n || 0) + 1; box.setAttribute('aria-busy', 'true'); if (!box.children.length) box.append(h('p', { class: 'craft-note' }, 'Working it out…'));
    try { const r = await ask(); if (my === box._n) box.replaceChildren(...[paint(r)].flat().filter(Boolean)); }
    catch (e) { if (my === box._n) box.replaceChildren(empty('That did not load', e.message, btn('Try again', () => fill(box, ask, paint)))); }
    if (my === box._n) box.removeAttribute('aria-busy');
  };
  const range = on => select(days, RANGES, { 'aria-label': 'Dates', name: 'days', onchange: e => { days = Number(e.target.value); on(); } });
  const partial = r => r.partial && h('p', { class: 'ck-err' }, 'This covers the first 500,000 matching events. Pick fewer days for a full answer.');

  // Launches, releases and changes to flags, at their place on the chart.
  const marksOf = r => (r.notes || []).map(n => n.body).filter(n => n.at >= r.chart.at[0] && n.at < Date.now()).map(n => ({ i: r.chart.at.filter(t => t <= n.at).length - 1, text: n.text })).slice(0, 20);
  const addNote = press(async () => { const t = await window.showPrompt('What happened?', 'Launched the new pricing page'); if (!t) return; await api('/saved', 'POST', { kind: 'note', body: { at: Date.now(), text: t } }); draw(); });
  const METRICS = [['people', 'Unique visitors'], ['total', 'Page views'], ['sessions', 'Visits']];
  const TILES = [[['pages', 'Pages', 'Path', '$pathname'], ['landings', 'First pages', 'Path', '$pathname']], [['channels', 'Channels', 'Channel', '$channel'], ['sources', 'Referrers', 'Referrer', '$referring_domain'], ['campaigns', 'Campaigns', 'Campaign', 'utm_campaign']], [['devices', 'Device types', 'Device', '$device_type'], ['browsers', 'Browsers', 'Browser', '$browser']], [['countries', 'Countries', 'Country', '$geoip_country_code']]];
  function web(box) {
    const out = h('div', { class: 'ck-list' }), chips = h('div', { class: 'ck-row' }), online = h('span', { class: 'an-online', hidden: true });
    const by = () => webBy || (days <= 2 ? 'hour' : days > 120 ? 'week' : 'day');
    const drop = f => { webFilters = webFilters.filter(x => x !== f); ask(); };
    const ask = () => {
      chips.replaceChildren(...webFilters.filter(f => f.key).map(f => btn(f.key.replace('$', '') + ' ' + (OPS.find(o => o[0] === f.op) || ['', 'is'])[1] + ' ' + (f.value || ''), () => drop(f), { icon: 'x', name: 'Remove filter' })));
      const qs = { days, filters: webFilters.filter(f => f.key), interval: by() };
      return fill(out, async () => {
        const [r, notes, m] = await Promise.all([api('/web', 'POST', qs), api('/saved?kind=note'), webMetric === 'people' ? null : api('/query', 'POST', Object.assign({ kind: 'trends', steps: [{ event: '$pageview', math: webMetric }], compare: true }, qs))]);
        r.notes = notes.saved; return { r, m };
      }, paint);
    };
    const card = (t, v, was, now, before, down) => {
      const c = before ? Math.round(100 * (now - before) / before) : null, good = c === 0 || c == null ? '' : (c > 0) !== !!down ? 'good' : 'bad';
      return h('div', { class: 'ck-card ck-stat' }, h('div', { class: 'an-stat-t' }, t), h('div', { class: 'an-stat-n' }, h('b', {}, v), webWas && c != null && h('span', { class: 'an-tag an-' + (good || 'flat'), title: (c ? (c > 0 ? 'Up ' : 'Down ') + Math.abs(c) + '%, ' : '') + (good === 'good' ? 'better than before' : good ? 'worse than before' : 'No change') }, c ? icon(c > 0 ? 'arrow-up' : 'arrow-down') : null, Math.abs(c) + '%')), webWas && h('span', { class: 'craft-dim' }, before ? 'vs. ' + was + ' before' : 'Nothing before'));
    };
    const tile = (opts, r) => {
      const have = opts.filter(o => (r.lists[o[0]] || []).length); if (!have.length) return null;
      const key = opts[0][0], cur = have.find(o => o[0] === webLists[key]) || have[0], [k, title, col, prop] = cur, rows = r.lists[k].slice(0, 10), top = rows[0].people, pages = k === 'pages';
      const card = h('div', { class: 'ck-card an-tile' + (pages ? ' an-wide' : '') }, h('div', { class: 'an-tile-t' }, have.length > 1 ? h('div', {}, select(k, have.map(o => [o[0], o[1]]), { 'aria-label': 'Show', class: 'input an-title', onchange: e => { webLists[key] = e.target.value; card.replaceWith(tile(opts, r)); } })) : h('h3', {}, title)),
        table([col, 'Visitors', 'Views', ...(pages ? ['Bounce rate'] : [])], rows.map(x => [h('div', { class: 'ck-meter' }, h('i', { style: 'width:' + 100 * x.people / top + '%' }), h('button', { type: 'button', class: 'ck-link', title: 'Show only this', onclick: () => { webFilters.push({ key: prop, op: 'is', value: x.name === 'Direct' && prop === '$referring_domain' ? '$direct' : x.name }); ask(); } }, x.name)), num(x.people), num(x.views), ...(pages ? [x.bounce == null ? '—' : pct(x.bounce, 1)] : [])]), { num: [1, 2, 3] }));
      return card;
    };
    const paint = ({ r, m }) => {
      const n = r.now, b = r.before, at_ = m ? m.at : r.chart.at, L = at_.map(t => mark(t, by())), name = METRICS.find(x => x[0] === webMetric)[1];
      const now = m ? m.series[0] : r.chart.series[0], old = m ? (m.before || [])[0] : r.chart_before[0];
      online.hidden = false; online.replaceChildren(h('i'), h('b', {}, num(r.online)), ' online now');
      return [partial(r), h('div', { class: 'ck-stats' }, card('Visitors', num(n.people), num(b.people), n.people, b.people), card('Page views', num(n.views), num(b.views), n.views, b.views), card('Visits', num(n.visits), num(b.visits), n.visits, b.visits), card('Visit length', mins(n.seconds), mins(b.seconds), n.seconds, b.seconds), card('Bounce rate', Math.round(100 * n.bounce) + '%', Math.round(100 * b.bounce) + '%', n.bounce, b.bounce, true)),
        h('div', { class: 'ck-card' }, h('div', { class: 'an-tile-t' }, h('div', {}, select(webMetric, METRICS, { 'aria-label': 'Chart', class: 'input an-title', onchange: e => { webMetric = e.target.value; ask(); } })), h('span', { class: 'craft-gap' }),
          h('div', {}, select(by(), [['hour', 'Hour'], ['day', 'Day'], ['week', 'Week']].filter(x => x[0] !== 'hour' || days <= 14), { 'aria-label': 'Interval', onchange: e => { webBy = e.target.value; ask(); } })),
          btn('Note', addNote, { icon: 'plus', cls: 'btn-sm' }), btn('Open as insight', () => { open = null; q = Object.assign(fresh('trends'), { days, interval: by(), filters: webFilters.filter(f => f.key).map(f => Object.assign({}, f)), steps: [{ event: '$pageview', math: webMetric }], compare: webWas }); go('insights', 'new'); }, { icon: 'external-link', cls: 'an-sm' })),
          chart([Object.assign({}, now, { slot: 0, name })].concat(webWas && old ? [Object.assign({}, old, { faint: true, slot: 0, name: 'The ' + (days === 1 ? 'day' : days + ' days') + ' before', data: L.map((_, i) => old.data[i] || 0) })] : []), L, { label: name, open: true, fine: true, marks: marksOf(r) })),
        h('div', { class: 'an-tiles' }, TILES.map(t => tile(t, r)))];
    };
    const panel = h('div', { class: 'ck-card', hidden: true }, filters(webFilters, () => ask())), more = btn('Filters', () => { panel.hidden = !panel.hidden; if (!panel.hidden) panel.replaceChildren(filters(webFilters, () => ask())); more.setAttribute('aria-expanded', String(!panel.hidden)); }, { icon: 'sliders-horizontal' });
    more.setAttribute('aria-expanded', 'false');
    box.append(head('', 'Who visits, where they come from and what they look at.', online),
      h('div', { class: 'an-bar' }, btn('', () => ask(), { icon: 'refresh-cw', name: 'Refresh' }), h('div', {}, range(() => { webBy = ''; ask(); })), h('div', {}, select(webWas ? '1' : '', [['1', 'Previous period'], ['', 'No comparison']], { 'aria-label': 'Compare', onchange: e => { webWas = !!e.target.value; ask(); } })), chips, h('span', { class: 'craft-gap' }), more), panel, out);
    ask(); again = ask;
  }

  // ── Insights ────────────────────────────────────────────────────────────
  const fresh = kind => ({ kind, days: 7, interval: 'day', steps: kind === 'funnel' ? [{ event: '$pageview' }, { event: '' }] : [{ event: '$pageview', math: 'total' }], filters: [], breakdown: '', compare: false, window: 14 });
  const word = k => (KINDS.find(x => x[0] === k) || KINDS[0])[1];
  // What a question answers, drawn. The table under each chart holds the exact numbers.
  function picture(k, r, small) {
    if (k.kind === 'funnel') {
      const top = (r.steps[0] || {}).people || 0, wait = m => m == null ? '' : m < 6e4 ? Math.round(m / 1e3) + ' s' : m < 36e5 ? Math.round(m / 6e4) + ' min' : m < 864e5 ? (m / 36e5).toFixed(1) + ' hr' : (m / 864e5).toFixed(1) + ' days';
      return h('div', { class: 'ck-list' }, r.steps.map((s, i) => h('div', {}, h('div', { class: 'ck-row' }, h('b', { class: 'ck-grow' }, (i + 1) + '. ' + label(s.name)), h('span', {}, num(s.people) + ' people · ' + pct(s.people, top))), h('div', { class: 'ck-bar' }, h('i', { style: 'width:' + (top ? 100 * s.people / top : 0) + '%' })), i ? h('div', { class: 'craft-dim' }, num(r.steps[i - 1].people - s.people) + ' dropped off · ' + pct(s.people, r.steps[i - 1].people) + ' of the step before' + (s.median_ms != null ? ' · usually ' + wait(s.median_ms) : '')) : null)), (r.groups || []).length ? table(['', ...r.steps.map((s, i) => i + 1 + '. ' + label(s.name)), 'All the way'], r.groups.map(g => [g.name, ...g.people.map(num), pct(g.people[g.people.length - 1], g.people[0])]), { num: r.steps.map((_, i) => i + 1).concat(r.steps.length + 1) }) : null);
    }
    if (k.kind === 'retention') {
      const unit = { week: 'Week', month: 'Month' }[r.interval] || 'Day', some = r.cohorts.filter(c => c.size).length;
      if (!some) return empty('Nobody did this', 'Pick another event or more days.');
      const cell = (n, size) => { const f = size ? n / size : 0; return h('td', { style: 'background:color-mix(in srgb, var(--s1) ' + Math.round(f * 70) + '%, var(--card))', title: n + ' of ' + size + ' people' }, size ? (100 * f).toFixed(0) + '%' : ''); };
      return h('div', { class: 'ck-scroll' }, h('table', { class: 'ck-table ck-heat' }, h('thead', {}, h('tr', {}, h('th', {}, 'Started'), h('th', {}, 'People'), r.cohorts.map((_, i) => h('th', {}, unit + ' ' + i)))), h('tbody', {}, r.cohorts.map(c => h('tr', {}, h('th', {}, mark(c.at, r.interval)), h('td', {}, num(c.size)), c.back.map(n => cell(n, c.size)))))));
    }
    if (k.kind === 'paths') return r.links.length ? table(['From', 'Then', 'Visits'], r.links.map(l => [label(l.from), h('div', { class: 'ck-meter' }, h('i', { style: 'width:' + 100 * l.n / r.links[0].n + '%' }), h('span', {}, label(l.to))), num(l.n)]), { num: [2] }) : empty('No paths yet', 'Paths need visits with two or more pages.');
    const L = k.kind === 'stickiness' ? r.series[0].data.map((_, i) => i + 1 + ' ' + r.interval + (i ? 's' : '')) : r.at.map(t => mark(t, r.interval));
    const ser = r.series.map(s => Object.assign({}, s, { name: label(s.name) })), was = (r.before || []).map((s, i) => Object.assign({}, s, { name: label(s.name) + ', before', faint: true, slot: i, data: L.map((_, j) => s.data[j] || 0) }));
    const type = k.kind === 'lifecycle' ? { stack: true } : k.kind === 'stickiness' || k.show === 'bars' ? { bars: true } : { open: true };
    if (k.show === 'number' && k.kind === 'trends') return h('div', { class: 'ck-stats' }, ser.map(s => h('div', { class: 'ck-stat' }, h('span', { class: 'craft-dim' }, s.name), h('b', {}, num(s.total)))));
    return [chart(ser.slice(0, was.length ? 4 : 8).concat(was.slice(0, 4)), L, Object.assign({ label: word(k.kind), small, fine: true }, type)), h('details', {}, h('summary', {}, 'Numbers'), table(['', k.kind === 'stickiness' ? 'People' : 'Total', ...L], ser.map(s => [s.name, num(s.total), ...s.data.map(num)]), { num: L.map((_, i) => i + 2).concat(1) }))];
  }
  const csv = (k, r) => { const rows = r.steps ? [['step', 'people', ...(r.groups || []).map(g => g.name)], ...r.steps.map((s, i) => [s.name, s.people, ...(r.groups || []).map(g => g.people[i])])] : r.cohorts ? [['started', 'people'], ...r.cohorts.map(c => [new Date(c.at).toISOString(), ...c.back])] : r.links ? [['from', 'to', 'visits'], ...r.links.map(l => [l.from, l.to, l.n])] : [['series', ...(r.at || r.series[0].data.map((_, i) => i + 1)).map(t => r.at ? new Date(t).toISOString() : t)], ...r.series.map(s => [s.name, ...s.data])];
    // A leading = + - or @ would run as a formula in a spreadsheet.
    save(rows.map(x => x.map(c => { const t = String(c == null ? '' : c); return '"' + (/^[=+@\-\t]/.test(t) && isNaN(t) ? "'" : '') + t.replace(/"/g, '""') + '"'; }).join(',')).join('\n'), 'analytics.csv'); };
  const save = (text, name) => { const a = h('a', { href: URL.createObjectURL(new Blob([text], { type: 'text/csv' })), download: name }); a.click(); setTimeout(() => URL.revokeObjectURL(a.href), 1000); };

  function filters(list, on, one) {
    const box = h('div', { class: 'ck-list' }), inGroup = f => f.key === '$cohort';
    const paint = () => box.replaceChildren(...list.map((f, i) => h('div', { class: 'ck-list' }, h('div', { class: 'ck-row' }, h('div', { class: 'ck-grow' }, input(f.key, { list: 'ck-props', placeholder: 'Property', 'aria-label': 'Property', onchange: e => { const was = inGroup(f); f.key = e.target.value.trim(); if (was || inGroup(f)) { f.op = 'is'; f.value = ''; paint(); } on(); } })), !one && btn('', () => { list.splice(i, 1); paint(); on(); }, { icon: 'x', name: 'Remove filter' })), h('div', { class: 'ck-two' }, select(f.op || 'is', inGroup(f) ? OPS.slice(0, 2) : OPS, { 'aria-label': 'Test', onchange: e => { f.op = e.target.value; paint(); on(); } }), ['set', 'not_set'].includes(f.op) ? h('span') : inGroup(f) ? select(f.value, [['', 'Pick a group'], ...meta.cohorts.map(c => [c.id, c.name])], { 'aria-label': 'Group', onchange: e => { f.value = e.target.value; on(); } }) : input(f.value, { placeholder: 'Value', 'aria-label': 'Value', onchange: e => { f.value = e.target.value; on(); } })))),
      !one && btn('Filter', () => { list.push({ key: '', op: 'is', value: '' }); paint(); }, { icon: 'plus', cls: 'btn-sm' }) || '');
    paint(); return box;
  }
  function insights(box) {
    if (rec && (!open || open.id !== rec) && rec !== 'new') { fill(box, () => api('/saved?kind=insight'), r => { const s = r.saved.find(x => x.id === rec); if (!s) return empty('That insight was deleted', '', btn('All insights', () => go('insights'))); open = s; q = JSON.parse(JSON.stringify(s.body)); setTimeout(draw); return h('p', { class: 'craft-note' }, 'Loading…'); }); return; }
    if (!rec) {
      const out = h('div', {}), start = k => { open = null; q = fresh(k); go('insights', 'new'); }; let all_ = [], find = '';
      const del = s => async () => { if (await window.showConfirm('Delete “' + s.body.name + '”?', 'Delete', true)) press(async () => { await api('/saved/' + s.id, 'DELETE'); draw(); })(); };
      const list = () => { const some = all_.filter(s => (s.body.name + ' ' + (s.body.about || '')).toLowerCase().includes(find)); return some.length ? grid(['Name', 'Type', 'Last modified', ''], some.map(s => [h('div', {}, h('button', { type: 'button', class: 'ck-link an-name', onclick: () => { open = null; go('insights', s.id); } }, s.body.name), s.body.about && h('div', { class: 'craft-dim' }, s.body.about)), tag(word(s.body.kind)), ago(s.updated), btn('', del(s), { icon: 'trash-2', name: 'Delete ' + s.body.name, cls: 'btn-text' })]), { num: [3], sm: [2] }) : empty(all_.length ? 'No insights match' : 'No saved insights', all_.length ? 'Try another word.' : 'Start one above. Save it to keep it or put it on a dashboard.'); };
      box.append(head('insights', 'Ask a question about what people do, and save the answer.', btn('New insight', () => start('trends'), { icon: 'plus', cls: 'primary' })),
        h('div', { class: 'an-bar' }, seek('Search insights', v => { find = v; out.replaceChildren(list()); }), h('span', { class: 'craft-gap' }), h('div', { class: 'ck-row' }, KINDS.slice(1).map(([k, t]) => btn('New ' + t.toLowerCase(), () => start(k), { cls: 'btn-sm' })))), out);
      fill(out, () => api('/saved?kind=insight'), r => { all_ = r.saved.sort((a, b) => b.updated - a.updated); return list(); });
      return;
    }
    q = q || fresh('trends'); q.filters = q.filters || []; q.steps = q.steps || [];
    const out = h('div', { class: 'ck-list an-answer', 'data-answer': '1' }), done = h('span', { class: 'craft-dim' }); let answer = null;
    const ready = () => q.kind !== 'funnel' || q.steps.filter(s => s.event).length > 1;
    const ask = () => ready() ? fill(out, () => api('/query', 'POST', q), r => { answer = r; done.textContent = 'Worked out at ' + new Date().toLocaleTimeString(undefined, { hour: 'numeric', minute: '2-digit' }); return [partial(r), picture(q, r, window.innerWidth < 1500)].flat(); }) : (out._n = (out._n || 0) + 1, out.removeAttribute('aria-busy'), out.replaceChildren(empty('Add another step', 'A funnel needs at least two steps.')));
    const steps = h('div', { class: 'ck-list' }), many = ['trends', 'funnel', 'stickiness'].includes(q.kind);
    const paint = () => steps.replaceChildren(...q.steps.map((s, i) => h('div', { class: 'ck-list' }, h('div', { class: 'ck-row' }, h('b', {}, q.kind === 'funnel' ? i + 1 : q.kind === 'retention' ? ['Did', 'Came back for'][i] : String.fromCharCode(65 + i)), h('div', { class: 'ck-grow' }, input(s.event, { list: 'ck-events', placeholder: q.kind === 'funnel' ? 'Pick an event' : 'Any event', 'aria-label': 'Event ' + (i + 1), onchange: e => { s.event = e.target.value.trim(); ask(); } })), q.steps.length > 1 && btn('', () => { q.steps.splice(i, 1); paint(); ask(); }, { icon: 'x', name: 'Remove' })),
      q.kind === 'trends' && h('div', { class: 'ck-two' }, select(s.math || 'total', MATH, { 'aria-label': 'Count', onchange: e => { s.math = e.target.value; paint(); ask(); } }), ['sum', 'average'].includes(s.math) ? input(s.prop, { list: 'ck-props', placeholder: 'Property', 'aria-label': 'Property to add up', onchange: e => { s.prop = e.target.value.trim(); ask(); } }) : null), filters(s.filters = s.filters || [], ask))),
    ...(many && q.steps.length < 8 || q.kind === 'retention' && q.steps.length < 2 ? [btn(q.kind === 'funnel' ? 'Add step' : q.kind === 'retention' ? 'Come back for something else' : 'Add series', () => { q.steps.push({ event: '', math: 'total', filters: [] }); paint(); }, { icon: 'plus' })] : []));
    paint();
    const set = (k, n) => e => { q[k] = n ? Number(e.target.value) : e.target.type === 'checkbox' ? e.target.checked : e.target.value.trim(); ask(); };
    const name = input((open && open.body.name) || '', { placeholder: 'Untitled ' + word(q.kind).toLowerCase(), 'aria-label': 'Name', class: 'input an-big' }), about = input(q.about || '', { placeholder: 'Description (optional)', 'aria-label': 'Description', class: 'input an-about' });
    const fold = (title, shown, ...kids) => h('details', { class: 'ck-card an-fold', open: shown }, h('summary', {}, title, icon('chevron-down')), kids);
    const side = h('div', { class: 'ck-side' }, fold(q.kind === 'funnel' ? 'Steps' : 'Series', true, steps), fold('Filters', q.filters.length > 0, filters(q.filters, ask)),
      ['trends', 'funnel'].includes(q.kind) && fold('Breakdown', !!q.breakdown, field('Split by', input(q.breakdown, { list: 'ck-props', placeholder: 'Property', onchange: set('breakdown') }))),
      q.kind === 'funnel' && fold('Advanced options', false, field('Days to finish', input(q.window, { type: 'number', min: 1, max: 365, onchange: set('window', 1) }))));
    const bar = h('div', { class: 'an-tile-t' }, h('div', {}, select(q.days, RANGES, { 'aria-label': 'Dates', name: 'days', onchange: set('days', 1) })), !['funnel', 'paths'].includes(q.kind) && h('div', {}, select(q.interval, [...(q.kind === 'trends' ? [['hour', 'By hour']] : []), ['day', 'By day'], ['week', 'By week'], ['month', 'By month']], { 'aria-label': 'Group by', onchange: set('interval') })),
      q.kind === 'trends' && h('div', {}, select(q.compare ? '1' : '', [['', 'No comparison'], ['1', 'Previous period']], { 'aria-label': 'Compare', onchange: e => { q.compare = !!e.target.value; ask(); } })), h('span', { class: 'craft-gap' }), q.kind === 'trends' && h('div', {}, select(q.show || 'line', [['line', 'Line chart'], ['bars', 'Bar chart'], ['number', 'Number']], { 'aria-label': 'Show as', onchange: set('show') })));
    box.append(h('div', { class: 'an-head' }, h('div', { class: 'an-head-top' }, btn('', () => go('insights'), { icon: 'arrow-left', name: 'All insights', cls: 'btn-text' }), h('div', { class: 'ck-grow' }, name), h('div', { class: 'ck-row' }, btn('Export CSV', () => answer && csv(q, answer), { icon: 'download' }), btn('Save', press(async () => { q.name = name.value.trim() || 'Untitled ' + word(q.kind).toLowerCase(); q.about = about.value.trim(); const r = await api('/saved' + (open ? '/' + open.id : ''), open ? 'PUT' : 'POST', { kind: 'insight', body: q }); open = { id: r.id, body: q }; window.showToast('Saved'); go('insights', r.id); }), { cls: 'primary' }))), about),
      h('div', { class: 'an-under' }, tabs(KINDS.map(([k, t]) => [k, k === 'funnel' ? 'Funnels' : t]), q.kind, k => { q = Object.assign(fresh(k), { days: q.days, filters: q.filters, about: about.value.trim() }); draw(); }, 'Kind of insight')),
      h('div', { class: 'ck-split' }, side, h('div', { class: 'ck-card ck-list' }, bar, h('div', { class: 'an-done' }, done, btn('Refresh', () => ask(), { cls: 'btn-text' })), out)), ...lists());
    ask();
  }
  const lists = () => [h('datalist', { id: 'ck-events' }, meta.events.map(e => h('option', { value: e.name }, label(e.name) + ' (' + num(e.n) + ')'))), h('datalist', { id: 'ck-props' }, meta.props.map(x => h('option', { value: x })), meta.people.map(x => h('option', { value: 'person.' + x }, 'About the person')), meta.cohorts.length ? h('option', { value: '$cohort' }, 'In a group') : null)];

  function dashboards(box) {
    fill(box, async () => { const [a, b] = await Promise.all([api('/saved?kind=dashboard'), api('/saved?kind=insight')]); return { boards: a.saved, ins: b.saved }; }, r => {
      const cur = r.boards.find(x => x.id === rec), put = body => api('/saved/' + cur.id, 'PUT', { body });
      if (!cur) {
        const make = btn('New dashboard', press(async () => { const n = await window.showPrompt('Name this dashboard', 'Product overview'); if (!n) return; const s = await api('/saved', 'POST', { kind: 'dashboard', body: { name: n, tiles: [] } }); go('dashboards', s.id); }), { icon: 'plus', cls: 'primary' });
        const del = b => async () => { if (await window.showConfirm('Delete “' + b.body.name + '”? Its insights stay.', 'Delete', true)) press(async () => { await api('/saved/' + b.id, 'DELETE'); draw(); })(); };
        const rows = f => { const some = r.boards.filter(b => b.body.name.toLowerCase().includes(f)); return some.length ? grid(['Name', 'Charts', 'Last modified', ''], some.map(b => [h('button', { type: 'button', class: 'ck-link an-name', onclick: () => go('dashboards', b.id) }, b.body.name), num(b.body.tiles.length), ago(b.updated), btn('', del(b), { icon: 'trash-2', name: 'Delete ' + b.body.name, cls: 'btn-text' })]), { num: [1, 3], sm: [2] }) : empty(r.boards.length ? 'No dashboards match' : 'No dashboards yet', r.boards.length ? 'Try another word.' : 'A dashboard keeps the insights you check together.'); }, list = h('div', {}, rows(''));
        return [head('dashboards', 'Keep the insights you check together.', make), h('div', { class: 'an-bar' }, seek('Search dashboards', v => list.replaceChildren(rows(v)))), list];
      }
      const left = r.ins.filter(i => !cur.body.tiles.includes(i.id)), tiles = cur.body.tiles.map(id => r.ins.find(i => i.id === id)).filter(Boolean);
      const add = left.length ? h('div', {}, select('', [['', 'Add an insight…'], ...left.map(i => [i.id, i.body.name])], { 'aria-label': 'Add an insight', onchange: press(async e => { if (!e.target.value) return; await put({ name: cur.body.name, tiles: cur.body.tiles.concat(e.target.value) }); draw(); }) })) : !r.ins.length && btn('Make an insight', () => go('insights'));
      const over = h('div', {}, select(cur.days || '', [['', "Each chart's dates"], ...RANGES], { 'aria-label': 'Dates', onchange: e => tilesBox.replaceChildren(...tiles.map(t => tile(t, Number(e.target.value)))) }));
      const tile = (i, n) => { const out = h('div', { class: 'ck-list' }), k = n ? Object.assign({}, i.body, { days: n }) : i.body; fill(out, () => api('/query', 'POST', k), x => picture(k, x, true)); return h('div', { class: 'ck-card ck-list', 'data-tile': i.id }, h('div', { class: 'ck-row' }, h('div', { class: 'ck-grow' }, h('button', { type: 'button', class: 'ck-link', onclick: () => { open = null; go('insights', i.id); } }, h('b', {}, i.body.name))), btn('', press(async () => { await put({ name: cur.body.name, tiles: cur.body.tiles.filter(x => x !== i.id) }); draw(); }), { icon: 'x', name: 'Take off this dashboard' })), out); };
      const tilesBox = h('div', { class: 'ck-grid' }, tiles.map(t => tile(t, 0)));
      return [h('div', { class: 'an-head' }, h('div', { class: 'an-head-top' }, btn('', () => go('dashboards'), { icon: 'arrow-left', name: 'All dashboards', cls: 'btn-text' }), h('h2', { class: 'ck-grow' }, cur.body.name), h('div', { class: 'ck-row' }, over, add))), tiles.length ? tilesBox : empty('Nothing here yet', 'Add a saved insight to this dashboard.')];
    });
  }

  const propsView = o => table(['Property', 'Value'], Object.entries(o || {}).sort().map(([k, v]) => [k, h('span', { style: 'overflow-wrap:anywhere' }, typeof v === 'object' ? JSON.stringify(v) : String(v))]));
  // One line per event; pressing it opens everything it carried, in place.
  const eventRows = (list, plain) => grid(['', 'Event', ...(plain ? [] : ['Person']), 'URL / screen', 'Library', 'Time'], list.flatMap(e => {
    const more = h('tr', { class: 'an-more', hidden: true }), w = plain ? 5 : 6;
    const flip = () => { more.hidden = !more.hidden; if (!more.children.length) more.append(h('td', { colspan: w }, propsView(e.props))); for (const b of row.querySelectorAll('[aria-expanded]')) b.setAttribute('aria-expanded', String(!more.hidden)); };
    const row = h('tr', { 'data-event': e.event }, h('td', {}, h('button', { type: 'button', class: 'btn btn-text an-flip', 'aria-expanded': 'false', 'aria-label': 'Show what ' + label(e.event) + ' carried', onclick: flip }, icon('chevron-right'))),
      h('td', {}, h('button', { type: 'button', class: 'ck-link an-name', 'aria-expanded': 'false', onclick: flip }, label(e.event) + (e.props.$el_text ? ': ' + e.props.$el_text : '')), e.event === '$pageview' && e.props.$pathname ? h('span', { class: 'craft-dim' }, ' ' + e.props.$pathname) : null),
      ...(plain ? [] : [h('td', {}, who(e.person))]), h('td', { class: 'an-sm' }, link(e.props.$current_url || e.props.$pathname)), h('td', { class: 'an-sm' }, e.props.$lib || '—'), h('td', {}, ago(e.ts)));
    return [row, more];
  }), { sm: plain ? [2, 3] : [3, 4] });
  function activity(box) {
    let ev = '', list = []; const out = h('div', { class: 'ck-list' });
    const ask = before => fill(out, () => api('/events?event=' + encodeURIComponent(ev) + (before ? '&before=' + before : '')), r => { list = before ? list.concat(r.events) : r.events; return list.length ? [eventRows(list), r.events.length === 100 && h('div', { class: 'ck-row' }, btn('Load older', () => ask(list[list.length - 1].ts)))] : empty('No events match', 'Pick another event.'); });
    const cell = c => { const t = String(c == null ? '' : c); return '"' + (/^[=+@\-\t]/.test(t) && isNaN(t) ? "'" : '') + t.replace(/"/g, '""') + '"'; };
    box.append(head('activity', 'Every event as it arrives. Press one to see everything it carried.'),
      h('div', { class: 'an-bar' }, btn('Reload', () => ask(), { icon: 'refresh-cw' }), h('div', {}, select('', [['', 'All events'], ...meta.events.map(e => [e.name, label(e.name)])], { 'aria-label': 'Event', onchange: e => { ev = e.target.value; ask(); } })), h('span', { class: 'craft-gap' }), btn('Export', () => save([['time', 'event', 'person', 'url', 'properties'], ...list.map(e => [new Date(e.ts).toISOString(), e.event, e.person, e.props.$current_url || e.props.$pathname, JSON.stringify(e.props)])].map(x => x.map(cell).join(',')).join('\n'), 'events.csv'), { icon: 'download' })), out);
    // New events do not close what you opened to read, or drop older pages you loaded.
    ask(); again = () => list.length > 100 || out.querySelector('.an-more:not([hidden])') || ask();
  }
  let personTab = 'events';
  function people(box) {
    if (rec) {
      fill(box, () => api('/people/' + encodeURIComponent(rec)), r => {
        const name = r.person.props.email || r.person.props.name || r.person.id, out = h('div', {}), bar = h('div', { class: 'an-under' }), flagged = Object.keys(r.flags).length;
        const show = () => { bar.replaceChildren(tabs([['events', 'Events'], ['properties', 'Properties'], ...(flagged ? [['flags', 'Feature flags']] : [])], personTab, k => { personTab = k; show(); }, 'About this person'));
          out.replaceChildren(personTab === 'flags' && flagged ? h('div', { class: 'ck-card' }, propsView(r.flags)) : personTab === 'properties' ? h('div', { class: 'ck-card' }, propsView(Object.assign({ id: r.person.id }, r.person.props))) : r.events.length ? eventRows(r.events, true) : empty('Nothing yet', 'Their events show up here.')); };
        show();
        return [h('div', { class: 'an-head' }, h('div', { class: 'an-head-top' }, btn('', () => go('people'), { icon: 'arrow-left', name: 'All people', cls: 'btn-text' }), face(r.person.id, name), h('h2', { class: 'ck-grow' }, name), r.events.some(e => e.props.$session_id) && btn('Latest visit', () => go('recordings', r.events.find(e => e.props.$session_id).props.$session_id), { icon: 'play' })), h('p', { class: 'craft-dim' }, 'First seen ', ago(r.person.first), ' · Last seen ', ago(r.person.last), r.person.props.$contact ? ' · Came by a link sent to ' + r.person.props.$contact : null)), bar, out];
      });
      return;
    }
    let find = '', wait = 0; const out = h('div', { class: 'ck-list' }), n = h('span', { class: 'craft-dim' });
    const ask = () => fill(out, () => api('/people?q=' + encodeURIComponent(find)), r => { n.textContent = num(r.total) + (r.total === 1 ? ' person' : ' people') + ' in all'; return r.people.length ? grid(['Person', 'ID', 'First seen', 'Last seen'], r.people.map(x => [who(x.id, x.props.email || x.props.name), h('span', { class: 'an-id' }, x.id), ago(x.first), ago(x.last)]), { sm: [1, 2] }) : empty('Nobody matches', 'Search by id, name or email.'); });
    box.append(head('people', 'Everyone who has sent an event, and what they did.'), h('div', { class: 'an-bar' }, seek('Find by id, name or email', v => { find = v; clearTimeout(wait); wait = setTimeout(ask, 250); }), n), out); ask();
  }

  function flags(box) {
    const rule = f => f.groups.length ? f.groups.map(g => tag(g.percent + '% of ' + (g.filters.length ? 'people who match' : 'everyone'), f.on ? 'on' : '')) : tag('Nobody');
    fill(box, () => api('/saved?kind=flag'), r => {
      const flip = s => press(async () => { await api('/saved/' + s.id, 'PUT', { body: Object.assign({}, s.body, { on: !s.body.on }) }); draw(); });
      const rows = f => { const some = r.saved.filter(s => (s.body.key + ' ' + (s.body.about || '')).toLowerCase().includes(f)); return some.length ? grid(['Key', 'Release conditions', 'Updated', 'Status', ''], some.map(s => h('tr', { 'data-flag': s.body.key }, h('td', {}, h('button', { type: 'button', class: 'ck-link an-name', onclick: () => editFlag(s) }, s.body.key), s.body.about && h('div', { class: 'craft-dim' }, s.body.about)),
        h('td', { class: 'an-sm' }, h('div', { class: 'an-tags' }, rule(s.body), s.body.variants.map(v => tag(v.key + ': ' + v.percent + '%')))), h('td', { class: 'an-sm' }, ago(s.updated)),
        h('td', {}, h('button', { type: 'button', class: 'btn', role: 'switch', 'aria-checked': String(s.body.on), 'aria-label': s.body.key, onclick: flip(s) }, s.body.on ? 'On' : 'Off')), h('td', { class: 'ck-num' }, btn('Edit', () => editFlag(s), { icon: 'pencil', cls: 'btn-sm' })))), { num: [4], sm: [1, 2] })
        : r.saved.length ? empty('No flags match', 'Try another word.') : empty('Change your site without a release', 'A flag turns something on for some people: a tenth of visitors, or everyone on a plan.'); }, list = h('div', {}, rows('')), n = r.saved.length;
      return [head('flags', 'Turn something on for some people, a percentage, or everyone, without a release.', btn('New flag', () => editFlag(null), { icon: 'plus', cls: 'primary' })), n ? h('div', { class: 'an-bar' }, seek('Search feature flags', v => list.replaceChildren(rows(v))), h('span', { class: 'craft-dim' }, n + (n === 1 ? ' flag' : ' flags'))) : null, list];
    });
  }
  function editFlag(s) {
    const f = JSON.parse(JSON.stringify(s ? s.body : { key: '', about: '', on: false, groups: [{ filters: [], percent: 100 }], variants: [], payload: null }));
    const key = input(f.key, { required: true, name: 'key', placeholder: 'new-pricing-page' }), about = input(f.about), on = check('On', f.on), payload = h('textarea', { class: 'input', rows: 2, value: f.payload == null ? '' : JSON.stringify(f.payload) }), gs = h('div', { class: 'ck-list' }), vs = h('div', { class: 'ck-list' });
    const paintG = () => gs.replaceChildren(...f.groups.map((g, i) => h('div', { class: 'ck-card ck-list' }, h('div', { class: 'ck-row' }, h('b', { class: 'ck-grow' }, i ? 'Or people who match' : 'People who match'), f.groups.length > 1 && btn('', () => { f.groups.splice(i, 1); paintG(); }, { icon: 'x', name: 'Remove this group' })), filters(g.filters, () => {}), field('Percent of them', input(g.percent, { type: 'number', min: 0, max: 100, step: 'any', name: 'percent', oninput: e => { g.percent = Number(e.target.value); } })))), btn('Add a group', () => { f.groups.push({ filters: [], percent: 100 }); paintG(); }, { icon: 'plus' }));
    const paintV = () => vs.replaceChildren(...f.variants.map((v, i) => h('div', { class: 'ck-row' }, h('div', { class: 'ck-grow' }, input(v.key, { placeholder: 'control', 'aria-label': 'Version key', oninput: e => { v.key = e.target.value.trim(); } })), h('div', {}, input(v.percent, { type: 'number', min: 0, max: 100, step: 'any', 'aria-label': 'Version percent', oninput: e => { v.percent = Number(e.target.value); } })), btn('', () => { f.variants.splice(i, 1); paintV(); }, { icon: 'x', name: 'Remove version' }))), btn(f.variants.length ? 'Add a version' : 'Split into versions', () => { if (f.variants.length) f.variants.push({ key: '', percent: 0 }); else f.variants.push({ key: 'control', percent: 50 }, { key: 'test', percent: 50 }); paintV(); }, { icon: 'plus' }));
    paintG(); paintV();
    const box = dialog(s ? 'Edit flag' : 'New flag', [field('Key', key), field('What it does', about), on, h('h3', {}, 'Who gets it'), gs, h('h3', {}, 'Versions'), vs, h('details', {}, h('summary', {}, 'Payload'), field('JSON sent with the flag', payload)), h('code', { class: 'ck-code' }, "amux.flag('" + (f.key || 'key') + "').then(on => { … })"), lists()],
      { wide: true, extra: s && btn('Delete', async () => { if (await window.showConfirm('Delete “' + f.key + '”? Sites asking for it get nothing back.', 'Delete', true)) press(async () => { await api('/saved/' + s.id, 'DELETE'); box.close(); draw(); })(); }, { icon: 'trash-2', cls: 'danger' }), save: async close => {
        let load_ = null; if (payload.value.trim()) { try { load_ = JSON.parse(payload.value); } catch (e) { throw new Error('The payload is not JSON: ' + e.message); } }
        Object.assign(f, { key: key.value.trim(), about: about.value.trim(), on: on.querySelector('input').checked, payload: load_ });
        await api('/saved' + (s ? '/' + s.id : ''), s ? 'PUT' : 'POST', { kind: 'flag', body: f }); close(); draw();
      } });
  }

  function sql(box) {
    const text = h('textarea', { class: 'input', rows: 6, spellcheck: false, 'aria-label': 'SQL', value: "SELECT event, COUNT(*) AS n, COUNT(DISTINCT person) AS people\nFROM events\nGROUP BY event\nORDER BY n DESC" }), out = h('div', { class: 'ck-card' });
    text.style.fontFamily = 'var(--font-mono)';
    const run = () => fill(out, () => api('/sql', 'POST', { sql: text.value }), r => [table(r.columns, r.rows.map(x => x.map(c => c == null ? '' : String(c)))), h('p', { class: 'craft-dim' }, (r.more ? 'First 1,000 rows' : r.rows.length + (r.rows.length === 1 ? ' row' : ' rows')))]);
    text.addEventListener('keydown', e => { if (e.key === 'Enter' && (e.metaKey || e.ctrlKey)) { e.preventDefault(); run(); } });
    box.append(head('sql', 'Ask your events anything. Command+Enter or Ctrl+Enter runs it.'), text, h('div', { class: 'ck-row' }, btn('Run', run, { cls: 'primary' }), h('span', { class: 'craft-dim' }, 'Read only, and only this site. Tables: events, people, aliases. A property: json_extract(props, \'$.plan\').')), out); run();
  }

  // ── Heatmaps: the page itself, with where people clicked on top ──
  const SIZES = [['desktop', 'Desktop'], ['tablet', 'Tablet'], ['phone', 'Phone']];
  let size = 'desktop';
  function heatmaps(box) {
    fill(box, () => api('/heatmap', 'POST', { days }), r => {
      const top = head('heatmaps', 'Where people click on a page, and how far down they get.');
      if (!r.pages.length) return [top, empty('No clicks yet', 'The snippet on your site records where people click and how far they scroll. The first picture shows up after someone leaves a page.')];
      const path = r.pages.some(x => x.path === rec) ? rec : r.pages[0].path, out = h('div', { class: 'ck-list', 'data-heat': path });
      const ask = () => fill(out, () => api('/heatmap', 'POST', { path, device: size, days }), heat);
      ask();
      return [top, h('div', { class: 'ck-row' }, h('div', { class: 'ck-grow', style: 'flex-basis:200px' }, select(path, r.pages.map(x => [x.path, x.path + ' (' + num(x.clicks) + (x.clicks === 1 ? ' click)' : ' clicks)')]), { 'aria-label': 'Page', onchange: e => go('heatmaps', e.target.value) })),
        h('div', {}, select(days, RANGES, { 'aria-label': 'Dates', onchange: e => { days = Number(e.target.value); draw(); } })), tabs(SIZES, size, s => { size = s; draw(); }, 'Screen')), out];
    });
  }
  function heat(r) {
    if (!r.views) return empty('Nobody on this screen size', 'Pick another size or a longer time.');
    const W = r.width || 1280, H = Math.max(400, r.height), top = Math.max(1, ...r.cells.map(c => c[2])), cv = h('canvas', { width: 800, height: Math.round(H * 800 / W), role: 'img', 'aria-label': num(r.clicks) + ' clicks on this page' }), g = cv.getContext('2d'), k = 800 / W;
    // Heat adds up where clicks are close: draw soft dots, then turn how dark it got into a color.
    for (const [x, y, n] of r.cells) { const cx = (x + 0.5) * 8, cy = (y + 0.5) * r.row * k, d = g.createRadialGradient(cx, cy, 0, cx, cy, 20); d.addColorStop(0, 'rgba(0,0,0,' + Math.max(0.18, n / top) + ')'); d.addColorStop(1, 'rgba(0,0,0,0)'); g.fillStyle = d; g.fillRect(cx - 20, cy - 20, 40, 40); }
    const im = r.cells.length && g.getImageData(0, 0, cv.width, cv.height);
    if (im) { const p = im.data; for (let i = 3; i < p.length; i += 4) if (p[i]) { const v = p[i] / 255; p[i - 3] = 255 * Math.min(1, v * 2); p[i - 2] = 255 * (v < 0.5 ? 0.35 + v : Math.max(0, 1.7 - v * 1.7)); p[i - 1] = 255 * Math.max(0, 0.9 - v * 2); p[i] = 90 + 150 * v; } g.putImageData(im, 0, 0); }
    // The live page, as wide as the people who clicked had it, scaled to fit. Its name tells the snippet this is not a visit.
    // Anyone can send events, so the address is checked: a web page, and never one of amux's own.
    const safe = u => { try { const x = new URL(u); return /^https?:$/.test(x.protocol) && x.origin !== location.origin; } catch (e) { return false; } };
    const frame = safe(r.url) && h('iframe', { src: r.url, name: 'amux-heatmap', title: 'The page', sandbox: 'allow-scripts allow-same-origin', loading: 'lazy', tabindex: -1, style: 'width:' + W + 'px;height:' + H + 'px' });
    const stage = h('div', { class: 'ck-heat-page' }, frame, cv), wrap = h('div', { class: 'ck-heat' }, stage);
    const fit = () => { const w = Math.min(wrap.clientWidth, W); if (!w) return; stage.style.width = w + 'px'; stage.style.height = H * w / W + 'px'; if (frame) frame.style.transform = 'scale(' + w / W + ')'; };
    new ResizeObserver(fit).observe(wrap);
    const rage = r.cells.reduce((a, c) => a + c[3], 0);
    return [partial(r), h('div', { class: 'ck-stats' }, stat('Views', num(r.views)), stat('Clicks', num(r.clicks)), stat('Angry clicks', num(rage)), stat('Saw the bottom', pct(r.depth[9], 1))),
      h('p', { class: 'craft-dim' }, 'Red is where most clicks landed. Angry clicks are three quick ones on one spot. If the page is blank here, the site does not let other pages show it; the clicks are still right.'), wrap,
      h('div', { class: 'ck-card' }, h('h2', {}, 'How far people scroll'), table(['Down the page', 'People who got there'], r.depth.map((v, i) => [(i + 1) * 10 + '%', h('div', { class: 'ck-meter' }, h('i', { style: 'width:' + 100 * v + '%' }), h('span', {}, pct(v, 1)))])))];
  }

  // ── A/B tests: a flag with versions, and which one got more people to the goal ──
  function tests(box) {
    fill(box, () => api('/saved?kind=flag'), r => {
      const list = r.saved.filter(f => (f.body.variants || []).length > 1), make = btn('New A/B test', () => newTest(), { icon: 'plus', cls: 'primary' });
      const top = head('tests', 'Show versions side by side and see which one gets more people to the goal.', list.length ? make : null);
      return list.length ? [top, ...list.map(f => {
        const out = h('div', { class: 'ck-list' }), k = f.body.key, t = f.body.test;
        if (t && t.goal && t.goal.event) fill(out, () => api('/experiment', 'POST', { flag: k, days: 90 }), x => result(x)); else out.append(h('p', { class: 'craft-dim' }, 'Pick the event that counts as a win.'));
        return h('div', { class: 'ck-card ck-list', 'data-test': k }, h('div', { class: 'ck-row' }, h('h2', { class: 'ck-grow' }, k), h('span', { class: 'craft-dim' }, f.body.on ? 'Running' : 'Off'), btn('Goals', () => newTest(f), { icon: 'pencil' }), btn('Open its flag', () => go('flags'))),
          t && t.goal && t.goal.event ? h('p', { class: 'craft-dim' }, 'A win is ' + said(t.goal)) : null, out,
          h('details', {}, h('summary', {}, 'Use it on your site'), h('code', { class: 'ck-code' }, "amux.flag('" + k + "').then(v => {\n  if (v === '" + f.body.variants[1].key + "') { /* show the new version */ }\n});"), h('p', { class: 'craft-dim' }, 'Asking for the version counts the person as having seen it, so ask only where it shows.')));
      })] : [top, empty('Find out which version works better', 'Show half your visitors one version and half another. amux counts who reaches your goal and says when the difference is real.', make)];
    });
  }
  const said = g => label(g.event) + (g.math === 'total' ? ', how many times' : g.math === 'sum' ? ', total ' + g.prop : '');
  const versions = r => { const counts = !['total', 'sum'].includes(r.math); return table(['Version', 'People', 'Did it', counts ? 'Rate' : 'Each', 'Against ' + r.versions[0].key, 'Likely range', 'Chance it is better'], r.versions.map((v, i) => [v.key, num(v.people), num(v.done), counts ? pct(v.rate, 1) : num(v.rate), i === 0 || v.lift == null ? '' : (v.lift > 0 ? '+' : '') + pct(v.lift, 1), v.range ? v.range.map(n => (n > 0 ? '+' : '') + pct(n, 1)).join(' to ') : '', v.chance == null ? '' : pct(v.chance, 1)]), { num: [1, 2, 3, 4, 5, 6] }); };
  function result(r) {
    const best = r.versions.filter(v => v.p != null && v.p < 0.05).sort((a, b) => b.lift - a.lift)[0], unfair = r.split_p != null && r.split_p < 0.001, few = r.needed && r.versions.some(v => v.people < r.needed);
    const say = !r.versions.some(v => v.people) ? 'Nobody has seen it yet.'
      : unfair ? 'Do not trust this yet: people were not split the way you asked.'
      : best ? best.lift > 0 ? best.key + ' is better. A gap this big is luck ' + (best.p < 0.001 ? 'less than 0.1' : (100 * best.p).toFixed(1)) + '% of the time.' : r.versions[0].key + ' is better than ' + best.key + '.'
      : r.versions.slice(1).every(v => v.p == null) ? 'Too few people to tell yet.' : 'No clear difference yet.';
    const worse = r.more.filter(m => m.versions.slice(1).some(v => v.p != null && v.p < 0.05 && v.lift < 0));
    return [partial(r), h('p', { role: 'status' }, h('b', {}, say)), versions(r),
      worse.length ? h('p', { class: 'ck-err' }, 'It made something else worse: ' + worse.map(m => label(m.name)).join(', ') + '.') : null,
      r.needed ? h('p', { class: 'craft-dim' }, 'To find a change of ' + pct(r.mde, 1) + ', each version needs about ' + num(r.needed) + ' people.' + (few ? ' Keep it running until then: stopping at the first good number finds winners that are not there.' : '')) : null,
      ...r.more.map(m => h('details', { open: true }, h('summary', {}, 'Also watching: ' + label(m.name)), versions(m))),
      r.mixed ? h('p', { class: 'craft-dim' }, num(r.mixed) + (r.mixed === 1 ? ' person saw' : ' people saw') + ' more than one version and count in neither.') : null].filter(Boolean);
  }
  function newTest(f) {
    const t = JSON.parse(JSON.stringify((f && f.body.test) || { goal: { event: '' }, more: [], mde: 0.2 }));
    const key = input(f ? f.body.key : '', { required: true, name: 'key', placeholder: 'new-headline', disabled: !!f }), goal = input(t.goal.event, { list: 'ck-events', name: 'goal', placeholder: 'signed_up' }), math = select(t.goal.math || '', [['', 'Did it at all'], ['total', 'How many times'], ['sum', 'Total of a property']], { name: 'math' }), prop = input(t.goal.prop, { list: 'ck-props', name: 'prop', placeholder: 'amount' }), more = input(t.more.map(m => m.event).join(', '), { name: 'more', placeholder: 'refund, unsubscribed' }), mde = input(Math.round(t.mde * 100) || 20, { type: 'number', name: 'mde', min: 1, max: 500 });
    dialog(f ? 'Goals of ' + f.body.key : 'New A/B test', [field('Name', key, 'Letters, numbers and dashes. Your site asks for it by this name.'), field('A win is', goal, 'The event you want more of'), h('div', { class: 'ck-two' }, field('Count', math), field('Property, for a total', prop)), field('Also watch', more, 'Events that should not get worse, with commas between'), field('Smallest change worth finding (%)', mde, 'Decides how many people it needs'), !f && h('p', { class: 'craft-dim' }, 'Half your visitors get “control” and half get “b”. It starts when you turn its flag on. You can change the split there.'), ...lists()], { label: f ? 'Save' : 'Create', save: async close => {
      const test = { goal: { event: goal.value.trim(), math: math.value, prop: prop.value.trim() }, more: more.value.split(',').map(e => e.trim()).filter(Boolean).map(event => ({ event })), mde: (Number(mde.value) || 20) / 100 };
      if (f) await api('/saved/' + f.id, 'PUT', { body: Object.assign({}, f.body, { test }) });
      else await api('/saved', 'POST', { kind: 'flag', body: { key: key.value.trim(), about: 'A/B test', on: false, groups: [{ filters: [], percent: 100 }], variants: [{ key: 'control', percent: 50 }, { key: 'b', percent: 50 }], payload: null, test } });
      close(); draw();
    } });
  }

  function setup(box) {
    const host = all.host || location.origin + '/pub/t', tag = '<script async src="' + host + '/a.js" data-key="' + p.key + '"></' + 'script>';
    const code = (title, text, about) => h('div', { class: 'ck-card ck-list' }, h('div', { class: 'ck-row' }, h('h2', { class: 'ck-grow' }, title), btn('Copy', () => copy(text), { icon: 'copy' })), about && h('p', { class: 'craft-dim' }, about), h('code', { class: 'ck-code' }, text));
    const name = input(p.name), tz = select(p.tz, (Intl.supportedValuesOf ? Intl.supportedValuesOf('timeZone') : []).concat(p.tz).filter((x, i, a) => a.indexOf(x) === i).map(x => [x, x.replace(/_/g, ' ')])), keep = input(p.keep_days, { type: 'number', min: 1, max: 3650 }), film = input(p.replay || 0, { type: 'number', min: 0, max: 100, step: 'any' }), filmDays = input(p.replay_days || 30, { type: 'number', min: 1, max: 365 });
    const site = p.site && h('div', { class: 'ck-card ck-list' }, h('h2', {}, p.site), h('p', { class: 'craft-dim' }, p.verified ? 'Confirmed as yours. Only its own pages can add events with this key.' : 'Not confirmed yet. Put the snippet on the home page, then check it.'),
      p.repo && h('p', { class: 'craft-dim' }, 'Repo: ' + p.repo) || '', h('div', { class: 'ck-row' }, btn(p.verified ? 'Check again' : 'Check my site', press(async () => { const r = await call(A + '/' + p.id + '/verify', 'POST'); if (r.found) { window.showToast('Your site is confirmed'); await load(); } else window.showToast(r.why, 'error'); }), { cls: p.verified ? '' : 'primary' })));
    const domains = h('div', { class: 'ck-list' });
    window._domainsPanel(domains, { use: 'analytics', changed: load });
    box.append(head('setup', 'Connect a website or app, and choose what this project keeps.'), site || '', isPrivate(host) ? h('p', { class: 'ck-err' }, 'Only browsers on your own network can reach ' + new URL(host).host + '. Add a domain below before putting this on a public site.') : '', code('On a website', tag, 'Put it in the page head. It records page views, clicks, visits, heatmaps, errors and speed, without cookies. Mark anything private with data-amux-off. If the page already has PostHog, add data-mirror="posthog" and its events come here too.'), code('Your own events', "amux.capture('signed_up', { plan: 'pro' });\namux.identify('user_123', { email: 'ada@example.com' });"), code('With a PostHog library', "posthog.init('" + p.key + "', { api_host: '" + host + "' });", 'Events and feature flags work. For recordings and surveys, use the snippet above.'),
      h('div', { class: 'ck-card ck-list' }, h('h2', {}, 'Your own domain'), domains),
      h('div', { class: 'ck-card ck-list' }, h('h2', {}, 'Project'), field('Name', name), field('Time zone', tz, 'Decides where one day ends'), field('Keep events for (days)', keep), h('div', { class: 'ck-two' }, field('Record this percent of visits', film, 'What people type is never recorded'), field('Keep recordings for (days)', filmDays)), h('div', { class: 'ck-row' }, btn('Save', press(async () => { await call(A + '/' + p.id, 'PATCH', { name: name.value, tz: tz.value, keep_days: Number(keep.value), replay: Number(film.value), replay_days: Number(filmDays.value) }); window.showToast('Saved'); await load(); }), { cls: 'primary' }), btn('Delete project', async () => { if (await window.showConfirm('Delete “' + p.name + '” and every event in it? This cannot be undone.', 'Delete', true)) press(async () => { await call(A + '/' + p.id, 'DELETE'); p = null; await load(); })(); }, { cls: 'danger', icon: 'trash-2' }))));
  }
  function newProject() {
    const name = input('', { name: 'name', placeholder: 'My website' }), site = input('', { name: 'site', placeholder: 'example.com', autocapitalize: 'off', spellcheck: false }), repo = input('', { name: 'repo', placeholder: 'owner/name', autocapitalize: 'off', spellcheck: false });
    dialog('New project', [field('Website', site, 'Leave empty for an app or a test'), field('Name', name, 'One project per website or app'), field('Repo (optional)', repo, 'Where the website\'s code is')], { label: 'Create', save: async close => { const tz = Intl.DateTimeFormat().resolvedOptions().timeZone, r = site.value.trim() ? await call(A + '/sites', 'POST', { site: site.value, name: name.value, repo: repo.value, tz }) : await call(A, 'POST', { name: name.value, tz }); close(); p = r.project; try { localStorage.setItem('amux_analytics_project', p.id); } catch (e) { console.warn('[analytics] project not remembered', e); } at = 'setup'; nav('setup'); await load(); } });
  }

  const read = path => { const [s, r] = String(path || '').split('/'); at = SECTIONS.some(x => x[0] === s) ? s : ''; try { rec = r ? decodeURIComponent(r) : ''; } catch (e) { console.warn('[analytics] address not read', e); rec = ''; } };
  window.AmuxAnalytics = { mount(root, path, go_) { el = root; nav = go_; read(path); if (all) draw(); else el.replaceChildren(h('p', { class: 'craft-note' }, 'Loading…')); load(); }, leave() { el = null; again = null; gen++; },
    // New events arrived (app.js, the live view): the open numbers are asked for again in
    // place. A project's first event brings the whole view; older pages opened are left alone.
    refresh() { if (!el || !p) return; if (!p.last) return load(); if (again) return again(); }, pick(id) { p = { id }; all = null; }, crumb: x => (SECTIONS.find(s => s[0] && s[0] === String(x).split('/')[0]) || [])[1] };
})();
