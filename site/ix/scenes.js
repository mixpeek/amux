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
      lanes.push(lane.map(function (k) { var b = s.bar(k); b.kind = k === 'ask' || k === 'wait' ? k : ''; if (k === 'ask') askBar = b; s.tag(b, k === 'ask' ? d.asks[0].q : k === 'wait' ? 'Usage limit' : at(d.jobs, n++), k === 'ask' ? 'var(--s-you-text,#A93F10)' : k === 'wait' ? 'var(--s-dim,#565B5C)' : ''); b.label.el.style.pointerEvents = 'none'; return b; }).sort(function (a, b) { return a.x - b.x; }));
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

  /* ── mount ── */
  var CACHE = {};
  function art(name) { return CACHE[name] || (CACHE[name] = fetch('/ix/art/' + name + '.svg' + V).then(function (r) { if (!r.ok) throw new Error('art ' + name + ' ' + r.status); return r.text(); })); }
  function mount(fig) {
    var kind = fig.dataset.scene, box = fig.querySelector('.vx-stage'), run = SCENES[kind], topics = window.IX_TOPICS || {}, stage = null, layout = '', seen = false, vis = false;
    if (!box || !run) return;
    var base = topics['default'] || {}, own = topics[fig.dataset.topic] || {}, d = {}; for (var k in base) d[k] = base[k]; for (k in own) d[k] = own[k];
    function isTall() { return box.clientHeight > box.clientWidth * .8; } // the stylesheet decides the shape
    function build() {
      var tall = isTall(); layout = tall ? 'tall' : 'wide';
      art(kind + '-' + layout).then(function (txt) {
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
