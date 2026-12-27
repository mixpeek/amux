// What the Craft apps that are part of amux share (scheduling.js, analytics.js):
// building the page, calling the server, dialogs and charts. app.js loads it first.
(function () {
  'use strict';
  const base = () => (typeof window.API === 'string' ? window.API : '');
  // Text goes in as text. `html` is only for amux's own icons.
  const h = (tag, props, ...kids) => {
    const e = document.createElement(tag);
    for (const [k, v] of Object.entries(props || {})) {
      if (v == null) continue;
      if (k === 'html') e.innerHTML = v;
      else if (k.startsWith('on') && typeof v === 'function') e.addEventListener(k.slice(2), v);
      else if (k === 'class') e.className = v;
      else if (k in e && k !== 'list' && typeof v !== 'string') e[k] = v;
      else if (v !== false) e.setAttribute(k, v);
    }
    if (tag === 'textarea' && props && props.value != null) e.value = props.value;
    for (const c of kids.flat(3)) if (c != null && c !== false) e.append(c);
    return e;
  };
  const icon = n => h('span', { class: 'ck-i', html: window._icon(n) });
  const btn = (label, onclick, o) => h('button', { type: 'button', class: 'btn' + (o && o.cls ? ' ' + o.cls : ''), onclick, 'aria-label': o && o.name, title: o && o.name, disabled: o && o.disabled },
    o && o.icon && icon(o.icon), label);
  async function call(path, method, body) {
    let r;
    try {
      r = await fetch(base() + path, { method: method || (body ? 'POST' : 'GET'), headers: window._authHeaders(body ? { 'Content-Type': 'application/json' } : {}), body: body ? JSON.stringify(body) : undefined });
    } catch (e) { console.warn('[craft-kit] verdict=request_failed', path, e); throw new Error('amux did not answer. Try again.'); }
    const d = await r.json().catch(() => ({}));
    if (!r.ok) throw Object.assign(new Error(d.error || 'That did not work (HTTP ' + r.status + ').'), { code: d.code });
    return d;
  }
  // Run a press: the button is busy until it ends, and a refusal is said.
  const press = fn => async e => {
    const b = e && e.currentTarget;
    if (b) { b.disabled = true; b.setAttribute('aria-busy', 'true'); }
    try { return await fn(e); } catch (x) { console.warn('[craft-kit] verdict=action_refused', x); window.showToast(x.message); }
    finally { if (b) { b.disabled = false; b.removeAttribute('aria-busy'); } }
  };
  // { close }. `save(close)` may throw: the reason shows in the dialog.
  function dialog(title, body, o) {
    const err = h('p', { class: 'ck-err', role: 'alert' }), was = document.activeElement;
    const close = () => { over.remove(); if (was && was.focus) was.focus(); };
    const go = async e => { if (e) e.preventDefault(); err.textContent = ''; save.disabled = true; try { await o.save(close); } catch (x) { console.warn('[craft-kit] verdict=dialog_refused', x); err.textContent = x.message; } save.disabled = false; };
    const save = h('button', { type: 'submit', class: 'btn primary' }, (o && o.label) || 'Save');
    const box = h('form', { class: 'modal ck-dialog' + (o && o.wide ? ' ck-wide' : ''), role: 'dialog', 'aria-modal': 'true', 'aria-label': title, onsubmit: go },
      h('div', { class: 'ck-dialog-top' }, h('h2', {}, title), btn('', close, { icon: 'x', name: 'Close', cls: 'craft-icon-btn' })), h('div', { class: 'ck-dialog-body' }, body), err,
      h('div', { class: 'ck-row ck-end' }, o && o.extra, btn(o && o.save ? 'Cancel' : 'Close', close), o && o.save && save));
    const over = h('div', { class: 'modal-overlay', onclick: e => { if (e.target === over) close(); }, onkeydown: e => { if (e.key === 'Escape') { e.stopPropagation(); close(); } } }, box);
    over.style.display = 'flex';
    document.body.append(over);
    const first = box.querySelector('.ck-dialog-body input,.ck-dialog-body select,.ck-dialog-body textarea');
    if (first) first.focus();
    return { close, box };
  }
  const field = (label, control, hint) => h('label', { class: 'ck-field' }, h('span', {}, label), control, hint && h('small', { class: 'craft-dim' }, hint));
  const input = (value, o) => h('input', Object.assign({ class: 'input', value: value == null ? '' : String(value) }, o));
  const select = (value, opts, o) => h('select', Object.assign({ class: 'input' }, o), opts.map(([v, t]) => h('option', { value: String(v), selected: String(v) === String(value) }, t)));
  const check = (label, on, onchange) => h('label', { class: 'ck-check' }, h('input', { type: 'checkbox', checked: !!on, onchange }), h('span', {}, label));
  const tabs = (list, cur, go, label) => h('div', { class: 'art-seg ck-tabs', role: 'group', 'aria-label': label }, list.map(([k, t]) => h('button', { type: 'button', 'data-v': k, 'aria-pressed': String(k === cur), onclick: () => go(k) }, t)));
  const empty = (title, text, action) => h('div', { class: 'ck-empty' }, h('b', {}, title), h('p', { class: 'craft-dim' }, text), action);
  const table = (heads, rows, o) => h('div', { class: 'ck-scroll' }, h('table', { class: 'ck-table' }, h('thead', {}, h('tr', {}, heads.map((t, i) => h('th', { class: o && o.num && o.num.includes(i) ? 'ck-num' : null }, t)))),
    h('tbody', {}, rows.map(r => h('tr', {}, r.map((c, i) => h('td', { class: o && o.num && o.num.includes(i) ? 'ck-num' : null }, c)))))));

  // ── Charts ──────────────────────────────────────────────────────────────
  const NS = 'http://www.w3.org/2000/svg';
  const s = (tag, a, ...kids) => { const e = document.createElementNS(NS, tag); for (const [k, v] of Object.entries(a || {})) if (v != null) e.setAttribute(k, v); e.append(...kids); return e; };
  const num = n => n == null ? '' : Math.abs(n) >= 1e6 ? +(n / 1e6).toFixed(1) + 'M' : Math.abs(n) >= 1e4 ? +(n / 1e3).toFixed(1) + 'K' : (+n.toFixed(2)).toLocaleString();
  const nice = m => { if (m <= 4) return Math.max(1, Math.ceil(m)); const p = 10 ** Math.floor(Math.log10(m)); return [1, 2, 2.5, 5, 10].map(x => x * p).find(x => x >= m); };
  // A curve through every point that never swings past one (Fritsch and Carlson), so a
  // smooth line shows no peak that is not in the numbers. One path piece per gap.
  function curve(P) {
    const n = P.length, d = [], m = [];
    for (let i = 0; i < n - 1; i++) d.push((P[i + 1][1] - P[i][1]) / (P[i + 1][0] - P[i][0]));
    for (let i = 0; i < n; i++) m.push(i === 0 ? d[0] : i === n - 1 ? d[n - 2] : d[i - 1] * d[i] <= 0 ? 0 : 2 * d[i - 1] * d[i] / (d[i - 1] + d[i]));
    return d.map((_, i) => { const k = (P[i + 1][0] - P[i][0]) / 3; return 'C' + [P[i][0] + k, P[i][1] + m[i] * k, P[i + 1][0] - k, P[i + 1][1] - m[i + 1] * k, P[i + 1][0], P[i + 1][1]].map(v => v.toFixed(2)).join(' '); });
  }
  // Lines or bars over time. series: [{name, data, faint}], labels: one per point.
  // One y axis. Eight series at most: the rest are in the table below the chart.
  function chart(series, labels, o) {
    o = o || {};
    const phone = window.innerWidth < 600, W = phone ? 340 : o.small ? 480 : 760, H = phone ? 210 : o.small ? 230 : 260, L = 44, R = 12, T = 10, B = 26, list = series.slice(0, 8), n = labels.length;
    const all = list.flatMap(x => x.data), sum = (i, sign) => list.reduce((a, x) => a + (Math.sign(x.data[i]) === sign ? x.data[i] : 0), 0), idx = labels.map((_, i) => i);
    let top = nice(o.stack ? Math.max(1, ...idx.map(i => sum(i, 1))) : Math.max(1, ...all)), low = Math.min(0, ...(o.stack ? idx.map(i => sum(i, -1)) : all)), bottom = low < 0 ? -nice(-low) : 0;
    // `o.fine`: up to five steps on the axis, whole numbers only, and smooth lines.
    let ticks = bottom < 0 ? [bottom, 0, top] : [0, top / 2, top];
    if (o.fine && !bottom) { const m = Math.max(1, ...(o.stack ? idx.map(i => sum(i, 1)) : all)), e = 10 ** Math.floor(Math.log10(m / 5)), step = Math.max(1, [1, 2, 5, 10].map(v => v * e).find(v => v * 5 >= m)); top = step * Math.ceil(m / step); ticks = Array.from({ length: Math.round(top / step) + 1 }, (_, i) => i * step); }
    const band = (W - L - R) / Math.max(1, n), x = i => o.bars || o.stack ? L + band * (i + 0.5) : n < 2 ? (L + W - R) / 2 : L + (W - L - R) * i / (n - 1), y = v => T + (H - T - B) * (1 - (v - bottom) / (top - bottom));
    const g = s('svg', { viewBox: `0 0 ${W} ${H}`, class: 'ck-chart', role: 'img', 'aria-label': (o.label || 'Chart') + ': ' + list.map(q => q.name).join(', ') });
    for (const v of ticks) g.append(s('line', { x1: L, x2: W - R, y1: y(v), y2: y(v), class: v === 0 ? 'ck-base' : 'ck-gridline' }), s('text', { x: L - 8, y: y(v) + 4, class: 'ck-tick', 'text-anchor': 'end' }, num(v)));
    const every = Math.ceil(n / Math.floor(W / 100));
    idx.forEach(i => { if (i % every === 0) { const last = i && x(i) > W - 24; g.append(s('text', { x: last ? W : x(i), y: H - 6, class: 'ck-tick', 'text-anchor': last ? 'end' : 'middle' }, labels[i])); } });
    if (o.stack || o.bars) {
      const up = idx.map(() => 0), dn = idx.map(() => 0), w = Math.min(o.stack ? 36 : 28, band * 0.8 / (o.stack ? 1 : list.length));
      list.forEach((q, k) => q.data.forEach((v, i) => {
        if (!v) return;
        const from = o.stack ? (v > 0 ? up[i] : dn[i]) : 0, to = from + v;
        if (o.stack) { if (v > 0) up[i] = to; else dn[i] = to; }
        const a = Math.min(y(from), y(to)), left = o.stack ? x(i) - w / 2 : x(i) - w * list.length / 2 + k * w;
        g.append(s('rect', { x: left, y: a, width: Math.max(1, w - 2), height: Math.max(1, Math.abs(y(from) - y(to)) - (o.stack ? 1 : 0)), rx: 3, class: 'ck-s' + (k + 1) }));
      }));
    } else list.forEach((q, k) => {
      const cls = 'ck-line ck-l' + ((q.slot == null ? k : q.slot) + 1) + (q.faint ? ' ck-faint' : '');
      // Today is not over, so its stretch is dashed.
      const pts = q.data.map((v, i) => x(i) + ',' + y(v)), open = o.open && !q.faint && n > 2;
      if (o.fine && n > 2) {
        const c = curve(q.data.map((v, i) => [x(i), y(v)]));
        g.append(s('path', { d: 'M' + pts[0] + (open ? c.slice(0, -1) : c).join(''), class: cls }));
        if (open) g.append(s('path', { d: 'M' + pts[n - 2] + c[n - 2], class: cls + ' ck-dash' }));
      } else {
        g.append(s('polyline', { points: (open ? pts.slice(0, -1) : pts).join(' '), class: cls }));
        if (open) g.append(s('polyline', { points: pts.slice(-2).join(' '), class: cls + ' ck-dash' }));
      }
      if (n === 1) g.append(s('circle', { cx: x(0), cy: y(q.data[0]), r: 4, class: 'ck-s' + (k + 1) }));
    });
    // A note about a moment: a line at its place, and its words in the hover.
    const said = {};
    for (const m of o.marks || []) { (said[m.i] = said[m.i] || []).push(m.text); g.append(s('line', { x1: x(m.i), x2: x(m.i), y1: T, y2: H - B, class: 'ck-mark' }, s('title', {}, m.text))); }
    const cross = s('line', { y1: T, y2: H - B, class: 'ck-cross', visibility: 'hidden' }), tip = h('div', { class: 'ck-tip', hidden: true });
    g.append(cross);
    const wrap = h('div', { class: 'ck-plot' }, g, tip);
    wrap.addEventListener('pointermove', e => {
      const r = g.getBoundingClientRect(), px = (e.clientX - r.left) / r.width * W, i = Math.max(0, Math.min(n - 1, o.bars || o.stack ? Math.floor((px - L) / band) : Math.round((px - L) / ((W - L - R) / Math.max(1, n - 1)))));
      cross.setAttribute('x1', x(i)); cross.setAttribute('x2', x(i)); cross.setAttribute('visibility', 'visible');
      tip.replaceChildren(h('b', {}, labels[i]), ...list.map((q, k) => h('div', {}, h('i', { class: 'ck-key ck-k' + ((q.slot == null ? k : q.slot) + 1) + (q.faint ? ' ck-faint' : '') }), q.name, h('b', {}, num(q.data[i])))), ...(said[i] || []).slice(0, 4).map(t => h('div', { class: 'craft-dim' }, t)));
      tip.hidden = false;
      const at = x(i) / W * 100; tip.style.left = at + '%'; tip.style.transform = at > 60 ? 'translateX(calc(-100% - 10px))' : 'translateX(10px)';
    });
    wrap.addEventListener('pointerleave', () => { tip.hidden = true; cross.setAttribute('visibility', 'hidden'); });
    return h('div', {}, wrap, list.length > 1 && h('div', { class: 'ck-legend' }, list.map((q, k) => h('span', {}, h('i', { class: 'ck-key ck-k' + ((q.slot == null ? k : q.slot) + 1) + (q.faint ? ' ck-faint' : '') }), q.name))));
  }
  // An address only this network can open: a tailnet, a LAN, this machine.
  const isPrivate = url => { try { const n = new URL(url, location.href).hostname; return /(^|\.)(localhost|local|internal)$|\.ts\.net$|^(127|10)\.|^192\.168\.|^172\.(1[6-9]|2\d|3[01])\.|^100\.(6[4-9]|[7-9]\d|1[01]\d|12[0-7])\./.test(n) || !n.includes('.'); } catch (e) { console.warn('[craft-kit] address not read', e); return false; } };
  const copy = (text, said) => window._copyTextWithToast(text, said || 'Copied');
  const pct = (a, b) => b ? (100 * a / b).toFixed(1) + '%' : '0%';
  // Rounded once, first: rounding only the seconds would show 119.7 as 1m 60s.
  const mins = s => { const n = Math.round(s); return Math.floor(n / 60) + 'm ' + n % 60 + 's'; };
  // One number on a card, with what to know about it underneath.
  const stat = (title, value, note) => h('div', { class: 'ck-card ck-stat' }, h('span', { class: 'craft-dim' }, title), h('b', {}, value), note && h('span', { class: 'craft-dim' }, note));
  window.AmuxKit = { h, icon, btn, call, press, dialog, field, input, select, check, tabs, empty, table, chart, num, pct, mins, stat, copy, isPrivate };
})();
