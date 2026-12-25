/* amux.io interactive figures (ix). Each <figure class="ix" data-ix="case|workers|board|chat">
   holds its content as JSON in a <script type="application/json"> child, or names a shared
   preset with data-preset. <div class="ix-lanes" data-variant="..."> is live decoration.
   Every figure plays when it scrolls into view, takes clicks, and has a Replay control.
   Sample data only: nothing here talks to a server. */
(function () {
  'use strict';
  var REDUCE = window.matchMedia && matchMedia('(prefers-reduced-motion: reduce)').matches;
  var PAL = ['#0F4E55', '#125A61', '#1D6A71', '#2F8288', '#428E92', '#6DA9A8', '#98C0B9', '#C3D9D1', '#EEDCAC', '#F5DDA7', '#F6CB91', '#F5C387', '#F0A779', '#EA8F5F'];

  function el(tag, cls, text) { var e = document.createElement(tag); if (cls) e.className = cls; if (text != null) e.textContent = text; return e; }
  function btn(label, primary) { var b = el('button', 'ix-btn' + (primary ? ' p' : ''), label); b.type = 'button'; return b; }
  function colorAt(f) { return PAL[Math.max(0, Math.min(PAL.length - 1, Math.round(f * (PAL.length - 1))))]; }

  /* A cancellable timeline: run(fn, ms) queues steps; cancel() drops the rest. */
  function Clock() { this.t = []; }
  Clock.prototype.at = function (ms, fn) { var id = setTimeout(fn, REDUCE ? 0 : ms); this.t.push(id); return id; };
  Clock.prototype.cancel = function () { this.t.forEach(clearTimeout); this.t = []; };

  /* Background bars behind every frame; they lean toward the pointer. */
  function backdrop(fig) {
    var wrap = el('div', 'ix-bars'); wrap.setAttribute('aria-hidden', 'true');
    var rows = [[0, 3], [91, 3]], i, r, x, w, b;
    for (i = 0; i < 8; i++) rows.push([12 + i * 10, 1]);
    rows.forEach(function (row, ri) {
      x = -4 + (ri * 7) % 9;
      for (r = 0; r < (row[1] === 3 ? 5 : 2); r++) {
        w = row[1] === 3 ? 14 + ((ri + r) * 13) % 22 : 9;
        b = el('i');
        var left = row[1] === 3 ? x : (r === 0 ? -5 : 96);
        b.style.cssText = 'top:' + row[0] + '%;left:' + left + '%;width:' + w + '%;--c:' + colorAt((left + w / 2) / 100) +
          ';--d:' + (0.4 + ((ri + r) % 4) * 0.25) + ';--dur:' + (14 + (ri * 3 + r * 5) % 12) + 's;--m:' + (1 + (r % 3)) + '%';
        wrap.appendChild(b);
        x += w + 2 + ((ri + r) % 3);
      }
    });
    fig.insertBefore(wrap, fig.firstChild);
    if (REDUCE) return;
    fig.addEventListener('pointermove', function (e) {
      var rc = fig.getBoundingClientRect();
      wrap.style.setProperty('--px', ((e.clientX - rc.left) / rc.width - 0.5) * 24);
      [].forEach.call(wrap.children, function (c) { c.style.setProperty('--px', ((e.clientX - rc.left) / rc.width - 0.5) * 24); });
    });
  }

  function frame(fig, spec) {
    backdrop(fig);
    var card = el('div', 'ix-card');
    var top = el('div', 'ix-top');
    var l = el('span'); l.innerHTML = ''; l.appendChild(el('b', null, spec.head || ''));
    var r = el('span', 'ix-live' + (spec.ask || spec.asks ? ' ask' : ''), spec.status || '');
    top.appendChild(l); top.appendChild(r); card.appendChild(top);
    var body = el('div'); card.appendChild(body);
    fig.appendChild(card);
    var cap = el('div', 'ix-cap'); cap.appendChild(el('span', null, (spec.caption || 'Sample run')));
    var replay = el('button', null, 'Replay'); replay.type = 'button'; cap.appendChild(replay);
    fig.appendChild(cap);
    return { card: card, body: body, status: r, replay: replay };
  }

  function settle(f, ask, text, ok, status) {
    ask.classList.add('settled'); if (!ok) ask.classList.remove('settled');
    var acts = ask.querySelector('.ix-acts'); if (acts) acts.remove();
    var d = el('div', 'ix-done' + (ok ? '' : ' no'), text); ask.appendChild(d);
    if (status) { f.status.textContent = status; f.status.classList.remove('ask'); }
  }

  /* case: a record fills in row by row, then the worker's question waits for a decision. */
  function kase(fig, s) {
    var f = frame(fig, s), clock = new Clock();
    function build() {
      clock.cancel(); f.body.innerHTML = ''; f.status.textContent = s.status || ''; f.status.className = 'ix-live ask';
      var g = el('div', 'ix-case'), rec = el('div', 'ix-rec'), h = el('h4', null, s.record.title);
      if (s.record.meta) h.appendChild(el('small', null, s.record.meta));
      rec.appendChild(h);
      var rows = (s.record.rows || []).map(function (rw) {
        var row = el('div', 'ix-row scan'); row.appendChild(el('span', null, rw[0])); row.appendChild(el('span', null, rw[1]));
        row.dataset.flag = rw[2] || ''; rec.appendChild(row); return row;
      });
      if (s.record.note) rec.appendChild(el('div', 'ix-note', s.record.note));
      var a = s.ask, ask = el('div', 'ix-ask wait'); ask.appendChild(el('span', 'ix-tag', a.tag));
      ask.appendChild(el('h5', null, a.title));
      var checks = (a.checks || []).map(function (c) { var d = el('div', 'ix-chk ix-hide'); d.appendChild(el('span', null, c[0])); if (c[1]) d.appendChild(el('small', null, c[1])); ask.appendChild(d); return d; });
      var acts = el('div', 'ix-acts ix-hide'), yes = btn(a.yes, true), no = btn(a.no || 'Not now');
      acts.appendChild(yes); acts.appendChild(no); ask.appendChild(acts);
      yes.onclick = function () { settle(f, ask, a.yesDone, true, s.doneStatus); };
      no.onclick = function () { settle(f, ask, a.noDone || 'Left for later. The worker asks again tomorrow.', false); };
      g.appendChild(rec); g.appendChild(ask); f.body.appendChild(g);
      return { rows: rows, ask: ask, checks: checks, acts: acts };
    }
    var st = build();
    function play() {
      st = build(); var t = 250;
      st.rows.forEach(function (row) { clock.at(t, function () { row.classList.remove('scan'); if (row.dataset.flag) row.classList.add(row.dataset.flag); }); t += 380; });
      clock.at(t, function () { st.ask.classList.remove('wait'); }); t += 250;
      st.checks.forEach(function (c) { clock.at(t, function () { c.classList.add('ix-show'); }); t += 260; });
      clock.at(t, function () { st.acts.classList.add('ix-show'); });
    }
    f.replay.onclick = play;
    return play;
  }

  /* workers: pick a worker, watch its terminal; the one that needs you asks at the end. */
  function workers(fig, s) {
    var f = frame(fig, s), clock = new Clock(), cur = 0;
    var g = el('div', 'ix-wk'), list = el('div', 'ix-list'), term = el('div', 'ix-term');
    list.appendChild(el('small', null, 'Workers'));
    var hd = el('header'), ht = el('span'), hm = el('small'); hd.appendChild(ht); hd.appendChild(hm);
    var out = el('div', 'ix-out'); out.setAttribute('aria-live', 'polite');
    term.appendChild(hd); term.appendChild(out);
    var ab = s.ask ? el('div', 'ix-ask') : null;
    var items = s.workers.map(function (w, i) {
      var b = el('button', 'ix-w' + (w.state === 'ask' ? ' ask' : '')); b.type = 'button';
      b.appendChild(el('i', w.state === 'ask' ? 'ask' : (w.state === 'idle' ? 'idle' : '')));
      b.appendChild(el('b', null, w.name)); b.appendChild(el('small', null, w.agent));
      b.onclick = function () { show(i); }; list.appendChild(b); return b;
    });
    g.appendChild(list); g.appendChild(term); f.body.appendChild(g);
    function linesFor(w) { return w.lines || [{ t: w.line || (w.state === 'idle' ? 'Idle. Waiting for the next card.' : 'Working on its card.'), k: w.state === 'idle' ? '' : 'cmd' }]; }
    function show(i) {
      clock.cancel(); cur = i; var w = s.workers[i];
      items.forEach(function (b, j) { b.setAttribute('aria-pressed', j === i ? 'true' : 'false'); });
      ht.textContent = w.name + ' · ' + w.agent; hm.textContent = w.meta || '';
      out.innerHTML = ''; if (ab) ab.remove();
      var t = 120;
      linesFor(w).forEach(function (ln) {
        clock.at(t, function () {
          var d = el('div', ln.k || '');
          out.appendChild(d);
          if (ln.k === 'cmd' && !REDUCE) { var k = 0; d.classList.add('caret'); var iv = setInterval(function () { k += 2; d.textContent = ln.t.slice(0, k); if (k >= ln.t.length) { clearInterval(iv); d.classList.remove('caret'); } }, 18); clock.t.push(iv); }
          else d.textContent = ln.t;
        });
        t += ln.k === 'cmd' ? 260 + ln.t.length * 9 : 420;
      });
      if (ab && (w.state === 'ask' || i === 0)) clock.at(t + 200, function () { renderAsk(); term.appendChild(ab); });
    }
    function renderAsk() {
      ab.className = 'ix-ask'; ab.innerHTML = '';
      var p = el('span'); p.appendChild(el('b', null, s.ask.who)); p.appendChild(document.createTextNode(' needs you: ' + s.ask.text)); ab.appendChild(p);
      var acts = el('div', 'ix-acts'), yes = btn(s.ask.yes, true), no = btn(s.ask.no || 'Not now');
      acts.appendChild(yes); acts.appendChild(no); ab.appendChild(acts);
      yes.onclick = function () {
        settle(f, ab, s.ask.yesDone, true, s.doneStatus);
        items.forEach(function (b, j) { if (s.workers[j].state === 'ask') { b.classList.remove('ask'); b.querySelector('i').className = ''; } });
      };
      no.onclick = function () { settle(f, ab, s.ask.noDone || 'Left for later. It stays in Needs you.', false); };
    }
    var play = function () {
      items.forEach(function (b, j) { if (s.workers[j].state === 'ask') { b.classList.add('ask'); b.querySelector('i').className = 'ask'; } });
      f.status.textContent = s.status || ''; f.status.className = 'ix-live ask'; show(0);
    };
    f.replay.onclick = play;
    return play;
  }

  /* board: cards move from Queued to Working to Done; the Needs-you card waits for you. */
  function board(fig, s) {
    var f = frame(fig, s), timer = null;
    var names = ['Queued', 'Working', 'Needs you', 'Done'], cols = [], heads = [];
    var g = el('div', 'ix-board');
    names.forEach(function (n, i) {
      var c = el('div', 'ix-col'), h = el('header'); h.appendChild(el('span', null, (s.cols && s.cols[i]) || n)); var cnt = el('span'); h.appendChild(cnt); heads.push(cnt);
      var list = el('div'); c.appendChild(h); c.appendChild(list); g.appendChild(c); cols.push(list);
    });
    f.body.appendChild(g);
    var cards;
    function count() { cols.forEach(function (c, i) { heads[i].textContent = c.children.length; }); }
    function card(k) {
      var b = el('div', 'ix-k'); b.tabIndex = 0; b.setAttribute('role', 'button'); b.setAttribute('aria-expanded', 'false');
      b.appendChild(el('p', null, k.t));
      var ft = el('footer'), pill = el('span', 'pill', k.tag); pill.style.setProperty('--tc', k.tc || '#2F8288'); ft.appendChild(pill);
      var meta = el('span', null, k.who || ''); ft.appendChild(meta); b.appendChild(ft);
      if (k.col === 1) { var bar = el('div', 'bar'), sp = el('span'); bar.appendChild(sp); b.appendChild(bar); sp.style.setProperty('--p', (k.p || 10) + '%'); k.bar = sp; }
      if (k.more) b.appendChild(el('p', 'more', k.more));
      if (k.col === 2) {
        b.classList.add('ask'); b.removeAttribute('role'); b.removeAttribute('tabindex');
        var acts = el('div', 'ix-acts'), yes = btn(k.yes || 'Approve', true), no = btn(k.no || 'Open');
        acts.appendChild(yes); acts.appendChild(no); b.appendChild(acts);
        yes.onclick = function () { k.col = 3; k.who = k.doneWho || 'just now'; place(k, true); f.status.textContent = s.doneStatus || 'Nothing needs you'; f.status.classList.remove('ask'); };
        no.onclick = function () { b.setAttribute('aria-expanded', b.getAttribute('aria-expanded') === 'true' ? 'false' : 'true'); };
      } else {
        var tog = function () { b.setAttribute('aria-expanded', b.getAttribute('aria-expanded') === 'true' ? 'false' : 'true'); };
        b.onclick = tog; b.onkeydown = function (e) { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); tog(); } };
      }
      if (k.col === 3) b.classList.add('done');
      k.el = b; return b;
    }
    function place(k, top) { if (k.el) k.el.remove(); var b = card(k); if (top) cols[k.col].insertBefore(b, cols[k.col].firstChild); else cols[k.col].appendChild(b); count(); }
    function tick() {
      var working = cards.filter(function (k) { return k.col === 1; });
      working.forEach(function (k) {
        k.p = Math.min(100, (k.p || 10) + (k.rate || 6));
        if (k.bar) k.bar.style.setProperty('--p', k.p + '%');
        if (k.p >= 100) {
          k.col = 3; var d = new Date(); k.who = d.getHours() % 12 + 1 + ':' + ('0' + d.getMinutes()).slice(-2) + (d.getHours() < 12 ? 'am' : 'pm');
          place(k, true);
          var q = cards.filter(function (c) { return c.col === 0; })[0];
          if (q) { q.col = 1; q.p = 8; q.who = q.agent || q.who; place(q); }
        }
      });
      if (!cards.some(function (k) { return k.col === 1; })) { clearInterval(timer); timer = null; }
    }
    var play = function () {
      if (timer) clearInterval(timer);
      cols.forEach(function (c) { c.innerHTML = ''; });
      f.status.textContent = s.status || ''; f.status.className = 'ix-live ask';
      cards = s.cards.map(function (k) { var c = {}; for (var x in k) c[x] = k[x]; c.agent = k.who; return c; });
      cards.forEach(function (k) { place(k); });
      if (!REDUCE) timer = setInterval(tick, 900);
    };
    f.replay.onclick = play;
    return play;
  }

  /* chat: a person asks from a phone; the worker answers and offers a next step. */
  function chat(fig, s) {
    var f = frame(fig, s), clock = new Clock();
    var g = el('div', 'ix-chat'); f.body.appendChild(g);
    function msg(ph, m) {
      var d = el('div', 'ix-m ' + (m[0] === 'you' ? 'you' : 'it'));
      var parts = m[1].split('\n- ');
      d.appendChild(document.createTextNode(parts[0]));
      if (parts.length > 1) { var ul = el('ul'); parts.slice(1).forEach(function (p) { ul.appendChild(el('li', null, p)); }); d.appendChild(ul); }
      ph.insertBefore(d, ph.querySelector('.ix-acts')); return d;
    }
    function phoneCard(ph, cd) {
      var box = el('div', 'ix-ask ix-pcard'); box.appendChild(el('h5', null, cd.title));
      if (cd.sub) box.appendChild(el('p', 'ix-sub', cd.sub));
      (cd.rows || []).forEach(function (r) { var d = el('div', 'ix-chk'); d.appendChild(el('span', null, r[0])); d.appendChild(el('small', null, r[1])); box.appendChild(d); });
      var acts = el('div', 'ix-acts'), yes = btn(cd.yes, true), no = btn(cd.no || 'Review');
      acts.appendChild(yes); acts.appendChild(no); box.appendChild(acts); ph.appendChild(box);
      var list = el('div', 'ix-dlist'); if (cd.done && cd.done.length) list.appendChild(el('small', null, cd.doneLabel || 'Done today'));
      (cd.done || []).forEach(function (d) { var r = el('div', 'ix-di'); r.appendChild(el('span', null, d[0])); r.appendChild(el('small', null, d[1])); list.appendChild(r); });
      ph.appendChild(list);
      yes.onclick = function () {
        settle(f, box, cd.yesDone, true, s.doneStatus);
        var r = el('div', 'ix-di'); r.appendChild(el('span', null, cd.doneItem || cd.title.replace(/\?$/, ''))); r.appendChild(el('small', null, 'just now'));
        list.insertBefore(r, list.children[1] || null);
      };
      no.onclick = function () { box.classList.toggle('open'); };
      if (cd.detail) { var det = el('div', 'ix-note ix-det', cd.detail); box.insertBefore(det, acts); }
    }
    var play = function () {
      clock.cancel(); g.innerHTML = ''; f.status.textContent = s.status || ''; f.status.className = 'ix-live ask';
      var t = 200;
      s.threads.forEach(function (th) {
        var ph = el('div', 'ix-phone'); ph.appendChild(el('header', null, th.title)); g.appendChild(ph);
        if (th.card) { var cd = th.card; clock.at(t + 600, function () { phoneCard(ph, cd); }); t += 900; return; }
        th.msgs.forEach(function (m) {
          if (m[0] !== 'you') { clock.at(t, function () { var ty = el('div', 'ix-typing'); ty.innerHTML = '<i></i><i></i><i></i>'; ph.appendChild(ty); clock.at(700, function () { ty.remove(); }); }); t += 700; }
          clock.at(t, function () { msg(ph, m); }); t += 500;
        });
        if (th.action) clock.at(t, function () {
          var acts = el('div', 'ix-acts'), yes = btn(th.action.yes, true), no = btn(th.action.no || 'Not now');
          acts.appendChild(yes); acts.appendChild(no); ph.appendChild(acts);
          yes.onclick = function () { acts.remove(); msg(ph, ['you', th.action.yes]); var d = el('div', 'ix-done', th.action.yesDone); ph.appendChild(d); f.status.textContent = s.doneStatus || 'Done'; f.status.classList.remove('ask'); };
          no.onclick = function () { acts.remove(); msg(ph, ['you', th.action.no || 'Not now']); ph.appendChild(el('div', 'ix-done no', th.action.noDone || 'It waits until you are ready.')); };
        });
        t += 300;
      });
    };
    f.replay.onclick = play;
    return play;
  }

  /* lanes: the night shift as a field of bars; the line follows your pointer through the night. */
  function lanes(box) {
    var v = box.dataset.variant || 'lanes', n = 7, i, j, x, w, b;
    box.setAttribute('aria-hidden', 'true');
    for (i = 0; i < n; i++) {
      x = (v === 'converge' ? i * 4 : (i * 9) % 14) - 6;
      for (j = 0; j < 4 && x < 100; j++) {
        w = v === 'sunrise' ? 18 + ((i + j) * 7) % 20 : 14 + ((i * 3 + j * 5) % 26);
        b = el('i'); var mid = (x + w / 2) / 100;
        var f = v === 'sunrise' ? Math.min(1, mid * 0.6 + (i / n) * 0.6) : v === 'converge' ? Math.min(1, mid * 1.1) : mid;
        b.style.cssText = '--x:' + x + '%;--w:' + w + '%;--y:' + (6 + i * 13) + '%;--c:' + colorAt(f) + ';--d:' + (0.3 + (i % 3) * 0.3);
        b.title = ['Find the 500', 'Run the tests', 'Review PR 418', 'Backfill March', 'Draft release notes', 'Match bank lines', 'Rate-limit uploads', 'Answer review notes'][(i * 4 + j) % 8];
        box.appendChild(b); x += w + 3;
      }
    }
    var now = el('div', 'now'), lab = el('span', 't', '9:00 pm');
    box.appendChild(now); box.appendChild(lab);
    var hours = ['9', '10', '11', '12', '1', '2', '3', '4', '5', '6', '7'];
    function at(fr) {
      fr = Math.max(0, Math.min(1, fr)); box.style.setProperty('--now', (fr * 100) + '%');
      var hh = fr * 10, H = hours[Math.floor(hh)] || '7', m = Math.floor((hh % 1) * 60);
      lab.textContent = H + ':' + ('0' + m).slice(-2) + (Math.floor(hh) < 3 ? ' pm' : ' am');
      if (Math.floor(hh) === 3) lab.textContent = '12:' + ('0' + m).slice(-2) + ' am';
      [].forEach.call(box.querySelectorAll('i'), function (c) { c.style.setProperty('--px', (fr - 0.5) * 20); });
    }
    box.addEventListener('pointermove', function (e) { var r = box.getBoundingClientRect(); at((e.clientX - r.left) / r.width); });
    if (!REDUCE) { var k = 0.3, dir = 1; var iv = setInterval(function () { if (box.matches(':hover')) return; k += dir * 0.004; if (k > 0.95 || k < 0.05) dir = -dir; at(k); }, 60); }
    at(0.3);
  }

  /* log: a night's work, line by line. Click a line for detail; the last open item asks you. */
  function log(fig, s) {
    var f = frame(fig, s), clock = new Clock();
    var list = el('div', 'ix-log'); f.body.appendChild(list);
    var play = function () {
      clock.cancel(); list.innerHTML = ''; f.status.textContent = s.status || ''; f.status.className = 'ix-live ask';
      var t = 150;
      s.rows.forEach(function (r) {
        clock.at(t, function () {
          var row = el('div', 'ix-lr' + (r.state === 'ask' ? ' ask' : ''));
          var head = el('button', 'ix-lh'); head.type = 'button'; head.setAttribute('aria-expanded', 'false');
          head.appendChild(el('span', 'tm', r.time));
          var pill = el('span', 'pill', r.tag); pill.style.setProperty('--tc', r.tc || '#2F8288'); head.appendChild(pill);
          head.appendChild(el('span', 'tx', r.text));
          var st = el('span', 'st ' + (r.state || 'done'), r.state === 'ask' ? 'needs you' : (r.state || 'done')); head.appendChild(st);
          row.appendChild(head);
          if (r.more) { var m = el('div', 'more', r.more); row.appendChild(m); }
          head.onclick = function () { head.setAttribute('aria-expanded', head.getAttribute('aria-expanded') === 'true' ? 'false' : 'true'); };
          if (r.state === 'ask') {
            head.setAttribute('aria-expanded', 'true');
            var acts = el('div', 'ix-acts'), yes = btn(r.yes || 'Approve', true), no = btn(r.no || 'Not now');
            acts.appendChild(yes); acts.appendChild(no); row.appendChild(acts);
            yes.onclick = function () { acts.remove(); row.classList.remove('ask'); st.className = 'st done'; st.textContent = 'done'; row.appendChild(el('div', 'ix-done', r.yesDone)); f.status.textContent = s.doneStatus || 'Nothing needs you'; f.status.classList.remove('ask'); };
            no.onclick = function () { acts.remove(); row.appendChild(el('div', 'ix-done no', r.noDone || 'Left for later. It stays in Needs you.')); };
          }
          list.appendChild(row);
        });
        t += 420;
      });
    };
    f.replay.onclick = play;
    return play;
  }

  /* stats: counters and lines for a month. Drag the day slider to see any day. */
  function stats(fig, s) {
    var f = frame(fig, s), days = s.days || 10, day = s.day || days;
    var g = el('div', 'ix-stats'), cols = [];
    s.cols.forEach(function (c) {
      var col = el('div', 'ix-sc'), h = el('header'); h.appendChild(el('span', null, c.label)); h.appendChild(el('span', 'badge', c.badge)); col.appendChild(h);
      col.appendChild(el('p', 'tl', c.title));
      var big = el('strong', 'big'); col.appendChild(big);
      var ns = 'http://www.w3.org/2000/svg', svg = document.createElementNS(ns, 'svg'); svg.setAttribute('viewBox', '0 0 100 40'); svg.setAttribute('preserveAspectRatio', 'none'); svg.setAttribute('aria-hidden', 'true');
      var path = document.createElementNS(ns, 'polyline'); path.setAttribute('fill', 'none'); path.setAttribute('stroke', c.color || 'var(--accent)'); path.setAttribute('stroke-width', '1.6'); path.setAttribute('vector-effect', 'non-scaling-stroke');
      var dot = document.createElementNS(ns, 'circle'); dot.setAttribute('r', '1.8'); dot.setAttribute('fill', c.color || 'var(--accent)');
      svg.appendChild(path); svg.appendChild(dot); col.appendChild(svg);
      (c.rows || []).forEach(function (r) { var d = el('div', 'ix-sr'); d.appendChild(el('span', null, r[0])); d.appendChild(el('span', 'k ' + (r[1] === 'needs you' ? 'ask' : ''), r[1])); d.appendChild(el('b', null, r[2])); col.appendChild(d); });
      g.appendChild(col); cols.push({ c: c, big: big, path: path, dot: dot });
    });
    f.body.appendChild(g);
    var ctl = el('label', 'ix-day'), lab = el('span'), rng = el('input'); rng.type = 'range'; rng.min = 1; rng.max = day; rng.value = day;
    rng.setAttribute('aria-label', 'Day of the close');
    ctl.appendChild(lab); ctl.appendChild(rng); f.body.appendChild(ctl);
    function fmt(n) { return Math.round(n).toLocaleString('en-US'); }
    function draw(d) {
      lab.textContent = 'Day ' + d + ' of ' + days; f.status.textContent = 'Day ' + d + ' of ' + days;
      cols.forEach(function (x) {
        var sr = x.c.series, mx = x.c.of || sr[sr.length - 1], n = Math.min(d, sr.length), pts = [];
        for (var i = 0; i < n; i++) pts.push((i / (days - 1) * 100).toFixed(1) + ',' + (38 - sr[i] / mx * 34).toFixed(1));
        x.path.setAttribute('points', pts.join(' '));
        var v = sr[Math.max(0, n - 1)];
        if (n) { var last = pts[pts.length - 1].split(','); x.dot.setAttribute('cx', last[0]); x.dot.setAttribute('cy', last[1]); }
        x.big.textContent = fmt(v) + (x.c.of ? '/' + fmt(x.c.of) : '');
      });
    }
    var iv = null;
    function stop() { if (iv) { clearInterval(iv); iv = null; } }
    rng.oninput = function () { stop(); draw(+rng.value); };
    var play = function () {
      stop();
      if (REDUCE) { rng.value = day; draw(day); return; }
      var d = 1; rng.value = 1; draw(1);
      iv = setInterval(function () { d++; rng.value = d; draw(d); if (d >= day) stop(); }, 160);
    };
    f.replay.onclick = play; draw(day);
    return play;
  }

  var PRESETS = window.IX_PRESETS || {};
  var KINDS = { 'case': kase, workers: workers, board: board, chat: chat, log: log, stats: stats };
  function init() {
    [].forEach.call(document.querySelectorAll('figure.ix[data-ix]'), function (fig) {
      if (fig.dataset.ready) return; fig.dataset.ready = '1';
      var spec = null, js = fig.querySelector('script[type="application/json"]');
      try { spec = js ? JSON.parse(js.textContent) : PRESETS[fig.dataset.preset]; } catch (e) { spec = null; }
      var kind = KINDS[fig.dataset.ix]; if (!spec || !kind) return;
      var fallback = fig.querySelector('.ix-static'); if (fallback) fallback.remove();
      var play = kind(fig, spec), started = false;
      if (!('IntersectionObserver' in window)) { play(); return; }
      new IntersectionObserver(function (es, ob) { es.forEach(function (e) { if (e.isIntersecting && !started) { started = true; play(); ob.disconnect(); } }); }, { threshold: 0.15 }).observe(fig);
    });
    [].forEach.call(document.querySelectorAll('.ix-lanes'), function (b) { if (!b.dataset.ready) { b.dataset.ready = '1'; lanes(b); } });
  }
  window.IX = { init: init };
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', init); else init();
})();
