/* amux.io interactive scenes. <figure class="vx" data-scene="night" data-topic="law-firms"> holds a still of the
   scene as an <img>; when it nears the screen this file swaps in the same drawing (/ix/art, drawn in VectorCraft by
   assets/scenes/draw.mjs), finds its parts by layer name and sets them moving. Every scene plays once by itself and
   can then be dragged, tapped or driven from the keyboard. Words come from /ix/topics.js. Sample data only. */
(function () {
  'use strict';
  var NS = 'http://www.w3.org/2000/svg', SRC = document.currentScript && document.currentScript.src || '', V = (SRC.match(/\?v=[^&]*/) || [''])[0];
  var REDUCE = window.matchMedia && matchMedia('(prefers-reduced-motion: reduce)').matches;
  var HOURS = ['#125A61', '#1D6A71', '#2F8288', '#428E92', '#6DA9A8', '#98C0B9', '#C3D9D1', '#EEDCAC', '#F5DDA7', '#F6CB91', '#F5C387', '#F0A779', '#EA8F5F'];
  function clamp(v, a, b) { return Math.max(a, Math.min(b, v)); }
  function hour(f) { return HOURS[clamp(Math.round(f * (HOURS.length - 1)), 0, HOURS.length - 1)]; }
  function rgb(h) { return [1, 3, 5].map(function (i) { return parseInt(h.slice(i, i + 2), 16); }); }
  function mix(a, b, f) { a = rgb(a); b = rgb(b); return 'rgb(' + a.map(function (v, i) { return Math.round(v + (b[i] - v) * f); }).join(',') + ')'; }
  function ramp(stops, f) { var n = stops.length - 1, i = clamp(Math.floor(f * n), 0, n - 1); return mix(stops[i], stops[i + 1], clamp(f * n - i, 0, 1)); }
  function inkOn(h) { var c = rgb(h); return c[0] * .3 + c[1] * .59 + c[2] * .11 < 118 ? '#FFFFFF' : '#17191A'; }
  var EASE = { io: function (t) { return t < .5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2; }, out: function (t) { return 1 - Math.pow(1 - t, 3); }, line: function (t) { return t; }, back: function (t) { var c = 1.7; return 1 + (c + 1) * Math.pow(t - 1, 3) + c * Math.pow(t - 1, 2); } };
  function mk(tag, at, parent) { var e = document.createElementNS(NS, tag); for (var k in at) e.setAttribute(k, at[k]); if (parent) parent.appendChild(e); return e; }

  /* ── a stage: one drawing, its clock and its helpers ── */
  function Stage(fig, svg, tall) {
    this.fig = fig; this.svg = svg; this.T = tall; this.k = tall ? 1 : clamp(720 / (fig.clientWidth || 720), 1, 1.25); this.base = tall ? 14 : 21 * this.k; this.now = 0; this.jobs = []; this.on = false; this.raf = 0; this.dead = false; this.touched = false;
    this.root = svg.querySelector('g') || svg; this.parts = {};
    var self = this; [].forEach.call(svg.querySelectorAll('[data-n]'), function (e) { self.parts[e.getAttribute('data-n')] = e; });
  }
  var P = Stage.prototype;
  P.q = function (n) { return this.parts[n]; };
  P.box = function (n) {
    var e = typeof n === 'string' ? this.q(n) : n, b = e.getBBox();
    return { x: b.x, y: b.y, w: b.width, h: b.height, cx: b.x + b.width / 2, cy: b.y + b.height / 2 };
  };
  P.play = function () {
    var self = this, last = 0; if (self.raf || self.dead) return;
    self.on = true;
    (function frame(t) {
      if (!self.on || self.dead) { self.raf = 0; return; }
      var dt = last ? Math.min(60, t - last) : 16; last = t; self.now += dt;
      var due = self.jobs; self.jobs = [];
      due.forEach(function (j) { if (!j.off && j.fn(self.now, dt) !== false) self.jobs.push(j); });
      self.raf = requestAnimationFrame(frame);
    })(performance.now());
  };
  P.pause = function () { this.on = false; };
  P.clear = function () { this.jobs.forEach(function (j) { j.off = true; }); this.jobs = []; };
  P.each = function (fn) { var j = { fn: fn }; this.jobs.push(j); return j; };
  P.wait = function (ms, fn) { if (REDUCE) ms = Math.min(ms, 30); var t0 = this.now; return this.each(function (t) { if (t - t0 < ms) return; fn(); return false; }); };
  P.tween = function (ms, fn, ease, done) {
    ease = EASE[ease || 'io']; if (REDUCE) ms = 1; var t0 = this.now;
    return this.each(function (t) { var f = clamp((t - t0) / ms, 0, 1); fn(ease(f), f); if (f < 1) return; if (done) done(); return false; });
  };
  /* A filled bar becomes a <rect> whose length can change. */
  P.bar = function (n) {
    var e = this.q(n), b = this.box(e), r = mk('rect', { x: b.x, y: b.y, width: b.w, height: b.h, rx: b.h / 2, fill: e.getAttribute('fill') || '#125A61' });
    ['stroke', 'stroke-width', 'style'].forEach(function (a) { if (e.hasAttribute(a)) r.setAttribute(a, e.getAttribute(a)); });
    e.parentNode.replaceChild(r, e); this.parts[n] = r;
    var o = { el: r, x: b.x, y: b.y, w: b.w, h: b.h, full: b.w, fill: r.getAttribute('fill'), label: null };
    o.set = function (w) { w = Math.max(0, w); o.w = w; r.setAttribute('width', Math.max(w, Math.min(o.h, o.full))); r.style.opacity = w < 1 ? 0 : 1; if (o.label) o.label.el.style.opacity = w >= o.label.need ? 1 : 0; };
    return o;
  };
  P.tag = function (bar, str, color) {
    var size = this.T ? 12.5 : 18 * this.k, pad = this.T ? 11 : 18;
    if (bar.label) bar.label.el.remove();
    var t = mk('text', { x: bar.x + pad, y: bar.y + bar.h / 2, 'dominant-baseline': 'central', 'font-size': size, fill: color || inkOn(bar.fill), 'class': 'vx-tag', style: 'opacity:0' }); t.textContent = str;
    bar.el.parentNode.insertBefore(t, bar.el.nextSibling);
    var need = t.getComputedTextLength() + pad * 1.6; if (need > bar.full) { t.setAttribute('font-size', size * Math.max(.84, (bar.full - pad * 1.6) / (need - pad * 1.6))); need = t.getComputedTextLength() + pad * 1.6; } bar.label = { el: t, need: need };
    t.style.opacity = bar.w >= need ? 1 : 0; return t;
  };
  /* Live text in a slot-* box: fitted to one line, or wrapped with opts.wrap. */
  P.text = function (slot, str, o) {
    o = o || {}; var key = 'text-' + slot, b = this['b-' + slot] || (this['b-' + slot] = this.box('slot-' + slot)), t = this.parts[key], size = (o.size || 1) * this.base, self = this;
    if (!t) { t = this.parts[key] = mk('text', { 'class': 'vx-text' }, o.parent || this.root); }
    if (t.__s === str && !o.force) { if (o.fill) t.style.fill = o.fill; return t; }
    t.__s = str; t.textContent = ''; var al = o.align || 'start', x = al === 'middle' ? b.cx : al === 'end' ? b.x + b.w : b.x;
    t.setAttribute('text-anchor', al); t.setAttribute('font-weight', o.weight || 500); if (o.fill) t.style.fill = o.fill; else if (o.dim) t.style.fill = 'var(--s-dim,#565B5C)';
    t.setAttribute('font-size', size); t.setAttribute('x', x);
    if (!o.wrap) { t.setAttribute('y', b.cy); t.setAttribute('dominant-baseline', 'central'); t.textContent = str; var w = t.getComputedTextLength(); if (w > b.w) t.setAttribute('font-size', size * b.w / w); return t; }
    for (var tries = 0; tries < 5; tries++) {
      t.textContent = ''; var line = mk('tspan', { x: x }, t), n = 1, lh = size * 1.28;
      str.split(' ').forEach(function (wd) { var was = line.textContent; line.textContent = was ? was + ' ' + wd : wd; if (was && line.getComputedTextLength() > b.w) { line.textContent = was; line = mk('tspan', { x: x }, t); line.textContent = wd; n++; } });
      if (n * lh <= b.h + 2) break; size *= .9; t.setAttribute('font-size', size);
    }
    [].forEach.call(t.childNodes, function (l, i) { l.setAttribute('y', b.y + size * .9 + i * size * 1.28); });
    return t;
  };
  P.group = function (names) { var g = mk('g', {}), self = this, first = this.q(names[0]); first.parentNode.insertBefore(g, first); names.forEach(function (n) { if (self.q(n)) g.appendChild(self.q(n)); }); return g; };
  P.point = function (e) { var m = this.svg.getScreenCTM().inverse(), p = this.svg.createSVGPoint(); p.x = e.clientX; p.y = e.clientY; return p.matrixTransform(m); };
  P.touch = function () {
    if (this.touched) return; this.touched = true; this.fig.classList.add('played');
    try { if (window.posthog && posthog.capture) posthog.capture('scene_played', { scene: this.fig.dataset.scene, topic: this.fig.dataset.topic || '' }); } catch (e) { /* analytics never breaks the figure */ }
  };
  P.button = function (el, label, fn) {
    var self = this; el.setAttribute('role', 'button'); el.setAttribute('tabindex', '0'); el.setAttribute('aria-label', label); el.classList.add('vx-hit');
    el.onclick = function (e) { self.touch(); fn(e); };
    el.onkeydown = function (e) { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); self.touch(); fn(e); } };
  };
  /* A pill button: the drawn shape plus its word, as one target. */
  P.pill = function (n, str, label, fn, dark) {
    var r = this.q(n), b = this.box(r), g = mk('g', {}), size = this.T ? 14 : 18; r.parentNode.insertBefore(g, r); g.appendChild(r);
    var t = mk('text', { x: b.cx, y: b.cy, 'text-anchor': 'middle', 'dominant-baseline': 'central', 'font-size': size, 'font-weight': 500, 'class': 'vx-text' }, g); if (dark) t.style.fill = 'var(--s-on-teal,#fff)';
    var o = { el: g, say: function (s, l) { t.textContent = s; t.setAttribute('font-size', size); var w = t.getComputedTextLength(); if (w > b.w - 16) t.setAttribute('font-size', size * (b.w - 16) / w); g.setAttribute('aria-label', l || s); } };
    this.button(g, label, fn); o.say(str, label); return o;
  };
  P.slider = function (hit, handle, o) {
    var self = this, drag = false; handle.setAttribute('role', 'slider'); handle.setAttribute('tabindex', '0'); handle.setAttribute('aria-label', o.label); handle.setAttribute('aria-valuemin', o.min); handle.setAttribute('aria-valuemax', o.max);
    handle.classList.add('vx-grab'); handle.style.touchAction = 'none'; if (hit !== handle) { hit.classList.add('vx-grab'); hit.style.touchAction = 'pan-y'; }
    function down(e) { if (e.button) return; drag = true; self.touch(); try { e.currentTarget.setPointerCapture(e.pointerId); } catch (x) { /* synthetic pointer */ } self.fig.classList.add('dragging'); o.move(self.point(e), true); }
    function move(e) { if (drag) o.move(self.point(e)); }
    function up() { if (!drag) return; drag = false; self.fig.classList.remove('dragging'); if (o.end) o.end(); }
    [hit, handle].forEach(function (el) { el.addEventListener('pointerdown', down); el.addEventListener('pointermove', move); el.addEventListener('pointerup', up); el.addEventListener('pointercancel', up); });
    handle.addEventListener('keydown', function (e) { var d = { ArrowRight: 1, ArrowUp: 1, ArrowLeft: -1, ArrowDown: -1 }[e.key]; if (!d) return; e.preventDefault(); self.touch(); o.step(d); });
  };
  /* The part of a drawn track that is filled, from a to b (0..1). */
  P.trail = function (track, color, width) {
    var e = mk('path', { d: track.getAttribute('d'), fill: 'none', stroke: color, 'stroke-width': width || track.getAttribute('stroke-width'), 'stroke-linecap': 'round' }), L = track.getTotalLength();
    track.parentNode.insertBefore(e, track.nextSibling);
    return { el: e, L: L, set: function (a, b) { var n = Math.max(0, b - a) * L; e.style.opacity = n < .5 ? 0 : 1; e.setAttribute('stroke-dasharray', n + ' ' + (L * 2 + 99)); e.setAttribute('stroke-dashoffset', -a * L); } };
  };
  P.nearest = function (path, pt) { var L = path.getTotalLength(), best = 0, bd = 1e9, i, p, d; for (i = 0; i <= 120; i++) { p = path.getPointAtLength(L * i / 120); d = (p.x - pt.x) * (p.x - pt.x) + (p.y - pt.y) * (p.y - pt.y); if (d < bd) { bd = d; best = i / 120; } } return best; };
  P.tick = function (n) { // a check mark inside a drawn circle
    var c = this.q(n), b = this.box(c), k = b.w / 2, t = mk('path', { d: 'M' + (b.cx - k * .42) + ' ' + (b.cy + k * .02) + ' L' + (b.cx - k * .1) + ' ' + (b.cy + k * .34) + ' L' + (b.cx + k * .44) + ' ' + (b.cy - k * .32), fill: 'none', stroke: '#fff', 'stroke-width': k * .24, 'stroke-linecap': 'round', 'stroke-linejoin': 'round' });
    c.parentNode.insertBefore(t, c.nextSibling); t.style.opacity = 0; t.style.pointerEvents = 'none'; var was = c.getAttribute('style'), self = this;
    return { c: c, b: b, on: function () { c.style.fill = 'var(--s-teal,#0D7377)'; c.style.stroke = 'var(--s-teal,#0D7377)'; t.style.opacity = 1; self.pop(c, b.cx, b.cy); }, off: function () { c.setAttribute('style', was || ''); t.style.opacity = 0; } };
  };
  P.pop = function (el, cx, cy, from) { from = from || .6; this.tween(420, function (f) { var k = from + (1 - from) * f; el.setAttribute('transform', 'translate(' + cx * (1 - k) + ' ' + cy * (1 - k) + ') scale(' + k + ')'); }, 'back'); };
  P.ring = function (x, y, r, color) { var c = mk('circle', { cx: x, cy: y, r: r, fill: 'none', stroke: color || 'var(--s-you,#D1521B)', 'stroke-width': this.T ? 2 : 3 }, this.root); c.style.pointerEvents = 'none'; this.tween(900, function (f) { c.setAttribute('r', r * (1 + f * 1.1)); c.style.opacity = 1 - f; }, 'out', function () { c.remove(); }); };
  function clock(p) { var m = Math.round(p * 600 / 5) * 5 + 21 * 60, h = Math.floor(m / 60) % 24, mm = m % 60; return (h % 12 || 12) + ':' + (mm < 10 ? '0' : '') + mm + (h >= 12 ? ' pm' : ' am'); }
  function at(a, i) { return a[i % a.length]; }

  var SCENES = {};

  /* Drag the sun through the night; the bars fill as it moves. */
  SCENES.night = function (s, d) {
    var lanes = [], x0 = 1e9, x1 = 0, n = 0, p = 0, ok = false, auto = null, askBar, sky = s.q('sky'), sun = s.q('sun'), h1 = s.q('halo-1'), h2 = s.q('halo-2'), arc = s.q('arc'), L = arc.getTotalLength(), stars = [];
    var clip = mk('clipPath', { id: 'sky-' + Math.random().toString(36).slice(2) }, s.svg), id = clip.id; clip.appendChild(sky.cloneNode()); var g = s.group(['halo-2', 'halo-1', 'sun']), wrap = mk('g', { 'clip-path': 'url(#' + id + ')' }); g.parentNode.insertBefore(wrap, g); wrap.appendChild(g);
    var r0 = +sun.getAttribute('r'), rr = [r0, +h1.getAttribute('r'), +h2.getAttribute('r')];
    for (var i = 1; s.q('star-' + i); i++) stars.push(s.q('star-' + i));
    for (i = 1; i <= 5; i++) {
      n = [0, 3, 6, 8, 10][i - 1]; var lane = []; s.text('lane-' + i, at(d.workers, i - 1), { size: s.T ? .88 : .9 }); var tb = s.box('track-' + i); x0 = Math.min(x0, tb.x); x1 = Math.max(x1, tb.x + tb.w);
      ['bar-' + i + '-1', 'bar-' + i + '-2', i === 3 ? 'ask' : i === 5 ? 'wait' : '', 'bar-' + i + '-3'].forEach(function (k) { if (k && s.q(k)) lane.push(k); });
      lanes.push(lane.map(function (k) { var b = s.bar(k); b.kind = k === 'ask' || k === 'wait' ? k : ''; if (k === 'ask') askBar = b; s.tag(b, k === 'ask' ? d.asks[0].q : k === 'wait' ? (s.T ? 'Limit' : 'Usage limit') : at(d.jobs, n++), k === 'ask' ? 'var(--s-you-text,#A93F10)' : k === 'wait' ? 'var(--s-dim,#565B5C)' : ''); b.label.el.style.pointerEvents = 'none'; return b; }).sort(function (a, b) { return a.x - b.x; }));
    }
    function draw() {
      var X = x0 + p * (x1 - x0), pt = arc.getPointAtLength(p * L), day = clamp((p - .55) / .45, 0, 1);
      [sun, h1, h2].forEach(function (c, j) { c.setAttribute('cx', pt.x); c.setAttribute('cy', pt.y); c.setAttribute('r', rr[j] * (j ? .55 + .6 * p : 1)); });
      sun.style.fill = ramp(['#F4F1E6', '#F6E7C6', '#F5C387', '#F0A779'], p); sky.style.fill = ramp(['#0B3B42', '#125A61', '#2F8288', '#98C0B9', '#F8DDB0'], p);
      stars.forEach(function (c, j) { c.style.opacity = clamp(1.15 - p * 1.7 - (j % 4) * .06, 0, 1); });
      arc.style.stroke = day > .4 ? '#17191A' : '#fff';
      var ink = p > .66 ? '#17191A' : '#FFFFFF', waiting = !ok && X > askBar.x + askBar.full * .98;
      lanes.forEach(function (lane) { var held = false; lane.forEach(function (b) { b.set(held ? 0 : clamp(X - b.x, 0, b.full)); if (b.kind === 'ask' && !ok) held = X > b.x; }); });
      s.text('time', clock(p), { size: s.T ? 1.9 : 2.5, align: 'middle', fill: ink });
      var say = waiting ? 'One thing needs you' : p >= 1 ? 'Everything is done. Good morning.' : p < .02 ? 'You hand off the work' : 'Your team is working';
      s.text('say', say, { size: s.T ? .92 : .95, align: 'middle', fill: ink });
      if (s.T) s.text('foot', waiting ? 'Tap the orange bar to decide.' : ok ? d.asks[0].done : 'Drag the sun to move through the night.', { dim: true, size: .92, align: 'middle' });
      sun.setAttribute('aria-valuenow', Math.round(p * 100)); sun.setAttribute('aria-valuetext', clock(p) + ', ' + say);
      askBar.el.classList.toggle('vx-breathe', waiting);
    }
    function to(v) { p = clamp(v, 0, 1); draw(); }
    function stop() { if (auto) auto.off = true; auto = null; }
    s.slider(sky, sun, { label: 'Time of night', min: 0, max: 100, move: function (pt) { stop(); var a = arc.getPointAtLength(0).x, b = arc.getPointAtLength(L).x; to((pt.x - a) / (b - a)); }, step: function (k) { stop(); to(p + k * .05); } });
    s.button(askBar.el, d.asks[0].q + ' ' + d.asks[0].yes, function () {
      if (ok || p * (x1 - x0) + x0 < askBar.x + 4) return; ok = true; askBar.fill = hour(.55); askBar.el.style.fill = askBar.fill; askBar.el.style.stroke = askBar.fill; s.tag(askBar, d.asks[0].yes + ', done'); askBar.label.el.style.pointerEvents = 'none';
      s.ring(askBar.x + askBar.full / 2, askBar.y + askBar.h / 2, askBar.h * .7); draw(); if (p >= 1) { var nxt = lanes[2][lanes[2].length - 1]; if (nxt !== askBar) s.tween(900, function (f) { nxt.set(nxt.full * f); }, 'out'); }
    });
    to(0); auto = s.tween(6500, function (f) { to(f); }, 'line');
  };

  /* Drop a job on a worker; it runs, is handed over for review, and lands in Done. */
  SCENES.relay = function (s, d) {
    var next = 0, done = 0, lanes = [], pills = [], T = s.T, stackB = s.box('slot-stack');
    for (var i = 1; i <= 4; i++) { var tr = s.q('track-' + i), ck = s.tick('check-' + i); lanes.push({ tr: tr, ck: ck, L: tr.getTotalLength(), mid: s.nearest(tr, { x: ck.b.cx, y: ck.b.cy }), start: tr.getPointAtLength(0), busy: false }); s.text('worker-' + i, at(d.workers, i - 1), { align: T ? 'middle' : 'start', size: T ? .9 : .95 }); }
    if (!T) { s.text('tray', 'Your jobs', { size: 1 }); }
    function count() { if (T) s.text('done', done + ' done', { size: 1.1 }); else { s.text('done', String(done), { size: 2.6, align: 'middle' }); } }
    count(); if (!T) { var dl = mk('text', { x: s.box('slot-done').cx, y: s.box('slot-done').y + 82, 'text-anchor': 'middle', 'font-size': 17, 'class': 'vx-text vx-dim' }, s.root); dl.textContent = 'done'; }
    function hint(t) { if (!T) s.text('hint', t, { wrap: true, dim: true, size: .86 }); }
    function land(color) {
      done++; count(); var k = (done - 1) % (T ? 12 : 14), m = T ? mk('rect', { x: stackB.x + k * 21, y: stackB.y, width: 16, height: stackB.h, rx: 8, fill: color }, s.root) : mk('rect', { x: stackB.x, y: stackB.y + stackB.h - (k + 1) * 24, width: stackB.w, height: 17, rx: 8.5, fill: color }, s.root);
      m.setAttribute('data-stack', '1'); if (k === 0 && done > 1) [].forEach.call(s.svg.querySelectorAll('[data-stack]'), function (e) { if (e !== m) e.remove(); });
      var b = s.box(m); s.pop(m, b.cx, b.cy, .2);
    }
    function send(pill, lane) {
      if (pill.away) return; lane = lane || lanes.filter(function (l) { return !l.busy; })[0]; if (!lane) { s.pop(pill.g, pill.b.cx, pill.b.cy, .92); return; }
      pill.away = true; lane.busy = true; pill.g.style.opacity = 0; pill.g.removeAttribute('transform');
      var bar = s.trail(lane.tr, pill.color, (T ? 30 : 42)), cap = 46 / lane.L, word;
      if (!T) { var pid = 'p' + Math.random().toString(36).slice(2); bar.el.id = pid; word = mk('text', { 'font-size': 16, fill: inkOn(pill.color), 'class': 'vx-tag', dy: '.35em' }, s.root); var tp = mk('textPath', { href: '#' + pid }, word); tp.textContent = pill.str; cap = (word.getComputedTextLength() + 14) / lane.L; word = tp; word.host = tp.parentNode; }
      function pos(f) { if (word) f = Math.max(f, Math.min(.02 + cap, f + cap)); bar.set(Math.max(0, f - cap), f); if (word) { word.setAttribute('startOffset', Math.max(0, f - cap) * lane.L - 4); word.host.style.opacity = f > cap * .9 ? 1 : 0; } }
      s.tween(1500, function (f) { pos(f * lane.mid); }, 'io', function () {
        lane.ck.on(); s.wait(380, function () { s.tween(800, function (f) { pos(lane.mid + (1 - lane.mid) * f); if (f > .8) bar.el.style.opacity = (1 - f) * 5; }, 'io', function () { bar.el.remove(); if (word) word.host.remove(); lane.ck.off(); lane.busy = false; land(pill.color); }); });
      });
      s.wait(240, function () { pill.str = at(d.jobs, next++); pill.color = hour(((next * 5) % 12) / 12); pill.r.setAttribute('fill', pill.color); pill.t.setAttribute('fill', inkOn(pill.color)); fill(pill); pill.away = false; pill.g.style.opacity = 1; s.pop(pill.g, pill.b.cx, pill.b.cy, .7); });
    }
    function fill(pill) { pill.t.textContent = pill.str; pill.t.setAttribute('font-size', T ? 14 : 17); var w = pill.t.getComputedTextLength(), m = pill.b.w - 30; if (w > m) pill.t.setAttribute('font-size', (T ? 14 : 17) * m / w); pill.g.setAttribute('aria-label', 'Send: ' + pill.str); }
    [3, 2, 1].forEach(function (i) {
      var r = s.q('job-' + i), b = s.box(r), g = mk('g', {}), pill = { g: g, r: r, b: b, color: r.getAttribute('fill'), str: at(d.jobs, next++) }; r.parentNode.insertBefore(g, r); g.appendChild(r); if (T && i > 1) return;
      pill.t = mk('text', { x: b.cx, y: b.cy, 'text-anchor': 'middle', 'dominant-baseline': 'central', fill: inkOn(pill.color), 'class': 'vx-tag', 'font-weight': 500 }, g); g.classList.add('vx-grab'); g.style.touchAction = 'none'; fill(pill); pills.unshift(pill);
      var from = null, moved = false;
      s.button(g, 'Send: ' + pill.str, function (e) { if (e.type === 'keydown') send(pill); });
      g.addEventListener('pointerdown', function (e) { if (pill.away) return; from = s.point(e); moved = false; s.root.appendChild(g); s.touch(); try { g.setPointerCapture(e.pointerId); } catch (x) { /* synthetic pointer */ } });
      g.addEventListener('pointermove', function (e) { if (!from) return; var q = s.point(e), dx = q.x - from.x, dy = q.y - from.y; if (Math.abs(dx) + Math.abs(dy) > 6) moved = true; g.setAttribute('transform', 'translate(' + dx + ' ' + dy + ')'); lanes.forEach(function (l) { l.tr.style.strokeOpacity = !l.busy && near(q, l) ? .55 : 1; }); });
      function near(q, l) { return Math.hypot(q.x - l.start.x, q.y - l.start.y) < (T ? 62 : 120); }
      function up(e) { if (!from) return; var q = s.point(e), hit = null; from = null; lanes.forEach(function (l) { l.tr.style.strokeOpacity = 1; if (!l.busy && near(q, l) && (!hit || Math.hypot(q.x - l.start.x, q.y - l.start.y) < Math.hypot(q.x - hit.start.x, q.y - hit.start.y))) hit = l; }); if (hit || !moved) send(pill, hit); else { g.removeAttribute('transform'); s.pop(g, b.cx, b.cy, .85); } }
      g.addEventListener('pointerup', up); g.addEventListener('pointercancel', function () { from = null; g.removeAttribute('transform'); });
    });
    hint('Each job is checked before it counts as done.');
    s.wait(500, function () { send(pills[0]); }); s.wait(1300, function () { send(pills[pills.length > 1 ? 1 : 0]); }); s.wait(2300, function () { send(pills[pills.length > 1 ? 2 : 0]); });
    s.wait(4200, function () { hint('Your turn: drag a job onto a worker, or tap it.'); });
  };

  /* Swipe the card on the phone; the worker that was waiting gets going. */
  SCENES.phone = function (s, d) {
    var calm = d.workers.filter(function (w) { return !d.asks.some(function (a) { return a.who === w; }); });
    var bars = [1, 2, 3].map(function (i) { s.text('worker-' + i, at(calm, i - 1), { size: s.T ? .8 : .85 }); return s.bar('bar-' + i); }), full = s.box('track-1').w, gateX = s.box('gate').cx - bars[1].x, k = -1, busy = true, log = [], T = s.T;
    var gate = s.q('gate'), gb = s.box(gate), wire = s.q('wire'), wl = wire.getTotalLength(), dash = wire.getAttribute('stroke-dasharray'), cb = s.box('card'), ys = 1;
    s.text('app', 'amux', { align: 'middle', size: T ? .9 : .95 });
    var yes = s.pill('yes', 'Yes', 'Yes', function () { answer(true); }, true), no = s.pill('no', 'Later', 'Later', function () { answer(false); });
    s.text('who', ' ', {}); s.text('ask', ' ', { wrap: true });
    var g = s.group(['card', 'text-who', 'text-ask']); g.appendChild(no.el); g.appendChild(yes.el); g.classList.add('vx-grab'); g.style.touchAction = 'pan-y';
    function off(x, y, r) { g.setAttribute('transform', 'translate(' + x + ' ' + (y || 0) + ') rotate(' + (r || 0) + ' ' + cb.cx + ' ' + (cb.y + cb.h) + ')'); }
    function wireTo(f) { wire.style.opacity = f; }
    function show() {
      var a = at(d.asks, k); s.text('who', a.who + ' needs you', { fill: 'var(--s-you-text,#A93F10)', size: T ? .9 : .82 }); s.text('ask', a.q, { wrap: true, size: T ? 1.15 : 1.12 }); yes.say(a.yes); no.say(a.no || 'Later');
      gate.style.opacity = 1; s.pop(gate, gb.cx, gb.cy, .2); s.ring(gb.cx, gb.cy, gb.w / 2); s.tween(300, wireTo, 'out');
      off(0, 40); g.style.opacity = 1; g.style.pointerEvents = ''; s.tween(520, function (f) { off(0, 460 * (1 - f) * (T ? .6 : 1)); }, 'back', function () { busy = false; });
    }
    function answer(good, x) {
      if (busy) return; busy = true; g.style.pointerEvents = 'none'; var a = at(d.asks, k), dir = good ? 1 : -1; x = x || 0;
      s.tween(380, function (f) { off(x + dir * cb.w * 1.7 * f, 0, dir * 16 * f); g.style.opacity = 1 - f; }, 'io');
      log.unshift((good ? a.yes : a.no || 'Later') + ': ' + a.who); if (!T) logs();
      if (!good) { wireTo(0); gate.style.opacity = 0; s.wait(900, function () { s.tween(260, function (f) { bars[1].el.style.opacity = 1 - f; }, 'line', run); }); return; }
      var dot = mk('circle', { r: T ? 5 : 9, fill: 'var(--s-teal,#0D7377)' }, s.root);
      s.tween(520, function (f) { var pt = wire.getPointAtLength(wl * (1 - f)); dot.setAttribute('cx', pt.x); dot.setAttribute('cy', pt.y); }, 'io', function () {
        dot.remove(); wireTo(0); gate.style.opacity = 0; s.ring(gb.cx, gb.cy, gb.w / 2, 'var(--s-teal,#0D7377)');
        s.tween(1100, function (f) { bars[1].set(gateX + (full - gateX) * f); }, 'io', function () { s.wait(500, function () { s.tween(260, function (f) { bars[1].el.style.opacity = 1 - f; }, 'line', function () { run(); }); }); });
      });
    }
    var rows = []; function logs() { var b = s.box('slot-log'); rows.forEach(function (r) { r.remove(); }); rows = log.slice(0, 3).map(function (t, i) { var e = mk('text', { x: b.x + 8, y: b.y + 20 + i * 32, 'font-size': 17, 'class': 'vx-text vx-dim' }, s.root); e.textContent = t; return e; }); }
    function run() { k++; s.text('worker-2', at(d.asks, k).who, { size: T ? .8 : .85 }); bars[1].set(0); s.tween(1000, function (f) { bars[1].set(gateX * f); }, 'io', show); }
    var from = null, dx = 0;
    g.addEventListener('pointerdown', function (e) { if (busy) return; from = s.point(e); dx = 0; s.touch(); });
    s.svg.addEventListener('pointermove', function (e) { if (!from) return; dx = s.point(e).x - from.x; if (Math.abs(dx) > 8) { try { g.setPointerCapture(e.pointerId); } catch (x) { /* synthetic pointer */ } } off(dx, 0, dx / 22); });
    function up() { if (!from) return; from = null; var x = dx; if (Math.abs(x) > cb.w * .28) answer(x > 0, x); else if (x) s.tween(260, function (f) { off(x * (1 - f), 0, x * (1 - f) / 22); }, 'back'); }
    s.svg.addEventListener('pointerup', up); s.svg.addEventListener('pointercancel', up);
    g.style.opacity = 0; g.style.pointerEvents = 'none'; gate.style.opacity = 0; wireTo(0); bars[1].set(0);
    var t0 = s.now; s.each(function (t) { var f = (t - t0) / 1000; if (REDUCE) f = 6; bars[0].set(full * (.12 + .88 * ((f / 9 + .25) % 1))); bars[2].set(full * (.12 + .88 * ((f / 13 + .5) % 1))); return REDUCE ? false : undefined; });
    run();
  };

  /* Turn the hand past the usage limit; work waits, then resumes by itself. */
  SCENES.limit = function (s, d) {
    var A = 235 / 600, B = 370 / 600, dial = s.q('dial'), hand = s.q('hand'), L = dial.getTotalLength(), p = 0, auto = null, use = [], rows = [], T = s.T;
    var parts = [[0, A, hour(.12)], [B, 1, hour(.78)]].map(function (q) { var t = s.trail(dial, q[2]); t.a = q[0]; t.b = q[1]; return t; });
    var pause = s.trail(dial, 'var(--s-you,#D1521B)', T ? 3 : 5); for (var i = 1; i <= 10; i++) use.push({ e: s.q('use-' + i), b: s.box('use-' + i) });
    s.text('from', '9 pm', { align: 'middle', dim: true, size: .85 }); s.text('to', '7 am', { align: 'middle', dim: true, size: .85 }); s.text('usage', 'Usage left', { dim: true, size: .9, align: T ? 'middle' : 'start' });
    var EV = [[0, '9:00', at(d.jobs, 0) + ' starts'], [A, '12:55', 'Usage limit. Work waits.'], [B, '3:10', 'Limit resets. Back to work.'], [.985, '7:00', at(d.jobs, 0) + ', done']];
    for (i = 1; s.q('row-' + i); i++) (function (i) { var r = s.q('row-' + i), b = s.box(r), g = mk('g', {}, s.root); g.appendChild(r); var t1 = mk('text', { x: b.x + (T ? 16 : 24), y: b.cy, 'dominant-baseline': 'central', 'font-size': T ? 14 : 18, 'class': 'vx-text vx-dim' }, g), t2 = mk('text', { x: b.x + (T ? 62 : 92), y: b.cy, 'dominant-baseline': 'central', 'font-size': T ? 14 : 18, 'class': 'vx-text' }, g);
      rows.push({ g: g, say: function (e) { if (t2.__s === e[2]) return; t2.__s = e[2]; t1.textContent = e[1]; t2.textContent = e[2]; var m = b.w - (T ? 78 : 116), w = t2.getComputedTextLength(); if (w > m) t2.setAttribute('font-size', (T ? 14 : 18) * m / w); } }); })(i);
    if (!T) rows.forEach(function (r, j) { r.say(EV[j]); r.y = 0; });
    function draw() {
      var pt = dial.getPointAtLength(p * L), wait = p >= A && p < B, left = p < A ? 1 - p / A : wait ? 0 : 1 - (p - B) / (1 - B) * .72;
      hand.setAttribute('cx', pt.x); hand.setAttribute('cy', pt.y); hand.style.fill = wait ? 'var(--s-card,#fff)' : ramp(['#C3D9D1', '#F6E7C6', '#F0A779'], p); hand.style.stroke = wait ? 'var(--s-you,#D1521B)' : 'var(--s-ink,#17191A)';
      parts.forEach(function (t) { t.set(t.a, clamp(p, t.a, t.b)); }); pause.set(A + .035, clamp(p, A + .035, B - .035));
      use.forEach(function (u, j) { var f = clamp(left * 10 - j, T ? .22 : .08, 1), y = u.b.y + u.b.h; u.e.setAttribute('transform', T ? 'translate(' + u.b.cx * (1 - f) + ' 0) scale(' + f + ' 1)' : 'translate(0 ' + y * (1 - f) + ') scale(1 ' + f + ')'); u.e.style.opacity = f < .23 ? .35 : 1; });
      s.text('time', clock(p), { align: 'middle', size: T ? 2.1 : 2.6 });
      var say = p >= 1 ? 'Done by morning' : wait ? 'Waiting for the reset' : p >= B ? 'Back to work by itself' : 'Working'; s.text('state', say, { align: 'middle', size: .95, fill: wait ? 'var(--s-you-text,#A93F10)' : 'var(--s-dim,#565B5C)' });
      if (T) { var cur = EV[0]; EV.forEach(function (e) { if (p >= e[0]) cur = e; }); rows[0].say(cur); } else rows.forEach(function (r, j) { r.g.style.opacity = p >= EV[j][0] ? 1 : .18; });
      hand.setAttribute('aria-valuenow', Math.round(p * 100)); hand.setAttribute('aria-valuetext', clock(p) + ', ' + say);
    }
    function to(v) { p = clamp(v, 0, 1); draw(); }
    s.slider(dial, hand, { label: 'Time of night', min: 0, max: 100, move: function (pt) { if (auto) auto.off = true; var v = s.nearest(dial, pt); if (Math.abs(v - p) < .6 || p === 0) to(v); }, step: function (k) { if (auto) auto.off = true; to(p + k * .04); } }); dial.style.touchAction = 'none'; parts.concat(pause).forEach(function (t) { t.el.style.pointerEvents = 'none'; });
    to(0); auto = s.tween(7000, to, 'line');
  };

  /* Grow a worktree for each agent; tap a finished one to merge it. */
  SCENES.branches = function (s, d) {
    var trunk = s.trail(s.q('trunk'), hour(.05)), merged = 0, T = s.T, B = [];
    for (var i = 1; i <= 4; i++) { var tr = s.q('track-' + i) || s.q('branch-' + i), ck = s.tick('check-' + i), b = s.box(tr); B.push({ i: i - 1, tr: tr, ck: ck, mid: s.nearest(tr, { x: ck.b.cx, y: ck.b.cy }), run: s.trail(tr, hour([.08, .35, .62, .85][i - 1])), b: b, st: 0 }); }
    B.forEach(function (o) {
      var c = hour([.08, .35, .62, .85][o.i]), x = o.b.x + (T ? 62 : 128), y = o.b.y, tx = o.t = mk('text', { x: x, y: y, 'dominant-baseline': 'central', 'font-size': T ? 12.5 : 18, fill: inkOn(c), 'class': 'vx-tag' }, s.root); tx.style.pointerEvents = 'none';
      o.room = o.ck.b.x - x - 8; o.g = mk('g', {}); o.tr.parentNode.insertBefore(o.g, o.tr); [o.tr, o.run.el, o.ck.c, o.ck.c.nextSibling].forEach(function (e) { o.g.appendChild(e); }); s.root.appendChild(tx); o.run.set(0, 0); o.tr.style.opacity = .5; o.ck.c.style.opacity = 0;
      s.button(o.g, 'Worktree ' + (o.i + 1), function () { if (o.st === 0) grow(o); else if (o.st === 2) merge(o); });
    });
    function lab(o, t) { o.t.textContent = t; o.t.setAttribute('font-size', T ? 12.5 : 18); var w = o.t.getComputedTextLength(); if (w > o.room) o.t.setAttribute('font-size', (T ? 12.5 : 18) * o.room / w); o.g.setAttribute('aria-label', t); }
    function main() { s.text('trunk', merged ? 'main: ' + merged + ' of 4 merged' : 'main', { align: 'middle', size: .92, fill: merged > 1 ? '#fff' : '' }); }
    function grow(o) {
      if (o.st) return; o.st = 1; o.tr.style.opacity = 1; o.ck.c.style.opacity = 1; var name = at(d.jobs, o.i), shown = false;
      s.tween(2300, function (f) { o.run.set(0, o.mid * f); if (!shown && f > .55) { shown = true; lab(o, name); } }, 'io', function () { o.st = 2; o.ck.on(); s.ring(o.ck.b.cx, o.ck.b.cy, o.ck.b.w / 2, 'var(--s-teal,#0D7377)'); s.wait(700, function () { if (o.st === 2) lab(o, 'Tests pass. Tap to merge'); }); btn(); });
    }
    function merge(o) {
      o.st = 3; lab(o, 'Merged'); s.tween(800, function (f) { o.run.set(0, o.mid + (1 - o.mid) * f); }, 'io', function () {
        merged++; var a = (merged - 1) / 4, e = o.tr.getPointAtLength(o.tr.getTotalLength()); s.ring(e.x, e.y, T ? 12 : 24, 'var(--s-teal,#0D7377)'); s.tween(600, function (f) { trunk.set(0, a + f / 4); }, 'out'); main(); s.root.appendChild(s.q('text-trunk'));
        s.tween(500, function (f) { o.g.style.opacity = 1 - f * .55; }, 'out'); btn();
      });
    }
    function reset() { merged = 0; trunk.set(0, 0); B.forEach(function (o) { o.st = 0; o.ck.off(); o.run.set(0, 0); o.t.textContent = ''; o.g.style.opacity = 1; o.tr.style.opacity = .5; o.ck.c.style.opacity = 0; }); main(); btn(); }
    var plus = s.pill('plus', 'Start an agent', 'Start an agent', function () { var o = B.filter(function (b) { return !b.st; })[0], r = B.filter(function (b) { return b.st === 2; })[0]; if (o) grow(o); else if (r) merge(r); else if (merged === 4) reset(); }, true);
    function btn() { plus.say(B.some(function (b) { return !b.st; }) ? 'Start an agent' : B.some(function (b) { return b.st === 2; }) ? 'Merge the next one' : merged === 4 ? 'Go again' : 'Working'); }
    trunk.set(0, 0); trunk.el.style.pointerEvents = 'none'; main(); s.wait(300, function () { grow(B[0]); }); s.wait(1200, function () { grow(B[1]); btn(); });
  };

  /* Papers ride the belt; the odd one comes to your desk. */
  SCENES.sorter = function (s, d) {
    var T = s.T, names = ['paper-sheet', 'paper-band', 'paper-line-1', 'paper-line-2', 'paper-line-3', 'paper-line-4', 'paper-mark'], src = s.group(names), pb = s.box('paper-sheet'), gate = s.box('gate'), beam = s.q('beam'), desk = s.box('desk'), stackB = s.box('slot-stack'), n = 0, done = 0, held = null, idle = 0, k = 0, alive = true;
    var mark = s.q('paper-mark'); src.style.display = 'none'; beam.style.opacity = 0; s.text('gate', T ? 'amux' : 'amux reads it', { align: 'middle', size: T ? .9 : .82, fill: '#fff' });
    [].forEach.call([s.q('gate'), beam, s.q('gate-top'), s.q('text-gate')], function (e) { s.root.appendChild(e); });
    var dg = s.group(['desk']), yes = s.pill('yes', 'Yes', 'Yes', function () { decide(true); }, true), no = s.pill('no', 'Hold', 'Hold', function () { decide(false); }), deskEl = s.q('desk'), youStroke = deskEl.getAttribute('style');
    function count() { s.text('done', done + (T ? ' filed' : ' filed without you'), { size: T ? 1.05 : 1 }); }
    function land(c) { done++; count(); var m, i; if (T) { i = (done - 1) % 11; m = mk('rect', { x: stackB.x + i * 21, y: stackB.y, width: 16, height: stackB.h, rx: 8, fill: c }, s.root); } else { i = (done - 1) % 18; m = mk('rect', { x: stackB.x + (i % 6) * 39, y: stackB.y + Math.floor(i / 6) * 32, width: 33, height: 22, rx: 11, fill: c }, s.root); } if (!i) [].forEach.call(s.svg.querySelectorAll('[data-stack]'), function (e) { e.remove(); }); m.setAttribute('data-stack', '1'); var b = s.box(m); s.pop(m, b.cx, b.cy, .2); }
    function empty() { held = null; deskEl.setAttribute('style', youStroke); deskEl.style.stroke = 'var(--s-line,#B9C2BC)'; yes.el.style.display = no.el.style.display = 'none'; s.text('who', 'Your desk', { dim: true, fill: 'var(--s-dim,#565B5C)', size: T ? .9 : .82 }); s.text('ask', 'Nothing needs you right now.', { wrap: true, size: T ? 1 : 1.12 }); }
    function ask(sheet) { var a = at(d.asks, k++); held = { a: a, el: sheet }; idle = 0; deskEl.setAttribute('style', youStroke); yes.el.style.display = no.el.style.display = ''; s.text('who', a.who + ' needs you', { fill: 'var(--s-you-text,#A93F10)', size: T ? .9 : .82 }); s.text('ask', a.q, { wrap: true, size: T ? 1.05 : 1.12 }); yes.say(a.yes); no.say(a.no || 'Hold'); s.pop(dg, desk.cx, desk.cy, .94); }
    function decide(good) { if (!held) return; var a = held.a; idle = 0; yes.el.style.display = no.el.style.display = 'none'; deskEl.style.stroke = good ? 'var(--s-teal,#0D7377)' : 'var(--s-line,#B9C2BC)'; s.text('who', good ? 'Done' : 'On hold', { fill: 'var(--s-dim,#565B5C)', size: T ? .9 : .82 }); s.text('ask', good ? a.done : 'It stays here until you decide.', { wrap: true, size: T ? 1 : 1.05 }); if (good) land(hour(.85)); var h = held; s.wait(2300, function () { if (held === h) empty(); }); if (!running) feed(); }
    var running = false;
    function feed() {
      if (idle >= 7) { running = false; return; } running = true; idle++; var i = n++, odd = i % 4 === 2 && !held, c = hour([.1, .35, .6, .8, .25][i % 5]), g = src.cloneNode(true); g.style.display = ''; g.children[1].setAttribute('fill', c); var mk2 = g.children[6]; mk2.style.opacity = 0; s.root.insertBefore(g, s.q('gate'));
      var lab = mk('text', { x: pb.cx, y: pb.y - (T ? 12 : 20), 'text-anchor': 'middle', 'font-size': T ? 13 : 18, 'class': 'vx-text' }, g); lab.textContent = at(d.papers, i);
      var stop = gate.cx - pb.cx, x = -pb.x - pb.w - 40;
      function put(X, Y, r, z) { g.setAttribute('transform', 'translate(' + X + ' ' + (Y || 0) + ')' + (r ? ' rotate(' + r + ' ' + pb.cx + ' ' + pb.cy + ')' : '') + (z ? ' translate(' + pb.cx * (1 - z) + ' ' + pb.cy * (1 - z) + ') scale(' + z + ')' : '')); }
      s.tween(1150, function (f) { put(x + (stop - x) * f); lab.style.opacity = clamp((.86 - f) * 8, 0, 1); }, 'io', function () {
        beam.style.opacity = 1; s.tween(620, function (f) { beam.setAttribute('transform', 'translate(0 ' + (Math.sin(f * Math.PI * 2) * gate.h * .32) + ')'); }, 'line', function () {
          beam.style.opacity = 0; mk2.style.opacity = 1; if (odd) mk2.style.fill = 'var(--s-you,#D1521B)'; else mk2.style.fill = 'var(--s-teal,#0D7377)';
          if (odd) { s.root.appendChild(g); s.tween(700, function (f) { put(stop + (desk.cx - gate.cx) * f, (desk.cy - pb.cy) * f - Math.sin(f * Math.PI) * (T ? 10 : 60), 8 * f, 1 - .75 * f); g.style.opacity = f > .8 ? (1 - f) * 5 : 1; }, 'io', function () { g.remove(); ask(g); }); }
          else { var tx = stackB.x + 30 - gate.cx, ty = stackB.cy - pb.cy; s.tween(850, function (f) { put(stop + tx * f, ty * f * f * f, 0, 1 - .72 * f * f); g.style.opacity = f > .85 ? (1 - f) * 6 : 1; }, 'io', function () { g.remove(); land(c); }); }
          s.wait(260, feed);
        });
      });
    }
    if (!T) s.text('head', d.head || 'Paper comes in. The usual ones file themselves.', { wrap: true, size: 1.5 }); count(); empty(); feed();
  };

  /* Slide from one agent to six and watch the same night. */
  SCENES.versus = function (s, d) {
    var T = s.T, team = [], one, n = 1, knob = s.q('knob'), stops = []; function lane(i) { var a = []; for (var j = 1; j <= 5; j++) { var b = s.bar('bar-' + i + '-' + j); b.set(0); a.push(b); } return a; }
    one = lane(0); for (var i = 1; i <= 6; i++) { team.push({ bars: lane(i), f: 0, on: null }); s.text('name-' + i, at(d.workers, i - 1), { size: .88 }); stops.push(s.box('stop-' + i).cx); }
    s.text('name-0', 'agent', { size: .88 }); s.text('head-one', 'One agent, one job at a time', { dim: true, size: .9 }); s.text('head-team', 'A team on one board, the same night', { dim: true, size: .9 });
    function fill(bars, f) { var t = f * bars.length; bars.forEach(function (b, j) { b.set(b.full * clamp(t - j, 0, 1)); }); }
    function set(v, quiet) {
      v = clamp(v, 1, 6); var ch = v !== n; n = v; team.forEach(function (l, i) { var on = i < n; s.q('text-name-' + (i + 1)).style.opacity = on ? 1 : .35; if (on === l.on) return; l.on = on; if (l.tw) l.tw.off = true; var a = l.f, b = on ? 1 : 0; l.tw = s.tween(on ? 1300 : 350, function (f) { l.f = a + (b - a) * f; fill(l.bars, l.f); }, on ? 'io' : 'out'); });
      s.text('team', n * 5 + ' jobs', { size: T ? 1.2 : 1.9, align: 'middle' }); s.text('hint', (T ? 'Slide: ' : '') + n + (n > 1 ? ' workers' : ' worker') + (T ? ', ' + n * 5 + ' sample jobs by 7 am' : ''), { size: .9, align: T ? 'middle' : 'start', dim: true }); knob.setAttribute('aria-valuenow', n); knob.setAttribute('aria-valuetext', n + ' workers, ' + n * 5 + ' jobs');
      if (ch && !quiet) s.ring(stops[n - 1], +knob.getAttribute('cy'), T ? 20 : 26, 'var(--s-teal,#0D7377)');
    }
    function snap() { var a = +knob.getAttribute('cx'), b = stops[n - 1]; s.tween(220, function (f) { knob.setAttribute('cx', a + (b - a) * f); }, 'out'); }
    s.slider(s.q('rail'), knob, { label: 'Workers', min: 1, max: 6, move: function (pt) { auto.forEach(function (j) { j.off = true; }); var x = clamp(pt.x, stops[0], stops[5]); knob.setAttribute('cx', x); set(1 + Math.round((x - stops[0]) / (stops[5] - stops[0]) * 5)); }, end: snap, step: function (k) { auto.forEach(function (j) { j.off = true; }); set(n + k); snap(); } }); s.q('rail').style.touchAction = 'none';
    for (i = 1; i <= 6; i++) s.q('stop-' + i).style.pointerEvents = 'none';
    s.text('one', '5 jobs', { size: T ? 1.2 : 1.5, align: 'middle' }); knob.setAttribute('cx', stops[0]); s.tween(2600, function (f) { fill(one, f); }, 'io'); set(1, true);
    var auto = [2, 3, 4].map(function (v, j) { return s.wait(1300 + j * 800, function () { set(v, true); snap(); }); });
  };

  /* Shut the laptop; the server keeps going. */
  SCENES.lid = function (s, d) {
    var T = s.T, open = true, phone = true, n = 0, lanes = [], screen = s.group(['screen', 'screen-bar-1', 'screen-bar-2', 'screen-bar-3']), sb = s.box('screen'), hinge = sb.y + sb.h, wl = s.q('wire-laptop'), wp = s.q('wire-phone'), auto;
    var ph = s.group(['phone', 'phone-bar-1', 'phone-bar-2', 'phone-bar-3', 'phone-bar-4']), lap = s.group(['base']); lap.insertBefore(screen, lap.firstChild);
    for (var i = 1; i <= 4; i++) (function (i) { var b = s.bar('bar-' + i), full = s.box('track-' + i).w; b.full = full; lanes.push({ b: b, p: [.35, .1, .55, .2][i - 1], v: [11, 15, 9, 13][i - 1], small: ['screen-bar-' + i, 'phone-bar-' + i].filter(function (k) { return s.q(k); }).map(function (k) { return s.bar(k); }) }); b.set(full); s.tag(b, at(d.jobs, n++)); })(i);
    function say() { var c = (open ? 1 : 0) + (phone ? 1 : 0); s.text('server', c ? 'Your amux server' : 'Still working', { align: 'middle', size: T ? 1 : 1.05 }); s.text('laptop', open ? 'Tap to close' : 'Closed', { align: 'middle', dim: true, size: .9 }); s.text('phone', phone ? 'Phone' : 'Off', { align: 'middle', dim: true, size: .9 }); lap.setAttribute('aria-label', open ? 'Close the laptop' : 'Open the laptop'); ph.setAttribute('aria-label', phone ? 'Turn the phone off' : 'Turn the phone on'); }
    function wire(w, on) { w.style.stroke = on ? '' : 'var(--s-line,#B9C2BC)'; if (on) w.style.stroke = 'var(--s-teal,#0D7377)'; w.setAttribute('stroke-dasharray', on ? 'none' : T ? '2 7' : '2 11'); }
    function lid() { open = !open; var a = open ? .05 : 1, b = open ? 1 : .05; s.tween(open ? 480 : 420, function (f) { var k = a + (b - a) * f; screen.setAttribute('transform', 'translate(0 ' + hinge * (1 - k) + ') scale(1 ' + k + ')'); }, open ? 'back' : 'io'); wire(wl, open); say(); s.ring(s.box('server').cx, s.box('server').y + (T ? 20 : 36), T ? 14 : 24, 'var(--s-teal,#0D7377)'); }
    function cell() { phone = !phone; ph.style.opacity = 1; [1, 2, 3, 4].forEach(function (i) { s.q('phone-bar-' + i).parentNode; }); lanes.forEach(function (l) { l.small.forEach(function (b) { if (ph.contains(b.el)) b.el.style.visibility = phone ? '' : 'hidden'; }); }); wire(wp, phone); say(); }
    s.button(lap, 'Close the laptop', function () { if (auto) auto.off = true; lid(); }); s.button(ph, 'Turn the phone off', cell);
    var step = function (dt) { lanes.forEach(function (l) { l.p += dt / 1000 / l.v; if (l.p >= 1) { l.p = 0; l.b.fill = hour(((n * 5) % 13) / 12); l.b.el.setAttribute('fill', l.b.fill); s.tag(l.b, at(d.jobs, n++)); s.ring(l.b.x + l.b.full, l.b.y + l.b.h / 2, l.b.h * .4, 'var(--s-teal,#0D7377)'); } var f = .06 + .94 * l.p; l.b.set(l.b.full * f); l.small.forEach(function (b) { b.set(b.full * f); }); }); };
    step(0); if (!REDUCE) s.each(function (t, dt) { step(dt); }); say(); wire(wl, true); wire(wp, true); auto = s.wait(2400, function () { lid(); });
  };

  /* Start a box for one goal; it works, meets the goal and folds itself away. */
  SCENES.box = function (s, d) {
    var names = ['shadow', 'flap-1', 'flap-2', 'body', 'track-1', 'track-2', 'track-3'], bars = [1, 2, 3].map(function (i) { return s.bar('bar-' + i); }), b = s.box('body'), run = 0, busy = false, f1 = s.q('flap-1'), f2 = s.q('flap-2');
    var g = s.group(names); bars.forEach(function (x) { g.appendChild(x.el); }); s.text('goal', ' ', { align: 'middle' }); g.appendChild(s.q('text-goal'));
    var plus = s.pill('plus', 'Start a box', 'Start a box', function () { start(); }, true);
    function size(k) { g.setAttribute('transform', 'translate(' + b.cx * (1 - k) + ' ' + (b.y + b.h) * (1 - k) + ') scale(' + Math.max(k, .001) + ')'); g.style.opacity = clamp(k * 4, 0, 1); }
    function flaps(k) { f1.setAttribute('transform', 'translate(0 ' + b.y * (1 - k) + ') scale(1 ' + k + ')'); f2.setAttribute('transform', 'translate(0 ' + b.y * (1 - k) + ') scale(1 ' + k + ')'); f1.style.opacity = f2.style.opacity = k < .08 ? 0 : 1; }
    function say(t) { s.text('state', t, { align: 'middle', dim: true, size: 1.05 }); }
    function start() {
      if (busy) return; busy = true; var r = run++, goals = ['Goal: a pickup page', 'Goal: fix the slow search', 'Goal: March report']; plus.el.style.opacity = .35; bars.forEach(function (x, i) { x.set(0); s.tag(x, [['Build the page', 'Test on a phone', 'Goal met'], ['Find the slow query', 'Add the index', 'Goal met'], ['Collect the numbers', 'Write it up', 'Goal met']][r % 3][i]); x.label.el.style.opacity = 0; g.appendChild(x.label.el); });
      s.text('goal', at(goals, r), { align: 'middle' }); say('A cloud machine starts'); flaps(1);
      s.tween(620, size, 'back', function () {
        s.tween(350, function (f) { flaps(1 - f * .96); }, 'io'); say('It works on one goal');
        (function next(i) { if (i === 3) return finish(); s.tween([1300, 1300, 600][i], function (f) { bars[i].set(bars[i].full * f); }, 'io', function () { next(i + 1); }); })(0);
      });
    }
    function finish() { s.ring(b.cx, b.cy, b.h * .4, 'var(--s-teal,#0D7377)'); say('Goal met'); s.wait(1300, function () { say('The box deletes itself'); s.tween(700, function (f) { size(1 - f); }, 'io', function () { busy = false; plus.el.style.opacity = 1; plus.say('Start another'); say('Nothing left running'); }); }); }
    size(0); start();
  };

  /* ── the operating-system set ── */
  function each(n, fn) { for (var i = 1; i <= n; i++) fn(i); }
  /* Every drawn layer whose name begins with one of these, as one group. */
  function gather(s, stems) { var list = Object.keys(s.parts).filter(function (k) { return stems.some(function (p) { return k === p || k.indexOf(p + '-') === 0; }); }).filter(function (k) { return s.q(k).parentNode === s.root; }); return s.group(list); }
  function arrows(list, pick) { list.forEach(function (el, i) { var was = el.onkeydown; el.onkeydown = function (e) { var d = { ArrowDown: 1, ArrowRight: 1, ArrowUp: -1, ArrowLeft: -1 }[e.key]; if (!d) { if (was) was(e); return; } e.preventDefault(); var n = (i + d + list.length) % list.length; list[n].focus(); pick(n + 1); }; }); }

  /* amux in four layers. */
  SCENES.system = function (s, d) {
    var W = d.system, T = s.T, L = [], cur = 0, dead = false;
    each(4, function (i) {
      var g = gather(s, ['side-' + i, 'plate-' + i, 'it-' + i]), th = [1, 2, 3].map(function (k) { return s.q('thread-' + i + '-' + k); }).filter(Boolean); L.push({ g: g, th: th, y: 0, o: 1 });
      s.button(g, W[i - 1][0] + '. ' + W[i - 1][1], function () { dead = true; pick(cur === i ? 0 : i); });
      if (!T) { s.text('name-' + i, W[i - 1][0], { size: 1.18, weight: 600 }); s.text('sub-' + i, W[i - 1][1], { wrap: true, dim: true, size: .9 }); s.q('row-' + i).style.cursor = 'pointer'; s.q('row-' + i).addEventListener('click', function () { s.touch(); dead = true; pick(cur === i ? 0 : i); }); }
    });
    arrows(L.map(function (l) { return l.g; }), function (i) { dead = true; pick(i); });
    function pick(i) {
      cur = i; L.forEach(function (l, j) {
        var above = i && j + 1 < i, o0 = l.o, y0 = l.y, o1 = above ? .1 : i && j + 1 > i ? .45 : 1, y1 = above ? -(T ? 7 : 12) : 0;
        l.o = o1; l.y = y1; l.g.setAttribute('aria-pressed', i === j + 1);
        s.tween(420, function (f) { l.g.style.opacity = o0 + (o1 - o0) * f; l.g.setAttribute('transform', 'translate(0 ' + (y0 + (y1 - y0) * f) + ')'); l.th.forEach(function (p) { p.style.opacity = above ? 1 - f * .85 : Math.max(+p.style.opacity || 0, f); }); }, 'io');
        if (!T) { var on = !i || i === j + 1; s.q('mark-' + (j + 1)).style.opacity = i === j + 1 ? 1 : .16; s.parts['text-name-' + (j + 1)].style.opacity = s.parts['text-sub-' + (j + 1)].style.opacity = on ? 1 : .55; }
      });
      if (T) { s.text('name', i ? W[i - 1][0] : d.systemHead, { size: 1.22, weight: 600 }); s.text('sub', i ? W[i - 1][1] : d.systemSub, { wrap: true, dim: true, size: .96 }); }
    }
    L.forEach(function (l) { l.g.style.opacity = 0; l.o = 0; }); pick(0);
    L.slice().reverse().forEach(function (l, n) { var was = l.g.getAttribute('transform'); l.g.style.opacity = 0; s.tween(380 + n * 260, function (f, t) { var k = clamp((t * (380 + n * 260) - n * 260) / 380, 0, 1); l.g.setAttribute('transform', 'translate(0 ' + (-40 * (1 - k)) + ')'); l.g.style.opacity = k; }, 'line'); });
    if (!REDUCE) s.each(function (t) { L.forEach(function (l, j) { l.th.forEach(function (p, k) { p.setAttribute('stroke-dashoffset', (k % 2 ? 1 : -1) * t / 45); }); }); });
    (function tour(i) { s.wait(i === 1 ? 2600 : 2300, function () { if (dead) return; pick(i > 4 ? 0 : i); if (i <= 4) tour(i + 1); }); })(1);
  };

  /* One task from the ask to the proof. */
  SCENES.lifecycle = function (s, d) {
    var W = d.life, T = s.T, track = s.q('track'), fill = s.trail(track, 'var(--s-teal,#0D7377)'), tok = s.q('token'), tk = [], at0 = 0, entries = 0, state = '', loop = s.q('loop'), run = 0;
    s.root.appendChild(tok); each(7, function (i) { tk.push(s.tick('st-' + i)); s.text('name-' + i, W.steps[i - 1][0], { align: T ? 'start' : 'middle', size: T ? .96 : .95, weight: 600 }); });
    s.root.appendChild(tok); s.text('title', W.title, { size: T ? 1.1 : 1.35, weight: 600 });
    var yes = s.pill('yes', W.yes, W.yes, function () { if (state !== 'gate') return; state = ''; note(5, W.approved, 1); light(5); gate(false, W.going); go(4, 5); }, true), back = s.pill('back', W.no, W.no, function () { if (state !== 'gate') return; state = ''; gate(false, W.again); note(5, W.sent, 1); s.tween(900, function (f) { var x = place(4 - 2 * f); fill.set(0, x); }, 'io', function () { at0 = 2; [3, 4].forEach(function (i) { tk[i - 1].off(); }); go(2, 3); }); });
    function place(i) { var p = track.getPointAtLength(fill.L * i / 6); tok.setAttribute('cx', p.x); tok.setAttribute('cy', p.y); return i / 6; }
    function note(i, t, you) { entries++; var e = s.text('what-' + i, t, { wrap: !T, align: T ? 'start' : 'middle', size: T ? .9 : .78, dim: !you, fill: you ? 'var(--s-you-text,#A93F10)' : undefined, force: true }); e.style.opacity = 0; s.tween(260, function (f) { e.style.opacity = f; }); if (!T) s.text('rec', entries + (entries === 1 ? ' entry' : ' entries') + ' in the record', { align: 'end', dim: true, size: .92 }); }
    function light(i) { tk[i - 1].on(); }
    function gate(on, t) { s.text('ask', t, { wrap: !T, size: T ? .98 : 1.02, weight: 500, fill: on ? 'var(--s-you-text,#A93F10)' : 'var(--s-dim,#565B5C)', force: true }); yes.el.style.opacity = back.el.style.opacity = on ? 1 : .3; yes.el.setAttribute('aria-disabled', !on); back.el.setAttribute('aria-disabled', !on); var g = s.q('gate'); g.style.stroke = on ? 'var(--s-you,#D1521B)' : 'var(--s-line,#B9C2BC)'; g.style.strokeWidth = on ? (T ? 2.5 : 4) : 1.5; }
    function go(from, to) { // stations are 0..6
      if (to > 6) { gate(false, W.end); s.ring(s.box('st-7').cx, s.box('st-7').cy, s.box('st-7').w * .7, 'var(--s-teal,#0D7377)'); return; }
      s.tween(760, function (f) { fill.set(0, place(from + (to - from) * f)); }, 'io', function () {
        at0 = to;
        if (to === 3 && !run) { // the first check finds a mistake, and the work goes back by itself
          run = 1; note(4, W.fail); s.wait(900, function () { var l = loop.getTotalLength(); s.tween(900, function (f) { var p = loop.getPointAtLength(l * f); tok.setAttribute('cx', p.x); tok.setAttribute('cy', p.y); fill.set(0, (3 - f) / 6); }, 'io', function () { note(3, W.fixed); s.wait(700, function () { go(2, 3); }); }); }); return;
        }
        if (to === 4) { state = 'gate'; note(5, W.waits, 1); s.ring(s.box('st-5').cx, s.box('st-5').cy, s.box('st-5').w * .7); gate(true, W.ask); return; }
        note(to + 1, W.steps[to][1]); light(to + 1); s.wait(520, function () { go(to, to + 1); });
      });
    }
    fill.set(0, 0); place(0); gate(false, W.start); note(1, W.steps[0][1]); light(1); s.wait(700, function () { go(0, 1); });
  };

  /* Where a number came from. */
  SCENES.lineage = function (s, d) {
    var W = d.line, T = s.T, E = [['ask', 'agent'], ['agent', 'orders'], ['agent', 'bank'], ['agent', 'rule'], ['orders', 'book'], ['bank', 'book'], ['rule', 'book'], ['book', 'report'], ['ok', 'report']], auto = true, lines = {}, nodes = {}, order = ['report', 'ok', 'book', 'bank', 'orders', 'rule', 'agent', 'ask'];
    E.forEach(function (e) { var k = e.join('-'); lines[k] = s.trail(s.q('e-' + k), 'var(--s-teal,#0D7377)', T ? 3.5 : 6); lines[k].set(0, 0); });
    Object.keys(W.nodes).forEach(function (n) {
      var w = W.nodes[n], person = n === 'ask' || n === 'ok', tile = !person && n !== 'agent';
      var g = s.group(['n-' + n]), a = s.text('t-' + n, w[0], { parent: g, align: tile ? 'start' : 'middle', size: T ? .9 : person ? .8 : .95, weight: 600, fill: n === 'ask' ? 'var(--s-card,#fff)' : n === 'agent' ? '#fff' : n === 'ok' ? 'var(--s-you-text,#A93F10)' : 'var(--s-ink,#17191A)' });
      if (w[1]) s.text('k-' + n, w[1], { parent: g, align: tile ? 'start' : T && n === 'ok' ? 'start' : 'middle', size: T ? .8 : .8, dim: true });
      nodes[n] = g; g.style.pointerEvents = 'bounding-box'; s.button(g, w[0] + '. ' + w[2] + ' ' + w[3], function () { auto = false; trace(n); });
    });
    arrows(order.map(function (n) { return nodes[n]; }), function (i) { auto = false; trace(order[i - 1]); });
    function trace(n) {
      var on = {}, hops = [], wave = [n]; on[n] = 0;
      while (wave.length) { var nx = []; wave.forEach(function (b) { E.forEach(function (e) { if (e[1] === b) { hops.push([e.join('-'), on[b]]); if (on[e[0]] === undefined) { on[e[0]] = on[b] + 1; nx.push(e[0]); } } }); }); wave = nx; }
      s.clear(); Object.keys(lines).forEach(function (k) { lines[k].set(0, 0); });
      Object.keys(nodes).forEach(function (k) { nodes[k].style.opacity = on[k] === undefined ? .32 : 1; var el = s.q('n-' + k); if (k !== 'ok' && k !== 'ask' && k !== 'agent') { el.style.stroke = k === n ? 'var(--s-teal,#0D7377)' : 'var(--s-line,#B9C2BC)'; el.style.strokeWidth = k === n ? (T ? 3 : 5) : (T ? 1.5 : 2); } nodes[k].setAttribute('aria-pressed', k === n); });
      hops.forEach(function (h) { s.wait(h[1] * 420, function () { s.tween(420, function (f) { lines[h[0]].set(1 - f, 1); }, 'io'); }); });
      s.text('rec-1', W.nodes[n][2], { size: T ? .96 : 1.02, weight: 600 }); s.text('rec-2', W.nodes[n][3], { size: T ? .86 : .88, dim: true });
    }
    (function tour(i) { trace(['bank', 'book', 'report'][i]); if (i < 2) s.wait(2300, function () { if (auto) tour(i + 1); }); })(0);
  };

  /* How much a worker may do alone. */
  SCENES.authority = function (s, d) {
    var W = d.auth, T = s.T, rail = s.box('rail'), knob = s.q('knob'), lv = -1, tk = [], auto, fill = mk('rect', { x: rail.x, y: rail.y, width: 0, height: rail.h, rx: rail.h / 2, fill: 'var(--s-teal,#0D7377)' });
    s.q('rail').parentNode.insertBefore(fill, s.q('rail').nextSibling); fill.style.pointerEvents = 'none';
    each(6, function (i) { tk.push(s.tick('tk-' + i)); s.text('act-' + i, W.acts[i - 1][0], { size: T ? .95 : .92, weight: 600 }); });
    function level(n) {
      if (n === lv) return; lv = n;
      each(3, function (i) { s.text('lv-' + i, W.levels[i - 1][T ? 2 : 0], { align: 'middle', size: T ? .88 : 1.02, weight: 600 }).style.opacity = i === n + 1 ? 1 : .6; });
      each(6, function (i) { var own = W.acts[i - 1][1] <= n, r = s.q('row-' + i); if (own) tk[i - 1].on(); else tk[i - 1].off(); r.style.stroke = own ? 'var(--s-line,#B9C2BC)' : 'var(--s-you,#D1521B)'; s.text('res-' + i, own ? W.own : W.wait, { align: 'end', size: T ? .86 : .82, fill: own ? 'var(--s-dim,#565B5C)' : 'var(--s-you-text,#A93F10)' }); });
      s.text('foot', W.levels[n][1], { wrap: true, align: 'middle', size: T ? .92 : .98, dim: true, force: true });
      knob.setAttribute('aria-valuenow', n + 1); knob.setAttribute('aria-valuetext', W.levels[n][0]);
    }
    function put(f) { f = clamp(f, 0, 1); knob.setAttribute('cx', rail.x + rail.w * f); fill.setAttribute('width', rail.w * f); level(Math.round(f * 2)); return f; }
    var p = 0; function snap() { var a = p, b = lv / 2; s.tween(220, function (f) { p = put(a + (b - a) * f); }, 'out'); }
    s.slider(s.q('rail'), knob, { label: W.label, min: 1, max: 3, move: function (pt) { if (auto) auto.off = true; p = put((pt.x - rail.x) / rail.w); }, end: snap, step: function (k) { if (auto) auto.off = true; p = put((clamp(lv + k, 0, 2)) / 2); } });
    each(3, function (i) { var c = s.q('stop-' + i); c.style.cursor = 'pointer'; c.addEventListener('click', function () { s.touch(); if (auto) auto.off = true; var a = p; s.tween(360, function (f) { p = put(a + ((i - 1) / 2 - a) * f); }); }); });
    put(0); auto = s.wait(1300, function () { auto = s.tween(4200, function (f) { p = put(f); }, 'io'); });
  };

  /* People and agents in one sheet. */
  SCENES.together = function (s, d) {
    var W = d.doc, T = s.T, cells = {}, at1 = 0, auto = true, cur = {}, blank = 'var(--s-track,#DCE3DD)', mine = null, own = 0, V = W.edits.slice();
    s.text('doc', W.title, { size: T ? 1.05 : 1.2, weight: 600 }); s.text('vh', W.head, { size: T ? .96 : 1.02, weight: 600 });
    each(6, function (i) { s.text('row-' + i, W.rows[i - 1], { size: T ? .84 : .86 }); each(3, function (j) { var n = 'c-' + i + '-' + j, r = s.q(n); cells[n] = r; r.style.transition = 'fill .25s'; s.button(r, W.rows[i - 1] + ', ' + W.cols[j - 1] + '. Change it', function () { edit(n); }); r.setAttribute('tabindex', i === 1 && j === 1 ? '0' : '-1'); }); });
    each(4, function (k) { var tag = s.q('tag-' + k), g = s.group(['cur-' + k, 'tag-' + k]), b = s.box('cur-' + k); s.text('who-' + k, W.who[k - 1], { parent: g, align: 'middle', size: T ? .86 : .78, weight: 600, fill: 'var(--s-card,#fff)' }); s.root.appendChild(g); g.style.pointerEvents = 'none'; cur[W.who[k - 1]] = { g: g, x: b.x, y: b.y, dx: 0, dy: 0 }; });
    var vs = []; each(6, function (i) { var g = s.group(['ver-' + i]); if (T) s.text('vt-' + i, 'v' + i, { parent: g, align: 'middle', size: .95, weight: 600 }); else { s.text('vt-' + i, ' ', { parent: g }); s.text('vs-' + i, ' ', { parent: g }); } vs.push(g); g.style.opacity = .25; s.button(g, 'Version ' + i, function () { if (i > at1) return; auto = false; show(i); }); });
    arrows(vs, function (i) { if (i <= at1) { auto = false; show(i); } });
    function move(who, n, then) { var c = cur[who], b = s.box(cells[n]), x0 = c.dx, y0 = c.dy, x1 = b.x + b.w * (T ? .22 : .4) - c.x, y1 = b.y + b.h * .5 - c.y; s.tween(620, function (f) { c.dx = x0 + (x1 - x0) * f; c.dy = y0 + (y1 - y0) * f; c.g.setAttribute('transform', 'translate(' + c.dx + ' ' + c.dy + ')'); }, 'io', then); }
    function label(i, no) { var e = V[i - 1]; no = no || i; vs[i - 1].setAttribute('aria-label', 'Version ' + no + '. ' + e[0] + '. ' + e[2]); if (!T) { s.text('vt-' + i, 'v' + no + '\u2002' + e[0], { size: .9, weight: 600, force: true }); s.text('vs-' + i, e[2], { size: .76, dim: true, force: true }); } else s.text('vt-' + i, 'v' + no, { align: 'middle', size: .95, weight: 600, force: true }); }
    function show(n) { // the sheet as it stood at version n
      Object.keys(cells).forEach(function (k) { cells[k].style.fill = blank; }); for (var i = 0; i < n; i++) V[i][1].forEach(function (k) { cells['c-' + k].style.fill = hour(V[i][3]); });
      if (n === 6 && mine) { V[5][1].forEach(function (k) { cells['c-' + k].style.fill = hour(.75); }); mine.forEach(function (k) { cells[k].style.fill = hour(.9); }); }
      vs.forEach(function (g, i) { g.style.opacity = i < at1 ? 1 : .25; var r = s.q('ver-' + (i + 1)); r.style.stroke = i + 1 === n ? 'var(--s-teal,#0D7377)' : 'var(--s-line,#B9C2BC)'; r.style.strokeWidth = i + 1 === n ? (T ? 3 : 4) : (T ? 1.5 : 2); g.setAttribute('aria-pressed', i + 1 === n); });
      if (T && n) s.text('vsay', V[n - 1][0] + '. ' + V[n - 1][2], { wrap: true, size: .98, force: true });
    }
    function edit(n) { if (at1 < 6) return; auto = false; var b = s.box(cells[n]); mine = (mine || []).filter(function (k) { return k !== n; }).concat(n); V[5] = ['You', V[5][1], 'Just now. Everyone here sees it', .75]; label(6, 6 + ++own); show(6); s.ring(b.cx, b.cy, b.h * .6); }
    show(0);
    (function next(i) { if (i > 5) return; var e = V[i], first = 'c-' + e[1][0]; move(e[0].split(',')[0], first, function () { at1 = i + 1; label(i + 1); if (auto || i + 1 < 2) show(i + 1); else show(Math.min(at1, 99)); s.wait(560, function () { next(i + 1); }); }); })(0);
  };

  /* ── figures of real runs: d.data is /ix/data/agent-swarm.json, which the art is drawn from too ── */
  var DATA = { swarm: 1, crowd: 1, exam: 1, habits: 1, cutoffs: 1 };
  function names(stem, n) { var a = []; for (var i = 1; i <= n; i++) a.push(stem + i); return a; }
  /* Show only the part of these layers left of x. */
  function curtain(s, list) { var c = mk('clipPath', { id: 'cut-' + Math.random().toString(36).slice(2) }, s.svg), r = mk('rect', { x: 0, y: 0, width: 1000, height: 600 }, c), g = s.group(list); g.setAttribute('clip-path', 'url(#' + c.id + ')'); return function (x) { r.setAttribute('width', Math.max(0, x)); }; }

  /* Thirty agents and one agent on one clock. */
  SCENES.swarm = function (s, d) {
    var T = s.T, team = d.data.replay[0], one = d.data.replay[1], knob = s.q('knob'), rail = s.box('rail'), t = 0, auto, seenT = curtain(s, names('team-', team.calls.length)), seenO = curtain(s, names('one-', one.calls.length));
    function score(r) { var v = 0; r.curve.forEach(function (c) { if (c[0] <= t) v = c[1]; }); return Math.round(v); }
    function count(kind) { return team.calls.filter(function (c) { return c[3] === kind && c[2] <= t; }).length; }
    s.text('head-team', '30 agents, arranged like amux', { size: .95, weight: 600 }); s.text('head-one', 'One agent', { size: .95, weight: 600 }); s.text('key', 'Teal was kept, orange thrown away', { size: T ? .82 : .8, dim: true, align: 'end' });
    function set(v) {
      t = clamp(v, 0, one.end); var x = rail.x + rail.w * t / one.end, over = t >= team.end, m = Math.round(t / 60); seenT(x); seenO(x); knob.setAttribute('cx', x);
      s.text('team-score', score(team) + '%', { size: T ? 2.5 : 3.4, weight: 600, fill: 'var(--s-teal,#0D7377)' });
      s.text('team-sub', (over ? 'of hidden tests. Money gone at ' + Math.round(team.end / 60) + ' min' : 'of hidden tests passed'), { size: .95 });
      s.text('team-sub2', count(0) + ' tries kept, ' + count(1) + ' thrown away', { size: .95, dim: true });
      s.text('one-score', score(one) + '%', { size: T ? 1.5 : 1.6, weight: 600, align: 'end', fill: 'var(--s-teal,#0D7377)' });
      s.text('time', m + ' minutes', { align: 'middle', dim: true }); knob.setAttribute('aria-valuenow', m); knob.setAttribute('aria-valuetext', m + ' minutes: the thirty at ' + score(team) + '%, the one at ' + score(one) + '%');
    }
    function stop() { if (auto) auto.off = true; }
    s.slider(s.q('rail'), knob, { label: 'Time', min: 0, max: Math.round(one.end / 60), move: function (p) { stop(); set((p.x - rail.x) / rail.w * one.end); }, step: function (k) { stop(); set(t + k * 120); } });
    set(0); auto = s.tween(9000, function (f) { set(f * one.end); }, 'line');
  };

  /* One agent to 128 on the same job. */
  SCENES.crowd = function (s, d) {
    var T = s.T, pts = d.data.scale, at5 = 0, knob = s.q('knob'), stops = pts.map(function (p, i) { s.text('n-' + (i + 1), String(p.n), { align: 'middle', dim: true }); s.q('stop-' + (i + 1)).style.pointerEvents = 'none'; return s.box('stop-' + (i + 1)).cx; });
    var full = s.box('score-track').w, bars = { score: [s.bar('score-bar'), 100], minutes: [s.bar('minutes-bar'), 30], clashes: [s.bar('clashes-bar'), 75] }, was = { score: 0, minutes: 0, clashes: 0 }, job, autos;
    for (var k in bars) { bars[k][0].full = full; bars[k][0].set(0); }
    s.text('score-label', 'Hidden tests passed', { size: .9 }); s.text('minutes-label', 'Time', { size: .9 }); s.text('clashes-label', 'Changes that clashed', { size: .9 });
    function show(v) { for (var k in bars) bars[k][0].set(full * v[k] / bars[k][1]); s.text('score-value', Math.round(v.score) + '%', { weight: 600 }); s.text('minutes-value', Math.round(v.minutes) + ' min', { weight: 600 }); s.text('clashes-value', String(Math.round(v.clashes)), { weight: 600 }); }
    function set(i) {
      at5 = clamp(i, 0, 4); var p = pts[at5], a = was; was = p; if (job) job.off = true;
      for (var n = 1; n <= 128; n++) { var c = s.q('agent-' + n); c.style.fill = n <= p.n ? 'var(--s-teal,#0D7377)' : 'var(--s-card,#fff)'; c.style.stroke = n <= p.n ? 'none' : 'var(--s-line,#B9C2BC)'; }
      s.text('agents', p.n + (p.n > 1 ? ' agents' : ' agent'), { size: T ? 1.4 : 1.7, weight: 600 });
      s.text('note', p.n === 128 ? 'The money ran out on clashes. One run.' : p.n === 1 ? 'Same plan, same budget each time.' : 'Average of three runs.', { size: .88, dim: true, wrap: !T });
      job = s.tween(520, function (f) { show({ score: a.score + (p.score - a.score) * f, minutes: a.minutes + (p.minutes - a.minutes) * f, clashes: a.clashes + (p.clashes - a.clashes) * f }); }, 'out');
      knob.setAttribute('aria-valuenow', p.n); knob.setAttribute('aria-valuetext', p.n + ' agents: ' + p.score + '% in ' + p.minutes + ' minutes, ' + p.clashes + ' clashes');
    }
    function snap() { var a = +knob.getAttribute('cx'), b = stops[at5]; s.tween(220, function (f) { knob.setAttribute('cx', a + (b - a) * f); }, 'out'); }
    function stop() { autos.forEach(function (j) { j.off = true; }); }
    s.slider(s.q('rail'), knob, { label: 'Number of agents', min: 1, max: 128, end: snap, step: function (k) { stop(); set(at5 + k); snap(); }, move: function (p) { stop(); var x = clamp(p.x, stops[0], stops[4]), i = Math.round((x - stops[0]) / (stops[4] - stops[0]) * 4); knob.setAttribute('cx', x); if (i !== at5) set(i); } });
    knob.setAttribute('cx', stops[0]); set(0); autos = [1, 2, 3, 4].map(function (i) { return s.wait(900 + i * 1100, function () { set(i); snap(); }); });
  };

  /* The tests the agent saw, and under the sheet the ones it did not. */
  SCENES.exam = function (s, d) {
    var T = s.T, arm = 'one', sheet = s.q('sheet'), pull = s.q('pull'), b = s.box('sheet'), pb = s.box('pull'), at = b.x + b.w, auto, hid = names('hid-', 65).map(function (n) { var e = s.q(n); return { e: e, x: s.box(e).cx }; }), pad = T ? 5 : 7;
    var flip = mk('rect', { x: b.x, y: b.y, width: b.w, height: b.h, rx: T ? 8 : 12, fill: '#0B3B42' }); sheet.parentNode.replaceChild(flip, sheet); s.parts.sheet = flip; pull.style.fill = '#fff'; pull.style.stroke = '#8A948E';
    var one = s.pill('pick-one', T ? 'One agent' : 'One agent, no plan', 'Show one agent with no plan', function () { pick('one'); }), two = s.pill('pick-two', T ? 'A plan first' : 'A plan first, small parts', 'Show a plan first and small parts', function () { pick('planned'); });
    s.text('seen', T ? 'Tests it could see: 100% passed' : 'It could see these', { weight: 600 }); s.text('seen-sub', T ? '35 of every 100 tests' : '100% passed', { dim: true, size: .9 });
    function set(x) {
      at = clamp(x, b.x, b.x + b.w); flip.setAttribute('width', Math.max(0, at - b.x)); flip.style.opacity = at - b.x < 2 ? 0 : 1; pull.setAttribute('transform', 'translate(' + (at - pb.x - pb.w / 2 - (at > b.x + pad ? pad : T ? 3 : pb.w / 2 + 3)) + ' 0)');
      var open = at <= b.x + b.w * .04, v = d.data.exam[arm].hidden; s.text('hidden', open ? (T ? 'Hidden tests: ' : 'It never saw these: ') + v + '% passed' : T ? 'Hidden tests: pull the sheet' : 'It never saw these', { weight: 600 });
      if (!T) { s.text('hidden-sub', open ? (arm === 'one' ? 'It fixed what it was shown' : 'About the same money') : 'Pull the sheet to the left', { dim: true, size: .9 }); s.text('verdict', 'Each square is 1 in 100 of the tests. Teal passed, orange failed.', { dim: true, size: .84 }); }
      pull.setAttribute('aria-valuenow', Math.round(100 * (1 - (at - b.x) / b.w)));
    }
    function pick(a) { if (auto) auto.off = true; arm = a; var n = Math.round(65 * d.data.exam[a].hidden / 100); hid.forEach(function (h, i) { h.e.style.fill = i < n ? 'var(--s-teal,#0D7377)' : '#F0A779'; }); [[one, 'one'], [two, 'planned']].forEach(function (p) { var on = p[1] === a; p[0].el.setAttribute('aria-pressed', on); p[0].el.querySelector('rect,path').style.stroke = on ? 'var(--s-teal,#0D7377)' : ''; p[0].el.querySelector('rect,path').style.strokeWidth = on ? (T ? 2.5 : 4) : ''; }); cover(300, 700); }
    function cover(hold, ms) { set(b.x + b.w); auto = s.wait(hold, function () { auto = s.tween(ms, function (f) { set(b.x + b.w * (1 - f)); }, 'io'); }); }
    s.slider(pull, pull, { label: 'Pull the sheet off the hidden tests', min: 0, max: 100, move: function (p) { if (auto) auto.off = true; set(p.x); }, step: function (k) { if (auto) auto.off = true; set(at - k * b.w * .1); } });
    pick('one'); auto.off = true; cover(1100, 1900);
  };

  /* Every run of every habit, against runs with none. */
  SCENES.habits = function (s, d) {
    var T = s.T, h = d.data.habits, rows = [], autos = [], b0 = s.q('base').getBBox().x; s.q('band').style.pointerEvents = 'none'; s.q('band').style.opacity = .6;
    function pct(v) { return (v > 0 ? '+' : '\u2212') + Math.abs(v).toFixed(1); }
    function show(i) { rows.forEach(function (r, j) { var on = i === j; r.row.setAttribute('opacity', on ? 1 : .01); r.bits.forEach(function (e) { e.style.opacity = on || i < 0 ? 1 : .45; }); }); if (i < 0) return; var x = h.list[i], gain = x.mean - h.base.mean;
      s.text('say', x.name + ': ' + pct(gain) + ' points, runs from ' + Math.round(x.runs[0]) + ' to ' + Math.round(x.runs[4]), { weight: 600, size: T ? .98 : 1.1, wrap: T }); }
    h.list.forEach(function (x, i) {
      var k = i + 1, name = s.text('name-' + k, x.name, { size: T ? .84 : .9 }), mean = s.q('mean-' + k), dots = x.runs.map(function (_, j) { return s.q('dot-' + k + '-' + (j + 1)); }), row = s.q('row-' + k), g = mk('g', {});
      row.parentNode.insertBefore(g, row); [row].concat(dots, [mean, name]).forEach(function (e) { g.appendChild(e); }); rows.push({ row: row, bits: [name, mean].concat(dots) });
      s.button(g, x.name + ', ' + pct(x.mean - h.base.mean) + ' points on average', function () { autos.forEach(function (j) { j.off = true; }); show(i); });
      var at = dots.map(function (e) { return s.box(e).cx; }); mean.style.opacity = 0; dots.forEach(function (e, j) { e.setAttribute('transform', 'translate(' + (b0 - at[j]) + ' 0)'); });
      s.wait(250 + i * 90, function () { s.tween(700, function (f) { dots.forEach(function (e, j) { e.setAttribute('transform', 'translate(' + (b0 - at[j]) * (1 - f) + ' 0)'); }); }, 'out', function () { mean.style.opacity = 1; }); });
    });
    ['0', '20', '40', '60', '80%'].forEach(function (v, i) { s.text('x-' + (i + 1), v, { align: 'middle', dim: true, size: .8 }); });
    s.text('say', T ? 'The pale band is runs with no habit at all' : 'The pale band is where runs with no habit at all landed', { weight: 600, size: T ? .98 : 1.1, wrap: T });
    autos = [[3600, 3], [6200, 8]].map(function (a) { return s.wait(a[0], function () { show(a[1]); }); });
  };

  /* Ten runs; tap one to read it. */
  SCENES.cutoffs = function (s, d) {
    var T = s.T, runs = d.data.ruby.runs, autos = [], foot = 0; s.q('line').style.pointerEvents = 'none';
    function show(i) { runs.forEach(function (_, j) { s.q('hit-' + (j + 1)).setAttribute('opacity', i === j ? .75 : .01); }); var r = runs[i]; s.text('say', (r.cut ? r.cut + ' agents ran out of time: ' : 'Every agent finished: ') + Math.round(r.score) + '% of hidden tests', { weight: 600, size: T ? 1.02 : 1.2, wrap: T }); }
    runs.forEach(function (r, i) {
      var k = i + 1, c = s.q('col-' + k), b = s.box(c), hit = s.q('hit-' + k), g = mk('g', {}), v = s.text('v-' + k, String(Math.round(r.score)), { align: 'middle', weight: 600, size: .92 }), bar = mk('rect', { x: b.x, y: b.y, width: b.w, height: b.h, rx: Math.min(T ? 6 : 10, b.h / 2), fill: c.getAttribute('fill') }); if (c.hasAttribute('style')) bar.setAttribute('style', c.getAttribute('style'));
      foot = b.y + b.h; hit.parentNode.insertBefore(g, hit); var cuts = []; for (var j = 1; j <= r.cut; j++) cuts.push(s.q('cut-' + k + '-' + j)); c.remove(); [hit, bar].concat(cuts, [v]).forEach(function (e) { g.appendChild(e); });
      s.button(g, 'Run ' + k + ': ' + Math.round(r.score) + '%, ' + r.cut + ' agents ran out of time', function () { autos.forEach(function (j) { j.off = true; }); show(i); });
      v.style.opacity = 0; bar.setAttribute('height', 0); cuts.forEach(function (e) { e.style.opacity = 0; });
      cuts.forEach(function (e, j) { s.wait(300 + i * 110 + j * 70, function () { e.style.opacity = 1; }); });
      s.wait(900 + i * 110, function () { var y = b.y + b.h; s.tween(800, function (f) { bar.setAttribute('y', y - b.h * f); bar.setAttribute('height', b.h * f); }, 'out', function () { v.style.opacity = 1; }); });
    });
    s.q('line').parentNode.appendChild(s.q('line')); s.text('line', 'One agent, average: ' + Math.round(d.data.ruby.one) + '%', { size: .86, dim: true, align: 'end' }); s.text('foot', T ? 'Each ring: an agent that ran out of time' : 'Each orange ring is an agent that ran out of time', { size: .84, dim: true });
    s.text('say', T ? 'Ten runs of the same setup' : 'Ten runs of the same setup on Ruby', { weight: 600, size: T ? 1.02 : 1.2, wrap: T });
    autos = [[3800, 0], [6000, 8]].map(function (a) { return s.wait(a[0], function () { show(a[1]); }); });
  };

  /* ── mount ── */
  var CACHE = {};
  function art(name) { return CACHE[name] || (CACHE[name] = fetch('/ix/art/' + name + '.svg' + V).then(function (r) { if (!r.ok) throw new Error('art ' + name + ' ' + r.status); return r.text(); })); }
  function data(kind) { return !DATA[kind] ? Promise.resolve(null) : CACHE.data || (CACHE.data = fetch('/ix/data/agent-swarm.json' + V).then(function (r) { if (!r.ok) throw new Error('data ' + r.status); return r.json(); })); }
  function mount(fig) {
    var kind = fig.dataset.scene, box = fig.querySelector('.vx-stage'), run = SCENES[kind], topics = window.IX_TOPICS || {}, stage = null, layout = '', seen = false, vis = false;
    if (!box || !run) return;
    var base = topics['default'] || {}, own = topics[fig.dataset.topic] || {}, d = {}; for (var k in base) d[k] = base[k]; for (k in own) d[k] = own[k];
    function isTall() { return box.clientHeight > box.clientWidth * .8; } // the stylesheet decides the shape
    function build() {
      var tall = isTall(), want = layout = tall ? 'tall' : 'wide';
      Promise.all([art(kind + '-' + layout), data(kind)]).then(function (got) {
        if (want !== layout) { if (window.console) console.info('[scenes]', kind, 'late drawing dropped', want); return; } // the phone was turned while this one loaded
        var txt = got[0]; d.data = got[1];
        var doc = new DOMParser().parseFromString(txt, 'image/svg+xml').documentElement; if (stage) { stage.dead = true; stage.clear(); }
        var svg = document.importNode(doc, true); svg.removeAttribute('width'); svg.removeAttribute('height'); svg.setAttribute('role', 'group'); svg.setAttribute('aria-label', fig.dataset.label || 'Interactive figure');
        var old = box.firstElementChild; box.insertBefore(svg, old); while (svg.nextSibling) svg.nextSibling.remove();
        stage = new Stage(fig, svg, tall); run(stage, d); fig.classList.add('live'); if (vis) stage.play();
      }).catch(function (e) { if (window.console) console.warn('[scenes]', kind, e); }); // the still stays in place
    }
    var cap = fig.querySelector('figcaption'); if (cap) { var r = document.createElement('button'); r.type = 'button'; r.className = 'vx-replay'; r.textContent = 'Replay'; r.onclick = build; cap.appendChild(r); }
    if (!('IntersectionObserver' in window)) { vis = true; seen = true; build(); return; }
    new IntersectionObserver(function (es) { es.forEach(function (e) { vis = e.isIntersecting; if (vis && !seen) { seen = true; (document.fonts && document.fonts.ready ? document.fonts.ready : Promise.resolve()).then(build); } else if (stage) { if (vis) stage.play(); else stage.pause(); } }); }, { threshold: .12 }).observe(box);
    if (window.ResizeObserver) new ResizeObserver(function () { if (stage && (isTall() ? 'tall' : 'wide') !== layout) build(); }).observe(box);
  }
  function init() { [].forEach.call(document.querySelectorAll('figure.vx[data-scene]'), function (f) { if (!f.dataset.ready) { f.dataset.ready = '1'; mount(f); } }); }
  window.IXScenes = { init: init, kinds: Object.keys(SCENES) };
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', init); else init();
})();
