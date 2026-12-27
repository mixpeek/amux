// A worker's Monitoring tab: what it used, what it did and what failed, over one
// time range. The graphs are the Metrics tab's own (_htCard and _htMark in app.js),
// and its limits are the rows its Configurations tab has (_workerResourcesHTML).
//
// Loaded by app.js on first open. AmuxMonitoring.show(el, worker) draws or refreshes.
// Data: /api/sessions/<worker>/monitoring and /monitoring/moment (api/worker_monitor.rs).
(function () {
  'use strict';
  const RANGES = [[3, '3 hours'], [24, 'Day'], [168, 'Week']];   // the samples are kept for a week
  const KEY = 'amux_worker_monitoring_range';
  const CHARTS = [
    { id: 'cores', title: 'CPU cores', key: 'cores', unit: '', dp: 1 },
    { id: 'mem', title: 'Memory', key: 'memory_gb', unit: ' GB', dp: 1 },
    { id: 'procs', title: 'Processes', key: 'processes', unit: '', dp: 0 },
    { id: 'usd', title: 'Spent', key: 'cost_usd', fmt: _fmtUsd },
    { id: 'tokens', title: 'Tokens written', key: 'output_tokens', fmt: _fmtTok },
    { id: 'tools', title: 'Tool calls', key: 'tool_calls', unit: '', dp: 0, also: 'tool_failed', alsoLabel: 'failed' },
    { id: 'wait', title: 'Wait for the model', key: 'model_wait_s', unit: ' s', dp: 1 },
  ];
  const S = { el: null, worker: '', h: 24, data: null, failed: '', at: null, sel: null, moment: null, gen: 0 };
  try { const h = +localStorage.getItem(KEY); if (RANGES.some(r => r[0] === h)) S.h = h; } catch (e) { /* private mode */ }

  const base = w => '/api/sessions/' + encodeURIComponent(w) + '/monitoring';
  const url = w => base(w) + '?since_h=' + S.h;
  const took = ms => ms == null ? '' : ms < 1000 ? Math.round(ms) + ' ms' : ms < 60000 ? (ms / 1000).toFixed(1) + ' s' : ms < 3600000 ? Math.floor(ms / 60000) + 'm ' + Math.floor(ms / 1000) % 60 + 's' : _fmtDur(ms);
  const day = ts => new Date(ts * 1000).toDateString() === new Date().toDateString() ? {} : { month: 'short', day: 'numeric' };
  const when = ts => new Date(ts * 1000).toLocaleString(undefined, { hour: 'numeric', minute: '2-digit', ...day(ts) });
  const many = (n, one) => n.toLocaleString() + ' ' + one + (n === 1 ? '' : 's');
  async function read(path) {
    const r = await fetch(API + path, { headers: _authHeaders() });
    if (!r.ok) throw new Error('the server answered ' + r.status);
    return r.json();
  }

  async function show(el, worker) {
    if (S.el !== el) { S.el = el; listen(el); }
    if (S.worker !== worker) Object.assign(S, { worker, data: null, failed: '', at: null, sel: null, moment: null });
    if (!S.data) draw();
    const gen = ++S.gen;
    _workerResourcesLoad(worker);   // fills its own rows when it answers
    let d = null, failed = '';
    try { d = await read(url(worker)); } catch (e) { failed = e.message; }
    if (gen !== S.gen || _peekStale(worker, 'monitoring')) return;
    S.failed = failed;
    if (d) S.data = d;
    draw();
  }

  // What needs a person, first. No telemetry is not the same as nothing failed.
  function todo(d) {
    const t = d.totals, out = [], last = d.problems.find(p => p.kind === 'model');
    if (t.model_errors) out.push({ text: many(t.model_errors, 'model request') + ' failed.' + (last && last.error ? ' The latest said: ' + last.error : ''), peekTab: 'terminal', label: 'Open terminal' });
    if (t.tool_calls >= 10 && t.tool_failed / t.tool_calls >= 0.25) out.push({ text: `${t.tool_failed} of its ${many(t.tool_calls, 'tool call')} failed. The latest are listed below.` });
    return _metricsTodo(out, d.sources.activity.measured ? 'No model request failed, and few tool calls did.' : '');
  }
  function cards(d) {
    const t = d.totals, out = [];
    const card = (title, value, sub) => out.push(`<div class="metrics-card" data-mon="${esc(title)}"><div class="metrics-card-title">${esc(title)}</div><div class="metrics-card-value">${esc(value)}</div><div class="metrics-card-sub">${esc(sub)}</div></div>`);
    if (t.cost_usd != null) card('Spent', _fmtUsd(t.cost_usd), t.cost_from === 'cli' ? 'as its CLI reports it' : 'estimated from its tokens');
    if (t.output_tokens != null) card('Tokens written', _fmtTok(t.output_tokens), '');
    if (t.tool_calls != null) card('Tool calls', t.tool_calls.toLocaleString(), t.tool_failed ? t.tool_failed.toLocaleString() + ' failed' : 'none failed');
    if (t.model_requests) card('Model requests', t.model_requests.toLocaleString(), t.model_wait_s + ' s each on average');
    return out.length ? '<div class="metrics-cards">' + out.join('') + '</div>' : '';
  }
  // Said once, for each thing that has no graph.
  function missing(d) {
    const why = Object.values(d.sources).filter(s => !s.measured).map(s => s.why_unmeasured);
    return why.length && d.measured ? '<div class="ui-help">Not shown: ' + esc(why.join('; ')) + '.</div>' : '';
  }
  const table = (head, rows) => `<div class="metrics-table-wrap"><table class="metrics-table"><thead><tr>${head.map(h => '<th>' + h + '</th>').join('')}</tr></thead><tbody>${rows.join('')}</tbody></table></div>`;
  function problems(d) {
    if (d.problems_unread) return '<div class="metrics-failed">The failures could not be read: ' + esc(d.problems_unread) + '</div>';
    if (!d.problems.length) return '';
    return '<div class="metrics-section-title">Latest failures</div>' + table(['When', 'What', 'It said'], d.problems.map(p =>
      `<tr class="mon-row" data-problem="${p.kind}"><td>${esc(when(p.ts))}</td><td>${p.kind === 'model' ? 'Model request' : esc(p.tool)}</td>
        <td class="mon-said">${esc(p.error || 'No reason was given')}${p.status ? ' (' + p.status + ')' : ''}${p.ms ? ' · after ' + took(p.ms) : ''}</td></tr>`));
  }
  function moment() {
    if (!S.sel) return '';
    const m = S.moment, head = `<div class="metrics-card ht-moment"><div class="ht-top"><b>What it was running around ${esc(_htTime((S.sel[0] + S.sel[1]) / 2, true))}</b><button type="button" class="btn btn-sm" data-mon-close>Close</button></div>`;
    if (!m) return head + '<div class="metrics-loading">Looking…</div></div>';
    if (!m.measured) return head + '<div class="reclaim-safe-text">Not known: ' + esc(m.why_unmeasured) + '.</div></div>';
    return head + table(['Tool', 'Took', 'Result'], m.calls.map(k =>
      `<tr data-call="${esc(k.tool)}"><td>${esc(k.tool)}</td><td>${took(k.ms) || 'not timed'}</td><td class="mon-said">${k.ok === false ? '<span class="ht-critical">' + esc(k.error || 'Failed') + '</span>' : k.ok ? 'Done' : 'Not reported'}</td></tr>`))
      + (m.n_considered > m.calls.length ? `<div class="ui-help">The longest ${m.calls.length} of ${m.n_considered} calls.</div>` : '') + '</div>';
  }
  const hint = () => 'Click a graph to see what it was running then.';

  function draw() {
    const d = S.data, ready = d && d.since_h === S.h;
    const graphs = ready ? CHARTS.map(c => _htCard(c, d, S.sel)).join('') : '';
    const body = !ready ? (S.failed ? '' : '<div class="metrics-loading ht-wait">Loading…</div>')
      : !d.measured ? '<div class="metrics-loading">Nothing is recorded for this worker in this range. Readings start when it runs.</div>'
      : todo(d) + cards(d) + `<div class="ui-help ht-hint" data-mon-when>${hint()}</div><div class="ht-grid">${graphs}</div>` + missing(d) + moment() + problems(d);
    S.el.innerHTML = `<div class="dsk-an-head"><h2>Over time</h2><div class="art-seg" role="group" aria-label="Time range">${RANGES.map(([h, t]) =>
      `<button type="button" aria-pressed="${S.h === h}" data-mon-range="${h}">${t}</button>`).join('')}</div></div>
      ${S.failed ? `<div class="metrics-failed">Could not load: ${esc(S.failed)}. <button type="button" class="btn btn-sm" data-mon-retry>Try again</button></div>` : ''}${body}
      <div class="metrics-section-title">Priority and limits</div><div data-worker-resources="${esc(S.worker)}">${_workerResourcesHTML(S.worker)}</div>`;
    if (ready && S.at != null) point(S.at);
  }
  function point(i) {
    const d = S.data;
    S.at = i;
    if (!d || !S.el.querySelector('.ht-grid')) return;
    _htMark(S.el, d, CHARTS, i);
    const when = S.el.querySelector('[data-mon-when]');
    when.textContent = i == null ? hint() : _htTime(d.ts[i], true) + ', the highest reading or the total of ' + many(d.step_s / 60, 'minute');
  }
  async function pick(i) {
    const d = S.data, worker = S.worker, sel = S.sel = [d.ts[i], Math.min(d.ts[i] + d.step_s, d.to)];
    S.moment = null;
    draw();
    let m;
    try { m = await read(base(worker) + '/moment?from=' + sel[0] + '&to=' + sel[1]); } catch (e) { m = { measured: false, why_unmeasured: e.message }; }
    if (S.sel !== sel || S.worker !== worker) return;
    S.moment = m;
    draw();
    S.el.querySelector('.ht-moment')?.scrollIntoView({ block: 'nearest', behavior: 'smooth' });
  }
  function range(h) {
    Object.assign(S, { h, at: null, sel: null, moment: null, failed: '' });
    try { localStorage.setItem(KEY, h); } catch (e) { /* private mode */ }
    draw();
    show(S.el, S.worker);
  }
  function listen(el) {
    el.addEventListener('click', e => {
      const b = e.target.closest('[data-mon-range]'), svg = e.target.closest('.ht-svg');
      if (b) range(+b.dataset.monRange);
      else if (e.target.closest('[data-mon-retry]')) { S.failed = ''; draw(); show(S.el, S.worker); }
      else if (e.target.closest('[data-mon-close]')) { S.sel = S.moment = null; draw(); }
      else if (svg) pick(_htIndex(svg, e.clientX, S.data));
    });
    el.addEventListener('pointermove', e => {
      if (e.pointerType !== 'mouse') return;
      const svg = e.target.closest('.ht-svg'), i = svg ? _htIndex(svg, e.clientX, S.data) : null;
      if (i !== S.at) point(i);
    });
    el.addEventListener('pointerleave', () => { if (S.at != null) point(null); });
    el.addEventListener('focusout', () => { if (S.at != null) point(null); });
    el.addEventListener('keydown', e => {
      if (!e.target.closest('.ht-svg')) return;
      const last = S.data.ts.length - 1, i = S.at == null ? last : S.at;
      if (e.key === 'ArrowLeft') point(Math.max(0, S.at == null ? last : i - 1));
      else if (e.key === 'ArrowRight') point(Math.min(last, i + 1));
      else if (e.key === 'Enter' || e.key === ' ') pick(i);
      else return;
      e.preventDefault();
    });
  }
  // A refresh waits while a graph is being read.
  window.AmuxMonitoring = { show, url, pointing: () => S.at != null };
})();
