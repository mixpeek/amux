/* A small amux that runs entirely in this page (the homepage hero, and any <div data-mini-amux>).
   The workers are simulated: a request is matched to one of the jobs in plan(), which really edits the sample
   shop's files, checks them and asks before publishing. Nothing is sent anywhere. State stays in localStorage.
   plan(), checks(), files() and diff() are pure and tested by tests/site-mini.test.mjs. */
(function (root) {
  'use strict';
  var KEY = 'amux-mini-1';
  var COLORS = { orange: '#E8590C', red: '#C92A2A', green: '#2B8A3E', teal: '#0D7377', blue: '#1C7ED6', navy: '#1B2A4A', purple: '#7048E8', pink: '#D6336C', yellow: '#FFD43B', gold: '#E0A526', black: '#17191A', white: '#FFFFFF', gray: '#6B7280', grey: '#6B7280', brown: '#7A4B2A', cream: '#FBF3E4', beige: '#F1E6D2', mint: '#CDEBDD', lavender: '#E4DCF7', peach: '#FFD9C2' };

  /* ── the sample shop: state in, files out ── */
  function shop() {
    return { name: 'Earlybird Coffee', headline: 'Good coffee, early.', banner: '', hours: '', button: { text: 'Order ahead', color: '#0D7377', ink: '#FFFFFF' }, bg: '#FFFDF8', ink: '#17191A',
      menu: [{ n: 'Espresso', p: 3 }, { n: 'Cappuccino', p: 4.5 }, { n: 'Cinnamon bun', p: 4 }] };
  }
  function copy(o) { return JSON.parse(JSON.stringify(o)); }
  function esc(s) { return String(s).replace(/[&<>"']/g, function (c) { return { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]; }); }
  function money(p) { return '$' + Number(p).toFixed(2); }
  function files(s) {
    var h = ['<title>' + esc(s.name) + '</title>', '<link rel="stylesheet" href="style.css">'];
    if (s.banner) h.push('<p class="banner">' + esc(s.banner) + '</p>');
    h.push('<header>' + esc(s.name) + '</header>', '<h1>' + esc(s.headline) + '</h1>', '<button>' + esc(s.button.text) + '</button>');
    if (s.hours) h.push('<p class="hours">' + esc(s.hours) + '</p>');
    h.push('<ul id="menu"></ul>');
    return {
      'index.html': h.join('\n'),
      'style.css': ['body { background: ' + s.bg + '; color: ' + s.ink + '; }', 'button { background: ' + s.button.color + '; color: ' + s.button.ink + '; }'].join('\n'),
      'menu.json': '[\n' + s.menu.map(function (m) { return '  { "name": ' + JSON.stringify(m.n) + ', "price": ' + Number(m.p).toFixed(2) + ' }'; }).join(',\n') + '\n]'
    };
  }
  function page(s) {
    var line = mixHex(s.bg, s.ink, .16);
    return '<!doctype html><meta charset="utf-8"><meta name="viewport" content="width=device-width"><style>*{box-sizing:border-box}body{margin:0;font:15px/1.5 system-ui,sans-serif;background:' + s.bg + ';color:' + s.ink + '}main{padding:18px 20px 28px}.banner{margin:0;padding:9px 20px;text-align:center;font-size:13.5px;border-bottom:1px solid ' + line + '}header{font-weight:600;font-size:14px}h1{font-size:30px;line-height:1.1;letter-spacing:-.03em;margin:22px 0 16px;font-weight:600;overflow-wrap:anywhere}button{border:0;border-radius:99px;padding:11px 20px;font:600 15px system-ui,sans-serif;background:' + s.button.color + ';color:' + s.button.ink + '}.hours{margin:14px 0 0;font-size:14px}ul{list-style:none;padding:0;margin:22px 0 0}li{display:flex;justify-content:space-between;gap:12px;padding:10px 0;border-top:1px solid ' + line + '}</style>' +
      (s.banner ? '<p class="banner">' + esc(s.banner) + '</p>' : '') + '<main><header>' + esc(s.name) + '</header><h1>' + esc(s.headline) + '</h1><button type="button">' + esc(s.button.text) + '</button>' + (s.hours ? '<p class="hours">' + esc(s.hours) + '</p>' : '') +
      '<ul>' + s.menu.map(function (m) { return '<li><span>' + esc(m.n) + '</span><span>' + money(m.p) + '</span></li>'; }).join('') + '</ul></main>';
  }

  /* ── color math and the checks a change must pass ── */
  function rgb(h) { return [1, 3, 5].map(function (i) { return parseInt(h.slice(i, i + 2), 16); }); }
  function mixHex(a, b, f) { a = rgb(a); b = rgb(b); return '#' + a.map(function (v, i) { return ('0' + Math.round(v + (b[i] - v) * f).toString(16)).slice(-2); }).join(''); }
  function lum(h) { var c = rgb(h).map(function (v) { v /= 255; return v <= .03928 ? v / 12.92 : Math.pow((v + .055) / 1.055, 2.4); }); return .2126 * c[0] + .7152 * c[1] + .0722 * c[2]; }
  function contrast(a, b) { var x = lum(a), y = lum(b); return (Math.max(x, y) + .05) / (Math.min(x, y) + .05); }
  function inkFor(bg) { return contrast(bg, '#FFFFFF') >= contrast(bg, '#17191A') ? '#FFFFFF' : '#17191A'; }
  function checks(s) {
    var names = s.menu.map(function (m) { return m.n.toLowerCase(); }), bc = contrast(s.button.color, s.button.ink), pc = contrast(s.bg, s.ink);
    return [
      { name: 'headline is there and fits', ok: s.headline.length > 0 && s.headline.length <= 60, why: 'headline is ' + s.headline.length + ' characters, the limit is 60' },
      { name: 'button text can be read', ok: bc >= 4.5, why: 'button text contrast is ' + bc.toFixed(1) + ', it needs 4.5' },
      { name: 'page text can be read', ok: pc >= 4.5, why: 'page text contrast is ' + pc.toFixed(1) + ', it needs 4.5' },
      { name: 'every item has a price', ok: s.menu.every(function (m) { return m.p > 0 && m.p < 1000; }), why: 'an item has no sensible price' },
      { name: 'no item is listed twice', ok: names.every(function (n, i) { return names.indexOf(n) === i; }), why: 'an item is on the menu twice' }
    ];
  }

  /* ── line diff between two versions of the files ── */
  function diff(a, b) {
    var out = [];
    Object.keys(b).forEach(function (f) {
      if (a[f] === b[f]) return;
      var x = (a[f] || '').split('\n'), y = b[f].split('\n'), t = [], i, j, d = [];
      for (i = x.length; i >= 0; i--) { t[i] = []; for (j = y.length; j >= 0; j--) t[i][j] = i === x.length || j === y.length ? 0 : x[i] === y[j] ? t[i + 1][j + 1] + 1 : Math.max(t[i + 1][j], t[i][j + 1]); }
      i = j = 0; while (i < x.length || j < y.length) { if (i < x.length && j < y.length && x[i] === y[j]) { i++; j++; } else if (i < x.length && (j >= y.length || t[i + 1][j] >= t[i][j + 1])) d.push('- ' + x[i++].trim()); else d.push('+ ' + y[j++].trim()); }
      out.push({ file: f, lines: d });
    });
    return out;
  }

  /* ── what a request means. Returns {msg, change(site)}, {test:true}, {undo:true} or null ── */
  function clean(s, max) { return s.trim().replace(/^["'“”‘’]+|["'“”‘’]+$/g, '').replace(/\s+/g, ' ').trim().slice(0, max || 60); }
  function title(s) { s = clean(s, 40); return s.charAt(0).toUpperCase() + s.slice(1); }
  function colorIn(t) { var h = t.match(/#([0-9a-f]{6}|[0-9a-f]{3})\b/i); if (h) { h = h[1]; if (h.length === 3) h = h.replace(/./g, '$&$&'); return ['#' + h.toUpperCase(), '#' + h.toUpperCase()]; } var k = Object.keys(COLORS).filter(function (c) { return new RegExp('\\b' + c + '\\b', 'i').test(t); })[0]; return k ? [k, COLORS[k]] : null; }
  function itemIn(t, s) { t = t.toLowerCase(); return s.menu.filter(function (m) { return t.indexOf(m.n.toLowerCase()) >= 0; }).sort(function (a, b) { return b.n.length - a.n.length; })[0]; }
  function plan(text, site) {
    var t = text.trim().replace(/[.!]+$/, ''), l = t.toLowerCase(), m, c, it;
    if (/^(please )?(undo|revert|roll ?back|go back)\b/.test(l)) return { undo: true, msg: 'Undo the last change' };
    if (/^(please )?(re)?(run|do) (the |all )?(tests?|checks?)\b|^(test|check)( the)?( site| shop| page)?$|\b(run|check) the (tests|site)\b/.test(l)) return { test: true, msg: 'Run the tests' };
    if ((m = t.match(/\bbutton\b.*?\b(?:to say|say|says|text to|label to|read|reads)\b:?\s*(.+)$/i))) { var bt = clean(m[1], 28); return bt ? { msg: 'Button says "' + bt + '"', change: function (s) { s.button.text = bt; } } : null; }
    if ((m = t.match(/\b(?:headline|heading|title|h1)\b.*?(?:\bto\b|\bsay\b|\bsays\b|:)\s*(.+)$/i))) { var hl = clean(m[1], 90); return hl ? { msg: 'Headline: ' + hl, change: function (s) { s.headline = hl; } } : null; }
    if ((m = t.match(/\b(?:rename|call)\b(?: the)?(?: shop| caf[eé]| site| store)?(?: to| it)?\s+(.+)$/i))) { var nm = clean(m[1], 32); return { msg: 'Rename the shop to ' + nm, change: function (s) { s.name = nm; } }; }
    if (/\b(remove|delete|drop|hide|take down)\b.*\b(banner|notice|announcement)\b/.test(l)) return { msg: 'Remove the banner', change: function (s) { s.banner = ''; } };
    if ((m = t.match(/\b(?:banner|notice|announcement)\b(?:.*?\b(?:saying|says|say|that|with|to|about)\b|:)?\s*(.*)$/i))) { var bn = clean(m[1], 70) || 'Closed on Monday for a deep clean'; return { msg: 'Banner: ' + bn, change: function (s) { s.banner = bn; } }; }
    if (/\b(remove|delete|drop|hide)\b.*\bhours\b/.test(l)) return { msg: 'Remove the opening hours', change: function (s) { s.hours = ''; } };
    if (/\b(hours|opening times?)\b|\bopen (from|at|until)\b/.test(l)) {
      m = l.match(/(\d{1,2})(?::(\d\d))?\s*(am|pm)?\s*(?:to|until|till|-|–)\s*(\d{1,2})(?::(\d\d))?\s*(am|pm)?/);
      var hrs = m ? 'Open every day, ' + m[1] + (m[2] ? ':' + m[2] : '') + ' ' + (m[3] || 'am') + ' to ' + m[4] + (m[5] ? ':' + m[5] : '') + ' ' + (m[6] || 'pm') : 'Open every day, 7 am to 3 pm';
      return { msg: 'Opening hours: ' + hrs.replace('Open every day, ', ''), change: function (s) { s.hours = hrs; } };
    }
    if (/\bdark\b/.test(l) && !/\bbutton\b/.test(l)) return { msg: 'Dark mode', change: function (s) { s.bg = '#14201F'; s.ink = '#F3EFE6'; } };
    if (/\blight (mode|theme)\b|^(make it )?light$/.test(l)) return { msg: 'Light mode', change: function (s) { s.bg = '#FFFDF8'; s.ink = '#17191A'; } };
    if ((c = colorIn(t))) {
      if (/\bbutton\b/.test(l)) return { msg: 'Make the button ' + c[0], change: function (s) { s.button.color = c[1]; } };
      if (/\b(background|page|site|bg|it|shop)\b/.test(l)) return { msg: 'Make the page ' + c[0], change: function (s) { s.bg = c[1]; } };
    }
    if ((it = itemIn(t, site))) {
      if (/\b(remove|delete|drop|take off|stop selling|sold out)\b/.test(l)) return { msg: 'Take ' + it.n + ' off the menu', change: function (s) { s.menu = s.menu.filter(function (x) { return x.n !== it.n; }); } };
      if (!/^(please )?add\b/.test(l) && (m = l.match(/\$?\s?(\d+(?:\.\d{1,2})?)\s*(?:dollars?|usd)?\s*$/))) return { msg: it.n + ' is ' + money(m[1]), change: function (s) { s.menu.forEach(function (x) { if (x.n === it.n) x.p = +m[1]; }); } };
    }
    if ((m = t.match(/\b(?:add|sell|offer)\s+(?:an?\s+|some\s+|the\s+)?(.+?)(?:\s+to (?:the |our )?menu)?(?:,?\s+(?:for|at)?\s*\$?\s?(\d+(?:\.\d{1,2})?)(?:\s*(?:dollars?|usd))?)?(?:\s+to (?:the |our )?menu)?$/i)) && (m[2] || /\bmenu\b/i.test(t) || /^(please )?(sell|offer)/i.test(t))) {
      var nn = title(m[1]), pr = m[2] ? +m[2] : 4; return { msg: 'Add ' + nn + ' for ' + money(pr), note: m[2] ? '' : 'You gave no price, so I used $4.00. Say "' + nn + ' is $5" to change it.', change: function (s) { s.menu.push({ n: nn, p: pr }); } };
    }
    return null;
  }
  /* "every 5 minutes, run the tests" or "run the tests every night" */
  function when(text) {
    var m = text.match(/^\s*every\s+(?:(\d+)\s+)?(minute|hour|night|morning|day)s?,?\s+(.+)$/i), what = m && m[3];
    if (!m) { m = text.match(/^(.+?),?\s+every\s+(?:(\d+)\s+)?(minute|hour|night|morning|day)s?\s*$/i); if (!m) return null; what = m[1]; m = [0, m[2], m[3]]; }
    var u = m[2].toLowerCase(), n = Math.max(1, Math.min(59, +(m[1] || 1)));
    return { what: what.trim(), every: u === 'minute' ? n + 'm' : u === 'hour' ? n * 60 + 'm' : u === 'night' ? '21:00' : '07:00' };
  }
  function nextRun(every, now) { if (/m$/.test(every)) return now + parseInt(every, 10) * 60000; var d = new Date(now), p = every.split(':'); d.setHours(+p[0], +p[1], 0, 0); if (d.getTime() <= now) d.setDate(d.getDate() + 1); return d.getTime(); }
  function everyText(e) { if (e === '21:00') return 'Every night at 9 pm'; if (e === '07:00') return 'Every morning at 7 am'; var n = parseInt(e, 10); return n === 1 ? 'Every minute' : n === 60 ? 'Every hour' : n % 60 === 0 ? 'Every ' + n / 60 + ' hours' : 'Every ' + n + ' minutes'; }

  /* The change a request makes to a site, with the button or page text recolored when it could not be read. */
  function build(p, site) {
    var first = copy(site), fixed, notes = []; p.change(first); fixed = copy(first);
    if (contrast(fixed.button.color, fixed.button.ink) < 4.5) { fixed.button.ink = inkFor(fixed.button.color); notes.push('Changed the button text to ' + (fixed.button.ink === '#FFFFFF' ? 'white' : 'dark') + '.'); }
    if (contrast(fixed.bg, fixed.ink) < 4.5) { fixed.ink = inkFor(fixed.bg); notes.push('Changed the page text to ' + (fixed.ink === '#FFFFFF' ? 'white' : 'dark') + '.'); }
    if (fixed.headline.length > 60) { fixed.headline = fixed.headline.slice(0, 60).replace(/\s+\S*$/, ''); notes.push('Shortened the headline to fit.'); }
    var seen = {}; fixed.menu = fixed.menu.filter(function (m) { var k = m.n.toLowerCase(), was = seen[k]; if (was) { was.p = m.p; return false; } seen[k] = m; return true; }); if (fixed.menu.length !== first.menu.length) notes.push('It was already on the menu, so I updated its price.');
    return { first: first, site: fixed, notes: notes };
  }

  var API = { shop: shop, files: files, page: page, checks: checks, diff: diff, plan: plan, when: when, nextRun: nextRun, everyText: everyText, build: build, contrast: contrast };
  if (typeof module !== 'undefined' && module.exports) { module.exports = API; return; }

  /* ────────────────────────── the app ────────────────────────── */
  var AGENTS = ['Claude Code', 'Codex', 'Gemini CLI', 'OpenCode'], COLS = [['todo', 'Queued'], ['doing', 'Working'], ['ask', 'Needs you'], ['done', 'Done']];
  var TRY = ['Make the button purple', 'Add a flat white for $4.50', 'Dark mode', 'Change the headline to Wake up slowly', 'Add a banner saying Free refills today', 'Every 1 minute, run the tests', 'Undo'];
  var SLOW = window.matchMedia && matchMedia('(prefers-reduced-motion: reduce)').matches ? .15 : 1;
  function el(tag, cls, text) { var e = document.createElement(tag); if (cls) e.className = cls; if (text != null) e.textContent = text; return e; }
  function btn(text, cls, fn, label) { var b = el('button', cls || 'mx-b', text); b.type = 'button'; if (label) b.setAttribute('aria-label', label); b.onclick = fn; return b; }
  function hash() { return Math.random().toString(16).slice(2, 9); }

  function seed() {
    return { v: 1, n: 5, site: shop(), past: [], sel: 'web', view: 'workers', scheds: [],
      workers: [{ name: 'web', agent: 'Claude Code', log: [{ k: 'dim', t: 'web is ready. It works on the Earlybird Coffee site.' }] }, { name: 'menu', agent: 'Codex', log: [{ k: 'dim', t: 'menu is ready. It takes the next card on the board.' }] }, { name: 'checks', agent: 'Gemini CLI', log: [{ k: 'dim', t: 'checks is ready.' }] }],
      cards: [{ id: 'SHOP-1', t: 'Make the button orange', col: 'todo', w: 'web' }, { id: 'SHOP-2', t: 'Add a flat white for $4.50', col: 'todo', w: 'menu' }, { id: 'SHOP-3', t: 'Run the tests', col: 'todo', w: 'checks' }, { id: 'SHOP-4', t: 'Add opening hours, 7 to 3', col: 'todo', w: '' }] };
  }
  function load() { try { var s = JSON.parse(localStorage.getItem(KEY)); if (s && s.v === 1 && s.site && s.workers.length) { s.cards.forEach(function (c) { if (c.col === 'doing') c.col = 'todo'; }); return s; } } catch (e) { /* private mode or an old copy: start fresh */ } return null; }

  function mount(host) {
    var S = load() || seed(), busy = {}, visible = true, timers = [], drag = null, side = 'site', file = 'index.html', openCard = '', used = false, tryAt = 0, cta;
    function save() { try { localStorage.setItem(KEY, JSON.stringify(S)); } catch (e) { /* nothing to do: the demo still works for this visit */ } }
    function mark(action) { if (used) return; used = true; cta.hidden = false; try { if (window.posthog && posthog.capture) posthog.capture('mini_amux_used', { action: action }); } catch (e) { /* analytics never breaks the demo */ } }
    function worker(n) { return S.workers.filter(function (w) { return w.name === n; })[0]; }
    function card(id) { return S.cards.filter(function (c) { return c.id === id; })[0]; }
    function asks() { return S.cards.filter(function (c) { return c.col === 'ask'; }); }
    function log(w, k, t) { if (!w) return; w.log.push({ k: k, t: t }); if (w.log.length > 160) { w.log = w.log.slice(-120); drawn = { w: '', n: 0 }; } if (S.sel === w.name) drawLog(); }
    function state(w) { return busy[w.name] ? 'doing' : S.cards.some(function (c) { return c.w === w.name && c.col === 'ask'; }) ? 'ask' : 'idle'; }

    /* ── frame ── */
    host.textContent = ''; host.classList.add('mx'); host.setAttribute('role', 'application'); host.setAttribute('aria-label', 'A small working amux with simulated workers');
    var top = el('div', 'mx-top'), tabs = el('div', 'mx-tabs'), need = btn('', 'mx-need', function () { var a = asks()[0]; if (a) { mark('needs-you'); select(a.w); go('workers'); } });
    var VIEWS = [['workers', 'Workers'], ['board', 'Board'], ['scheds', 'Schedules'], ['site', 'Site']], tabEls = {}, panes = {};
    tabs.setAttribute('role', 'tablist'); VIEWS.forEach(function (v) { var b = btn(v[1], 'mx-tab', function () { mark('tab'); go(v[0]); }); b.setAttribute('role', 'tab'); tabEls[v[0]] = b; tabs.appendChild(b); panes[v[0]] = el('div', 'mx-pane mx-' + v[0]); });
    top.appendChild(tabs); top.appendChild(need); host.appendChild(top); var body = el('div', 'mx-body'); host.appendChild(body); VIEWS.forEach(function (v) { body.appendChild(panes[v[0]]); });
    var foot = el('div', 'mx-foot'); foot.appendChild(el('span', 'mx-note', 'Runs in your browser. The workers are simulated and edit a sample shop.'));
    cta = el('span', 'mx-cta'); cta.hidden = true; cta.setAttribute('data-cta-loc', 'home-mini'); var a1 = el('a', '', 'Run it with real agents'); a1.href = '/start/?source=home-mini'; cta.appendChild(a1); foot.appendChild(cta);
    var full = btn('Expand', 'mx-link', function () { expand(!frame.classList.contains('mx-full')); }), frame = host.closest('.browser') || host;
    foot.appendChild(btn('Reset', 'mx-link', function () { timers.forEach(clearTimeout); timers = []; busy = {}; S = seed(); openCard = ''; drawn = { w: '', n: 0 }; save(); draw(); })); foot.appendChild(full); host.appendChild(foot);
    function expand(on) { frame.classList.toggle('mx-full', on); document.documentElement.classList.toggle('mx-lock', on); full.textContent = on ? 'Close' : 'Expand'; drawLog(true); if (on) mark('expand'); }
    document.addEventListener('keydown', function (e) { if (e.key === 'Escape' && frame.classList.contains('mx-full')) { expand(false); full.focus(); } });

    /* workers view: list, terminal, side pane */
    var list = el('div', 'mx-list'), term = el('div', 'mx-term'), hd = el('div', 'mx-hd'), out = el('div', 'mx-out'), askBar = el('div', 'mx-ask'), chips = el('div', 'mx-chips'), form = el('form', 'mx-form'), inp = el('input'), sidePane = el('div', 'mx-side');
    out.setAttribute('role', 'log'); out.setAttribute('aria-live', 'polite'); out.tabIndex = 0; out.setAttribute('aria-label', 'Terminal'); inp.type = 'text'; inp.autocomplete = 'off'; inp.maxLength = 160; inp.setAttribute('aria-label', 'Message the worker'); inp.enterKeyHint = 'send';
    var sendB = el('button', 'mx-b p', 'Send'); sendB.type = 'submit'; form.appendChild(inp); form.appendChild(sendB); form.onsubmit = function (e) { e.preventDefault(); var t = inp.value.trim(); if (!t) return; inp.value = ''; mark('message'); say(S.sel, t); };
    [hd, out, askBar, chips, form].forEach(function (x) { term.appendChild(x); }); [list, term, sidePane].forEach(function (x) { panes.workers.appendChild(x); });
    var sideTabs = el('div', 'mx-stabs'), sideBody = el('div', 'mx-sbody'); sidePane.appendChild(sideTabs); sidePane.appendChild(sideBody);
    var bigTabs = el('div', 'mx-stabs'), bigBody = el('div', 'mx-sbody'); panes.site.appendChild(bigTabs); panes.site.appendChild(bigBody);

    /* board view: a composer that keeps focus, and columns */
    function composer(place, label, fn) { var f = el('form', 'mx-form'), i = el('input'), b = el('button', 'mx-b p', 'Add'); i.type = 'text'; i.maxLength = 120; i.placeholder = place; i.setAttribute('aria-label', label); i.autocomplete = 'off'; b.type = 'submit'; f.appendChild(i); f.onsubmit = function (e) { e.preventDefault(); var t = i.value.trim(); if (t) { i.value = ''; fn(t); } }; return { f: f, i: i, b: b }; }
    var bc = composer('Add a card: Add oat milk latte for $5', 'New card', function (t) { mark('card'); addCard(t, ''); draw(); }); bc.f.appendChild(bc.b); panes.board.appendChild(bc.f); var cols = el('div', 'mx-cols'); panes.board.appendChild(cols);
    var sc = composer('What to run: Run the tests', 'What to run', function (t) { mark('schedule'); addSched(t, ev.value, sw.value); }), ev = el('select'), sw = el('select'); ev.setAttribute('aria-label', 'How often'); sw.setAttribute('aria-label', 'Worker');
    ['1m', '5m', '60m', '21:00', '07:00'].forEach(function (x) { var o = el('option', '', everyText(x)); o.value = x; ev.appendChild(o); }); sc.f.classList.add('mx-sform'); sc.f.appendChild(ev); sc.f.appendChild(sw); sc.f.appendChild(sc.b); panes.scheds.appendChild(sc.f); var sl = el('div', 'mx-sl'); panes.scheds.appendChild(sl);

    /* ── actions ── */
    function go(v) { S.view = v; save(); draw(); }
    function select(n) { S.sel = n; drawn = { w: '', n: 0 }; save(); draw(); }
    function addCard(t, w, top) { var c = { id: 'SHOP-' + S.n++, t: t.charAt(0).toUpperCase() + t.slice(1), col: 'todo', w: w || '', at: Date.now() }; if (top) S.cards.unshift(c); else S.cards.push(c); var done = S.cards.filter(function (x) { return x.col === 'done'; }); if (done.length > 14) S.cards.splice(S.cards.indexOf(done[done.length - 1]), 1); save(); return c; }
    function addSched(t, every, w) { S.scheds.push({ id: hash(), t: t.charAt(0).toUpperCase() + t.slice(1), every: every, w: w || S.workers[0].name, on: true, next: nextRun(every, Date.now()), runs: 0 }); save(); draw(); }
    function after(ms, fn) { timers.push(setTimeout(function poll() { if (!visible) { timers.push(setTimeout(poll, 400)); return; } fn(); }, ms * SLOW)); }

    function say(name, text) {
      var w = worker(name), m = text.match(/^@([\w-]+)[,:]?\s+(.+)$/), l = text.toLowerCase(), f, wh;
      if (m) { var to = worker(m[1].toLowerCase()); log(w, 'you', text); if (!to) { log(w, 'dim', 'There is no worker called ' + m[1] + '. Workers: ' + S.workers.map(function (x) { return x.name; }).join(', ') + '.'); return; } log(w, 'dim', 'Passed to ' + to.name + '.'); log(to, 'dim', 'From ' + w.name + ':'); name = to.name; w = to; text = m[2]; l = text.toLowerCase(); }
      log(w, 'you', text);
      if (l === 'clear') { w.log = []; drawn = { w: '', n: 0 }; draw(); return; }
      if (/^(help|\/help|\?|what can you do\??)$/.test(l)) { help(w); return; }
      if (/^(ls|files|list files)$/.test(l)) { log(w, 'out', Object.keys(files(S.site)).join('   ')); return; }
      if ((f = l.match(/^(?:cat|open|show|read)\s+(?:the\s+)?([\w.]+)$/)) && files(S.site)[f[1]]) { files(S.site)[f[1]].split('\n').forEach(function (x) { log(w, 'out', x); }); return; }
      if (/^(git log|log|history)$/.test(l)) { if (!S.past.length) log(w, 'dim', 'Nothing published yet.'); S.past.slice(-6).reverse().forEach(function (p) { log(w, 'out', p.id + '  ' + p.msg + ' (' + p.w + ')'); }); return; }
      if (/^(hi|hello|hey|thanks|thank you)\b/.test(l)) { log(w, 'it', /^thank/.test(l) ? 'Any time.' : 'Hello. Tell me what to change on the shop, or type help.'); return; }
      if ((wh = when(text))) { if (!plan(wh.what, S.site)) { unknown(w); return; } addSched(wh.what, wh.every, w.name); log(w, 'ok', 'Scheduled: ' + wh.what + '. ' + everyText(wh.every) + ', while this page is open.'); draw(); return; }
      if (!plan(text, S.site)) { unknown(w); return; }
      var c = addCard(text, w.name, true); if (busy[w.name]) { log(w, 'dim', c.id + ' is queued. I will start it next.'); draw(); } else start(w, c);
    }
    function help(w) { log(w, 'it', 'I can change the headline, button, colors, menu, prices, hours, banner and name, run the tests, undo, and run any of those on a schedule.'); ['make the button green', 'add an iced tea for $3.50', 'espresso is $3.25', 'headline to Coffee by the park', 'every 5 minutes, run the tests', '@checks run the tests', 'cat menu.json', 'git log'].forEach(function (x) { log(w, 'out', x); }); }
    function unknown(w) { log(w, 'it', 'This demo worker only knows a few jobs, so I cannot do that one. A real worker is Claude Code, Codex or Gemini CLI in your own repo, and can. Type help to see what works here.'); }

    function start(w, c) {
      if (busy[w.name]) return; var p = plan(c.t, S.site); busy[w.name] = c.id; c.col = 'doing'; c.w = w.name; c.p = 12; draw(); log(w, 'cmd', c.id + '  ' + c.t);
      function still() { return busy[w.name] === c.id && card(c.id) === c && c.col === 'doing'; }
      function step(ms, pct, fn) { return function (next) { after(ms, function () { if (!still()) return; c.p = pct; fn(); draw(); next(); }); }; }
      function chain(a) { var i = 0; (function n() { if (i < a.length) a[i++](n); })(); }
      function finish(col, k, t) { delete busy[w.name]; c.col = col; c.at = Date.now(); log(w, k, t); save(); draw(); }
      function report(s) { checks(s).forEach(function (r) { log(w, r.ok ? 'ok' : 'del', (r.ok ? 'pass  ' : 'FAIL  ') + (r.ok ? r.name : r.why)); }); }
      if (!p) { chain([step(900, 60, function () { finish('done', 'dim', 'This demo worker does not know that job, so it left the shop as it is.'); c.skip = 'not a job this demo knows'; })]); return; }
      if (p.test) { chain([step(800, 50, function () { log(w, 'cmd', 'Run tests'); }), step(900, 90, function () { report(S.site); var bad = checks(S.site).filter(function (r) { return !r.ok; }).length; finish('done', bad ? 'warn' : 'ok', bad ? bad + ' of 5 tests failed.' : '5 of 5 tests pass.'); })]); return; }
      if (p.undo) { chain([step(900, 80, function () { var last = S.past.pop(); if (!last) finish('done', 'dim', 'There is nothing to undo yet.'); else { S.site = last.before; finish('done', 'ok', 'Undid "' + last.msg + '". The live shop is back as it was.'); } })]); return; }
      var b = build(p, S.site), d = diff(files(S.site), files(b.first)), bad = checks(b.first).filter(function (r) { return !r.ok; });
      if (!d.length) { chain([step(900, 70, function () { finish('done', 'dim', 'The shop already has that. Nothing to change.'); })]); return; }
      function show(x) { x.forEach(function (f) { log(w, 'cmd', 'Edit ' + f.file); f.lines.slice(0, 8).forEach(function (t) { log(w, t[0] === '+' ? 'add' : 'del', t); }); }); }
      var steps = [step(700, 28, function () { log(w, 'cmd', 'Read ' + d.map(function (f) { return f.file; }).join(', ')); }), step(1000, 50, function () { show(d); }), step(900, 65, function () { log(w, 'cmd', 'Run tests'); if (bad.length) bad.forEach(function (r) { log(w, 'warn', 'FAIL  ' + r.why); }); else log(w, 'ok', '5 of 5 tests pass.'); })];
      if (bad.length) steps.push(step(1000, 80, function () { b.notes.forEach(function (t) { log(w, 'it', t); }); show(diff(files(b.first), files(b.site))); }), step(800, 90, function () { log(w, 'cmd', 'Run tests'); log(w, 'ok', '5 of 5 tests pass.'); }));
      steps.push(step(600, 100, function () { if (p.note) log(w, 'it', p.note); finish('ask', 'warn', 'Ready. Publish it?'); })); chain(steps);
    }
    function answer(c, yes) {
      var w = worker(c.w) || S.workers[0], p = plan(c.t, S.site); c.col = 'done'; c.at = Date.now();
      if (yes && p && p.change) { var b = build(p, S.site), id = hash(); S.past.push({ id: id, msg: p.msg, w: w.name, before: copy(S.site) }); if (S.past.length > 30) S.past.shift(); S.site = b.site; log(w, 'ok', 'Published ' + id + ': ' + p.msg); }
      else { c.skip = 'not published'; log(w, 'dim', yes ? 'The shop changed meanwhile, so there was nothing left to publish.' : 'Dropped. The live shop is unchanged.'); }
      save(); draw();
    }
    function move(c, col) {
      if (c.col === col) return; if (busy[c.w] === c.id) { delete busy[c.w]; log(worker(c.w), 'dim', c.id + ' was moved. Stopped.'); }
      if (col === 'done' && c.col === 'ask') { answer(c, true); return; }
      if (col === 'doing') { var w = worker(c.w); if (!w || busy[w.name]) w = S.workers.filter(function (x) { return !busy[x.name]; })[0]; if (w) { c.col = 'todo'; start(w, c); return; } col = 'todo'; S.cards.splice(S.cards.indexOf(c), 1); S.cards.unshift(c); }
      c.col = col; c.at = Date.now(); delete c.skip; save(); draw();
    }

    /* ── drawing ── */
    var drawn = { w: '', n: 0 };
    function drawLog(force) { var w = worker(S.sel); if (!w) return; if (drawn.w !== w.name || force || drawn.n > w.log.length) { out.textContent = ''; drawn = { w: w.name, n: 0 }; } var end = out.scrollHeight - out.scrollTop - out.clientHeight < 60 || !drawn.n; w.log.slice(drawn.n).forEach(function (x) { out.appendChild(el('div', 'l-' + x.k, x.t)); }); drawn.n = w.log.length; if (end) out.scrollTop = out.scrollHeight; }
    function draw() {
      var a = asks(); Object.keys(panes).forEach(function (k) { panes[k].hidden = S.view !== k; tabEls[k].setAttribute('aria-selected', S.view === k ? 'true' : 'false'); });
      need.hidden = !a.length; need.textContent = a.length === 1 ? '1 needs you' : a.length + ' need you'; if (!worker(S.sel)) S.sel = S.workers[0].name;
      if (S.view === 'workers') drawWorkers(); if (S.view === 'board') drawBoard(); if (S.view === 'scheds') drawScheds(); if (S.view === 'site') drawSide(bigTabs, bigBody);
    }
    function drawWorkers() {
      var keep = list.querySelector('form'); if (!keep) { list.textContent = ''; S.workers.forEach(function (w) { var st = state(w), b = btn('', 'mx-w ' + st, function () { mark('worker'); select(w.name); }); b.setAttribute('aria-pressed', w.name === S.sel ? 'true' : 'false'); b.appendChild(el('i')); b.appendChild(el('b', '', w.name)); b.appendChild(el('small', '', st === 'doing' ? 'Working' : st === 'ask' ? 'Needs you' : w.agent)); list.appendChild(b); }); if (S.workers.length < 8) list.appendChild(btn('+ Worker', 'mx-w add', newWorker)); }
      var w = worker(S.sel); hd.textContent = ''; hd.appendChild(el('b', '', w.name)); hd.appendChild(el('small', '', w.agent)); if (S.workers.length > 1) hd.appendChild(btn('Remove', 'mx-link', function () { if (busy[w.name]) { var c = card(busy[w.name]); if (c) c.col = 'todo'; delete busy[w.name]; } S.cards.forEach(function (c) { if (c.w === w.name && c.col !== 'done') { c.w = ''; if (c.col === 'ask') c.col = 'todo'; } }); S.scheds.forEach(function (s) { if (s.w === w.name) s.w = ''; }); S.workers.splice(S.workers.indexOf(w), 1); select(S.workers[0].name); S.scheds.forEach(function (s) { if (!s.w) s.w = S.workers[0].name; }); }, 'Remove ' + w.name));
      inp.placeholder = 'Message ' + w.name; drawLog();
      var mine = S.cards.filter(function (c) { return c.col === 'ask' && c.w === w.name; })[0], key = mine ? mine.id : ''; if (askBar.dataset.id !== key) { askBar.dataset.id = key; askBar.textContent = ''; if (mine) { askBar.appendChild(el('span', '', 'Publish "' + mine.t + '"?')); askBar.appendChild(btn('Publish', 'mx-b p', function () { mark('publish'); answer(mine, true); })); askBar.appendChild(btn('Drop', 'mx-b', function () { mark('drop'); answer(mine, false); })); out.scrollTop = out.scrollHeight; } } askBar.hidden = !mine;
      if (!chips.children.length) for (var i = 0; i < 3; i++) chips.appendChild(btn(TRY[tryAt++ % TRY.length], 'mx-chip', function (e) { mark('suggestion'); var t = e.currentTarget.textContent; e.currentTarget.textContent = TRY[tryAt++ % TRY.length]; say(S.sel, t); }));
      drawSide(sideTabs, sideBody);
    }
    function newWorker() {
      mark('new-worker'); var f = el('form', 'mx-new'), i = el('input'), s = el('select'), b = el('button', 'mx-b p', 'Start'); i.placeholder = 'Name'; i.maxLength = 12; i.setAttribute('aria-label', 'Worker name'); s.setAttribute('aria-label', 'Agent'); AGENTS.forEach(function (a) { s.appendChild(el('option', '', a)); }); b.type = 'submit';
      f.appendChild(i); f.appendChild(s); f.appendChild(b); f.appendChild(btn('Cancel', 'mx-link', function () { f.remove(); draw(); })); f.onsubmit = function (e) { e.preventDefault(); var n = i.value.toLowerCase().replace(/[^a-z0-9-]/g, '').slice(0, 12); if (!n || worker(n)) { i.setAttribute('aria-invalid', 'true'); i.placeholder = n ? n + ' is taken' : 'Letters or numbers'; i.value = ''; i.focus(); return; } S.workers.push({ name: n, agent: s.value, log: [{ k: 'dim', t: n + ' is ready. Tell it what to do, or let it take a card from the board.' }] }); f.remove(); select(n); }; list.replaceChild(f, list.lastChild); i.focus({ preventScroll: true });
    }
    function drawSide(t, b) {
      var mine = S.cards.filter(function (c) { return c.col === 'ask' && (S.view === 'site' || c.w === S.sel); })[0], p = mine && plan(mine.t, S.site), draft = p && p.change ? build(p, S.site).site : null, shown = draft || S.site, k = side + file + (mine ? mine.id : '');
      if (t.dataset.k !== k) { t.dataset.k = k; t.textContent = ''; [['site', 'Site'], ['files', 'Files']].forEach(function (x) { var q = btn(x[1], 'mx-st', function () { side = x[0]; draw(); }); q.setAttribute('aria-pressed', side === x[0] ? 'true' : 'false'); t.appendChild(q); }); t.appendChild(el('span', draft ? 'mx-draft' : 'mx-live', draft ? 'Draft, not published' : 'Live')); }
      if (side === 'site') { var fr = b.querySelector('iframe'), html = page(shown); if (!fr) { b.textContent = ''; fr = el('iframe'); fr.setAttribute('sandbox', ''); fr.title = 'The sample shop'; b.appendChild(fr); } if (fr.dataset.h !== html) { fr.dataset.h = html; fr.srcdoc = html; } }
      else { var fs = files(shown), key = file + fs[file]; if (b.dataset.f !== key || b.querySelector('iframe')) { b.dataset.f = key; b.textContent = ''; var row = el('div', 'mx-frow'); Object.keys(fs).forEach(function (n) { var q = btn(n, 'mx-chip', function () { file = n; draw(); }); q.setAttribute('aria-pressed', n === file ? 'true' : 'false'); row.appendChild(q); }); b.appendChild(row); b.appendChild(el('pre', '', fs[file])); } }
      if (side === 'site') delete b.dataset.f;
    }
    function drawBoard() {
      if (drag) return; cols.textContent = '';
      COLS.forEach(function (co) {
        var box = el('div', 'mx-col'), cs = S.cards.filter(function (c) { return c.col === co[0]; }); if (co[0] === 'done') cs.sort(function (a, b) { return (b.at || 0) - (a.at || 0); }); var h = el('header', '', co[1]); h.appendChild(el('span', '', String(cs.length))); box.appendChild(h);
        box.ondragover = function (e) { if (drag && co[0] !== 'ask') { e.preventDefault(); box.classList.add('over'); } }; box.ondragleave = function () { box.classList.remove('over'); }; box.ondrop = function (e) { e.preventDefault(); var c = card(drag); drag = null; if (c) { mark('drag'); move(c, co[0]); } draw(); };
        cs.forEach(function (c) {
          var k = el('div', 'mx-card ' + c.col); k.draggable = true; k.ondragstart = function (e) { drag = c.id; e.dataTransfer.effectAllowed = 'move'; e.dataTransfer.setData('text/plain', c.id); }; k.ondragend = function () { drag = null; draw(); };
          var tb = btn(c.t, 'mx-ct', function () { mark('open-card'); openCard = openCard === c.id ? '' : c.id; draw(); }); tb.setAttribute('aria-expanded', openCard === c.id ? 'true' : 'false'); k.appendChild(tb); k.appendChild(el('small', '', c.id + (c.w ? ' · ' + c.w : '') + (c.skip ? ' · ' + c.skip : '')));
          if (c.col === 'doing') { var bar = el('div', 'mx-bar'), sp = el('i'); sp.style.width = (c.p || 10) + '%'; bar.appendChild(sp); k.appendChild(bar); }
          if (c.col === 'ask') { var r = el('div', 'mx-row'); r.appendChild(btn('Publish', 'mx-b p', function () { mark('publish'); answer(c, true); })); r.appendChild(btn('Drop', 'mx-b', function () { mark('drop'); answer(c, false); })); k.appendChild(r); }
          if (openCard === c.id) { var m = el('div', 'mx-row'); COLS.forEach(function (x) { if (x[0] !== c.col && x[0] !== 'ask') m.appendChild(btn(x[0] === 'doing' ? 'Start now' : x[0] === 'todo' ? 'Queue' : c.col === 'ask' ? 'Done' : 'Mark done', 'mx-link', function () { openCard = ''; move(c, x[0]); })); }); m.appendChild(btn('Delete', 'mx-link', function () { if (busy[c.w] === c.id) delete busy[c.w]; S.cards.splice(S.cards.indexOf(c), 1); save(); draw(); })); k.appendChild(m); }
          box.appendChild(k);
        }); if (!cs.length) box.appendChild(el('p', 'mx-empty', co[0] === 'ask' ? 'Nothing needs you' : 'Empty')); cols.appendChild(box);
      });
    }
    function drawScheds() {
      var was = sw.value; sw.textContent = ''; S.workers.forEach(function (w) { sw.appendChild(el('option', '', w.name)); }); if (worker(was)) sw.value = was; sl.textContent = '';
      if (!S.scheds.length) sl.appendChild(el('p', 'mx-empty', 'No schedules yet. Add one above, or tell a worker "every 5 minutes, run the tests".'));
      S.scheds.forEach(function (s) { var r = el('div', 'mx-s' + (s.on ? '' : ' off')), d = el('div'); d.appendChild(el('b', '', s.t)); d.appendChild(el('small', '', everyText(s.every) + ' · ' + s.w + ' · ' + (s.on ? 'next ' + new Date(s.next).toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' }) : 'paused') + ' · ran ' + s.runs + (s.runs === 1 ? ' time' : ' times'))); r.appendChild(d); r.appendChild(btn('Run now', 'mx-b', function () { mark('run-now'); fire(s); })); r.appendChild(btn(s.on ? 'Pause' : 'Resume', 'mx-link', function () { s.on = !s.on; s.next = nextRun(s.every, Date.now()); save(); draw(); })); r.appendChild(btn('Delete', 'mx-link', function () { S.scheds.splice(S.scheds.indexOf(s), 1); save(); draw(); }, 'Delete schedule ' + s.t)); sl.appendChild(r); });
      sl.appendChild(el('p', 'mx-empty', 'Here a schedule runs while this page is open. On an amux server it runs day and night.'));
    }
    function fire(s) { s.runs++; s.next = nextRun(s.every, Date.now()); if (S.cards.some(function (c) { return c.sch === s.id && c.col !== 'done'; })) { save(); draw(); return; } var c = addCard(s.t, s.w); c.sch = s.id; save(); draw(); }

    /* ── the clock: free workers claim the next card; due schedules add one. The worker you are talking to
       leaves unassigned cards to the others, so your next message does not wait behind one ── */
    var idleFor = 0;
    setInterval(function () {
      if (!visible) return; var now = Date.now(); S.scheds.forEach(function (s) { if (s.on && now >= s.next) fire(s); }); if (drag) return;
      if (++idleFor % 2) return; S.workers.some(function (w) { if (busy[w.name]) return false; var c = S.cards.filter(function (x) { return x.col === 'todo' && (x.w === w.name || (!x.w && (w.name !== S.sel || S.workers.length === 1))); })[0]; if (!c) return false; start(w, c); return true; });
    }, 700);
    if ('IntersectionObserver' in window) new IntersectionObserver(function (es) { visible = es[0].isIntersecting; }, { threshold: 0 }).observe(host);
    save(); draw();
  }

  function init() {
    [].forEach.call(document.querySelectorAll('[data-mini-amux]'), function (h) {
      if (h.dataset.ready) return; h.dataset.ready = '1'; if (!('IntersectionObserver' in window)) { mount(h); return; }
      new IntersectionObserver(function (es, ob) { if (es[0].isIntersecting) { ob.disconnect(); mount(h); } }, { rootMargin: '200px 0px' }).observe(h);
    });
  }
  root.MiniAmux = API;
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', init); else init();
})(typeof window !== 'undefined' ? window : globalThis);
