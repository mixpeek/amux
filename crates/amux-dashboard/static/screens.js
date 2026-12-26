// Screens: see and use a computer from here (docs/design/screens.md).
//
// Loaded by app.js the first time the tab opens. `window.AmuxScreens` mounts
// the list of computers into #screens-view; opening one lays a live session
// over it. The picture itself is screens-engine.js, in a worker.
//
// What each app does best, and where it is here:
//   Apple Screen Sharing  the pointer is drawn on this side, so it never lags;
//                         the clipboard is shared; displays are picked by name
//   Screens (iOS)         trackpad and touch modes, one-finger pointer, two
//                         fingers to scroll, pinch to zoom, a row of the keys a
//                         phone does not have
//   Chrome Remote Desktop nothing to set up on this side, it comes back by
//                         itself, and a Linux server gets its own desktop
(function () {
  'use strict';
  const API = (typeof window.API === 'string') ? window.API : '';
  const esc = (s) => String(s == null ? '' : s).replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
  const clamp = (v, lo, hi) => Math.max(lo, Math.min(hi, v));
  const MAC_HERE = /Mac|iPhone|iPad|iPod/.test(navigator.platform || navigator.userAgent);
  const TOUCH = () => window.matchMedia && matchMedia('(pointer: coarse)').matches;
  const store = {
    get(k, d) { try { const v = localStorage.getItem('amux_screens_' + k); return v == null ? d : JSON.parse(v); } catch (e) { return d; } },
    set(k, v) { try { localStorage.setItem('amux_screens_' + k, JSON.stringify(v)); } catch (e) { console.debug('[screens] not kept', k, e && e.message); } },
  };
  // The dashboard's own icons; it has no mouse pointer.
  const icon = (n) => (n === 'pointer' ? '<svg class="ic" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4 4l7 17 2.5-7.5L21 11z"/></svg>' : window._icon(n));

  let root = null, listTimer = 0, hosts = null, listError = '', server = {}, live = null, wantHost = '', onPlace = () => {};
  const bridge = (name) => window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers[name];
  const nativeSay = (op) => { const b = bridge('amuxScreens'); if (b) try { b.postMessage({ op }); } catch (e) { console.debug('[screens] bridge', e && e.message); } };

  // ── The list ────────────────────────────────────────────────────────────
  async function load() {
    try {
      const r = await fetch(API + '/api/screens');
      const d = await r.json().catch(() => ({}));
      if (!r.ok) throw new Error(d.error || 'The server answered ' + r.status);
      hosts = d.hosts || []; server = d; listError = '';
    } catch (e) { listError = (e && e.message) || 'The server did not answer'; }
    draw();
    if (wantHost && hosts) {
      const h = hosts.find((x) => x.id === wantHost); wantHost = '';
      if (h && h.ready) open(h.id);
    }
  }
  function status(h) {
    if (!h.ready) return h.why || (!h.enabled ? 'Turned off on this Mac' : 'Needs permission on this Mac');
    if (h.kind === 'desktop') return 'Always on, no monitor needed';
    if (h.locked) return 'Locked. Open it to sign in';
    return h.viewers ? 'In use from another device' : 'Ready';
  }
  function draw() {
    if (!root || live) return;
    const list = root.querySelector('.scr-list');
    let html;
    if (!hosts && !listError) html = '<div class="scr-empty">' + (typeof window._amuxLoader === 'function' ? window._amuxLoader() : '') + '</div>';
    else if (listError && !hosts) html = '<div class="scr-empty"><b>Screens could not load</b><p>' + esc(listError) + '</p><button type="button" class="btn" data-act="reload">Try again</button></div>';
    else html = shareRow() + (hosts.length ? '<div class="scr-grid">' + hosts.map(card).join('') + '</div>' : empty());
    if (list._html !== html) { list._html = html; list.innerHTML = html; }
  }
  function card(h) {
    const shot = store.get('shot_' + h.id, '');
    return '<button type="button" class="scr-card" data-act="open" data-id="' + esc(h.id) + '"' + (h.ready ? '' : ' aria-disabled="true"') + '>'
      + '<span class="scr-thumb">' + (shot && /^data:image\/jpeg;base64,[A-Za-z0-9+/=]+$/.test(shot) ? '<img alt="" src="' + shot + '">' : icon('monitor')) + '</span>'
      + '<span class="scr-name">' + esc(h.name || 'Computer') + '</span>'
      + '<span class="scr-state" data-ready="' + (h.ready ? 1 : 0) + '">' + esc(status(h)) + '</span></button>';
  }
  function empty() {
    const mac = server.server_os === 'macos';
    return '<div class="scr-empty">' + icon('monitor') + '<b>No computers yet</b><p>'
      + (mac || !server.server_os ? 'Open the amux app on the Mac you want to use, go to Settings, This Mac, and turn on Share this Mac.' : 'This server has nothing it can show yet.') + '</p></div>';
  }
  /** What the Mac app last said about itself (app.js _macSettingsState). */
  const macState = () => (typeof _macSettings !== 'undefined' ? _macSettings : null);
  /** Inside the Mac app, this Mac is shared or not from right here. */
  function shareRow() {
    const m = macState(), s = m && m.toggles;
    if (!bridge('amuxSettings') || !s || s.screens === undefined) return '';
    return '<label class="scr-share"><span><b>Share this Mac</b><small>' + esc(m.screensNow || '') + '</small></span>'
      + '<input type="checkbox" role="switch" data-act="share"' + (s.screens ? ' checked' : '') + '></label>';
  }
  function onListClick(e) {
    const b = e.target.closest('[data-act]'); if (!b) return;
    if (b.dataset.act === 'reload') { load(); return; }
    if (b.dataset.act === 'share') { window._macSettingsSend && window._macSettingsSend('toggle', 'screens', b.checked); setTimeout(load, 1200); return; }
    if (b.dataset.act !== 'open') return;
    const h = hosts.find((x) => x.id === b.dataset.id);
    if (h && h.ready) open(h.id); else if (h && window.showToast) window.showToast(status(h));
  }

  // ── A session ───────────────────────────────────────────────────────────
  const QUALITY = {
    auto: { label: 'Automatic', cap: 30000, start: 6000, fps: 60 },
    sharp: { label: 'Sharpest', cap: 60000, start: 25000, fps: 60 },
    light: { label: 'Save data', cap: 2500, start: 1500, fps: 30 },
  };
  // [label, keys pressed together]
  const SEND = {
    mac: [['Mission Control', 'Control ArrowUp'], ['App switcher', 'Meta Tab'], ['Spotlight', 'Meta Space'], ['Close window', 'Meta w'], ['Quit app', 'Meta q'], ['Screenshot', 'Meta Shift 5'], ['Lock screen', 'Control Meta q'], ['Force quit', 'Meta Alt Escape']],
    linux: [['Switch window', 'Alt Tab'], ['Terminal', 'Control Alt t'], ['Close window', 'Alt F4'], ['Menu', 'Meta'], ['Ctrl+Alt+Del', 'Control Alt Delete']],
  };
  const CODES = { ArrowUp: 'ArrowUp', ArrowDown: 'ArrowDown', ArrowLeft: 'ArrowLeft', ArrowRight: 'ArrowRight', Tab: 'Tab', Space: 'Space', Escape: 'Escape', Delete: 'Delete', Backspace: 'Backspace', Enter: 'Enter', Home: 'Home', End: 'End', PageUp: 'PageUp', PageDown: 'PageDown', Meta: 'MetaLeft', Control: 'ControlLeft', Alt: 'AltLeft', Shift: 'ShiftLeft' };
  const codeOf = (k) => CODES[k] || (/^F\d+$/.test(k) ? k : /^[a-z]$/i.test(k) ? 'Key' + k.toUpperCase() : /^\d$/.test(k) ? 'Digit' + k : '');
  const MODS = ['Meta', 'Control', 'Alt', 'Shift'];

  function open(id) {
    if (live) live.end();
    const h = (hosts || []).find((x) => x.id === id) || { id, name: 'Computer', os: '' };
    live = new Session(h);
    onPlace();
  }

  class Session {
    constructor(host) {
      this.host = host; this.os = host.os === 'linux' ? 'linux' : 'mac';
      this.w = 0; this.h = 0; this.z = 1; this.tx = 0; this.ty = 0;
      this.x = .5; this.y = .5;
      this.mode = store.get('mode', 'trackpad');
      this.quality = store.get('quality', 'auto');
      this.viewOnly = false; this.sticky = new Set(); this.held = new Map(); this.buttons = 0;
      this.displays = []; this.display = ''; this.cursors = new Map();
      this.off = [];
      this.build();
      this.start();
    }
    on(el, type, fn, opts) { el.addEventListener(type, fn, opts); this.off.push(() => el.removeEventListener(type, fn, opts)); }

    build() {
      const el = this.el = document.createElement('div');
      el.className = 'scr-live'; el.dataset.status = 'connecting'; el.dataset.host = this.host.id;
      const b = (act, ic, label, extra) => '<button type="button" class="scr-btn" data-act="' + act + '" aria-label="' + label + '" title="' + label + '"' + (extra || '') + '>' + icon(ic) + '</button>';
      el.innerHTML = '<div class="scr-stage" tabindex="0" aria-label="' + esc(this.host.name) + '"><div class="scr-pic"><canvas></canvas></div><img class="scr-cursor" alt="" hidden></div>'
        + '<div class="scr-wait" role="status"><div class="scr-wait-in">' + (typeof window._amuxLoader === 'function' ? window._amuxLoader('lg') : '') + '<b class="scr-wait-t"></b><p class="scr-wait-p"></p><div class="scr-wait-b"><button type="button" class="btn primary" data-act="retry">Try again</button><button type="button" class="btn" data-act="close">Back</button></div></div></div>'
        + '<div class="scr-pill" role="status"></div>'
        + '<div class="scr-bar" role="toolbar" aria-label="Screen controls">' + b('close', 'x', 'Close') + '<span class="scr-title"></span>'
        + b('displays', 'monitor', 'Displays', ' hidden') + b('keyboard', 'keyboard', 'Keyboard') + b('mode', 'pointer', 'Pointer') + b('fit', 'minimize-2', 'Whole screen', ' hidden') + b('full', 'maximize', 'Full screen') + b('more', 'ellipsis', 'More') + '</div>'
        + '<button type="button" class="scr-grip" data-act="grip" aria-label="Show controls"><i></i></button>'
        + '<div class="scr-keys" role="toolbar" aria-label="Keys" hidden></div>'
        + '<div class="scr-sheet" hidden></div>'
        + '<textarea class="scr-type" autocapitalize="off" autocorrect="off" autocomplete="off" spellcheck="false" aria-label="Type on the remote computer" tabindex="-1"></textarea>';
      this.stage = el.querySelector('.scr-stage'); this.pic = el.querySelector('.scr-pic'); this.canvas = el.querySelector('canvas');
      this.cursor = el.querySelector('.scr-cursor'); this.type = el.querySelector('.scr-type'); this.keys = el.querySelector('.scr-keys');
      this.sheet = el.querySelector('.scr-sheet'); this.pill = el.querySelector('.scr-pill');
      el.querySelector('.scr-title').textContent = this.host.name;
      const shot = store.get('shot_' + this.host.id, '');
      if (/^data:image\/jpeg;base64,[A-Za-z0-9+/=]+$/.test(shot)) { el.style.setProperty('--scr-last', 'url("' + shot + '")'); }
      root.appendChild(el);
      document.body.classList.add('scr-on');
      if (TOUCH() || innerWidth <= 600) this.fill(true);
      this.modeShow(); this.keysDraw();
      this.on(el, 'click', (e) => this.click(e));
      // A press on a control must not take the focus: the phone's keyboard would close.
      this.on(el, 'mousedown', (e) => { if (e.target.closest('.scr-keys, .scr-bar, .scr-sheet')) e.preventDefault(); });
      this.bindMouse(); this.bindTouch(); this.bindKeys();
      this.on(window, 'resize', () => this.layout());
      if (window.visualViewport) { this.on(visualViewport, 'resize', () => this.layout()); this.on(visualViewport, 'scroll', () => this.layout()); }
      this.sizer = new ResizeObserver(() => this.layout()); this.sizer.observe(this.stage);
      this.on(document, 'visibilitychange', () => {
        if (document.hidden) { this.releaseAll(); this.engine({ t: 'pause' }); }
        else { this.engine({ t: 'resume' }); this.awake(); }
      });
      this.on(window, 'blur', () => this.releaseAll());
      this.on(document, 'fullscreenchange', () => { this.keyLock(); this.layout(); });
      this.awake(); this.wake();
    }

    start() {
      const post = (m) => this.heard(m);
      const src = '/screens-engine.js?v=' + (window.APP_VER || (typeof APP_VER !== 'undefined' ? APP_VER : ''));
      const q = QUALITY[this.quality] || QUALITY.auto;
      const url = (location.protocol === 'https:' ? 'wss://' : 'ws://') + location.host + (window._authUrl || ((u) => u))(API + '/api/screens/view?host=' + encodeURIComponent(this.host.id));
      // Begin at the rate this computer and this device last settled on, not a guess.
      const known = store.get('rate_' + this.host.id, 0), start = known > 0 ? clamp(known, 800, q.cap) : q.start;
      const go = () => {
        this.askView(true);
        this.engine({ t: 'open', url, options: { cap: q.cap, start, fps: q.fps, viewOnly: this.viewOnly, bench: !!window._screensBench } });
      };
      if (window.OffscreenCanvas && this.canvas.transferControlToOffscreen && !window._screensOnPage) {
        const w = this.worker = new Worker(src);
        w.onmessage = (e) => post(e.data);
        w.onerror = (e) => { console.warn('[screens] worker', e.message); this.heard({ t: 'status', status: 'ended', error: 'The viewer could not start in this browser.' }); };
        const c = this.canvas.transferControlToOffscreen();
        w.postMessage({ t: 'canvas', canvas: c }, [c]);
        this.engine = (m) => w.postMessage(m);
        go();
        return;
      }
      this.engine = () => {};
      const begin = () => { if (this.ended) return; const e = window.AmuxScreensEngine.createEngine(this.canvas, post); this.engine = (m) => e.take(m); go(); };
      if (window.AmuxScreensEngine) { begin(); return; }
      const s = document.createElement('script');
      s.src = src; s.onload = begin; s.onerror = () => this.heard({ t: 'status', status: 'ended', error: 'The viewer did not load.' });
      document.head.appendChild(s);
    }
    send(m) { this.engine({ t: 'send', m }); }

    end() {
      if (this.ended) return;
      this.ended = true;
      this.releaseAll(); this.engine({ t: 'close' });
      if (this.rate) store.set('rate_' + this.host.id, this.rate);
      if (this.worker) { const w = this.worker; setTimeout(() => w.terminate(), 200); }
      this.off.forEach((f) => f()); this.sizer.disconnect();
      clearTimeout(this.barTimer); clearTimeout(this.viewTimer); cancelAnimationFrame(this.coast || 0);
      if (this.lock) this.lock.release().catch(() => {});
      if (document.fullscreenElement === this.el) document.exitFullscreen().catch(() => {});
      nativeSay('leave');
      document.body.classList.remove('scr-on', 'scr-filled');
      this.el.remove();
      if (live === this) live = null;
    }

    // ── What the engine and the host say ──
    heard(m) {
      if (this.ended) return;
      if (m.t === 'status') this.status(m);
      else if (m.t === 'trouble') this.why = m.error;
      else if (m.t === 'size') { this.w = m.w; this.h = m.h; this.layout(); }
      else if (m.t === 'stats') { this.stats = m; if (this.showStats) this.statsShow(); this.el.dataset.fps = m.fps; if (m.fps > 10) this.rate = m.kbps; }
      else if (m.t === 'snapshot') { if (this.onShot) this.onShot(m.blob); }
      else if (m.t === 'host') this.host_(m.m);
    }
    status(m) {
      this.el.dataset.status = m.status;
      const t = this.el.querySelector('.scr-wait-t'), p = this.el.querySelector('.scr-wait-p');
      if (m.status === 'live') { this.why = ''; this.seen = true; this.say(''); clearTimeout(this.shotTimer); this.shotTimer = setTimeout(() => this.keepShot(), 1500); return; }
      if (m.status === 'ended') { t.textContent = m.code === 'stopped_by_owner' ? 'Stopped on that computer' : 'Could not open ' + this.host.name; p.textContent = m.error || ''; this.typing(false); return; }
      if (this.seen) { this.say('Reconnecting…'); return; }
      t.textContent = 'Connecting to ' + this.host.name;
      p.textContent = m.tries > 1 ? (this.why || '') : '';
    }
    say(text, ms) {
      clearTimeout(this.pillTimer);
      this.pill.textContent = text; this.pill.classList.toggle('on', !!text);
      if (text && ms) this.pillTimer = setTimeout(() => this.pill.classList.remove('on'), ms);
    }
    host_(m) {
      if (m.t === 'displays') {
        this.displays = m.displays || []; this.display = m.current;
        this.el.querySelector('[data-act=displays]').hidden = this.displays.length < 2;
      } else if (m.t === 'cursor') this.cursorSet(m);
      else if (m.t === 'pos') { this.x = m.x; this.y = m.y; this.cursorPlace(); }
      else if (m.t === 'clip') this.clipHere(m.text);
      else if (m.t === 'note') this.say(m.note, 4000);
      else if (m.t === 'state') {
        if (m.locked && !this.locked) this.say('Locked. Type the password to sign in', 5000);
        else if (m.control === false && !this.told) { this.told = true; this.say(m.why || 'You can watch, but not control, this computer', 6000); }
        this.locked = m.locked;
      }
    }
    keepShot() {
      this.onShot = (blob) => {
        if (!blob) return;
        const r = new FileReader(); r.onload = () => store.set('shot_' + this.host.id, r.result); r.readAsDataURL(blob);
      };
      this.engine({ t: 'snapshot' });
    }

    // ── Geometry: the picture inside the stage ──
    layout() {
      if (this.ended) return;
      // The on-screen keyboard shrinks what can be seen without resizing the page.
      const vv = window.visualViewport;
      if (this.filled && vv && vv.scale <= 1.01) {
        const hidden = Math.max(0, innerHeight - vv.height - vv.offsetTop);
        this.el.style.setProperty('--scr-kb', Math.round(hidden) + 'px');
        this.el.classList.toggle('scr-kb', hidden > 80);
      }
      const r = this.stage.getBoundingClientRect(), W = r.width, H = r.height;
      if (!W || !H) return;
      this.box = r;
      if (this.w) {
        this.k = Math.min(W / this.w, H / this.h);
        this.cw = this.w * this.k; this.ch = this.h * this.k;
        this.pic.style.width = this.cw + 'px'; this.pic.style.height = this.ch + 'px';
      }
      this.place(); this.askView();
    }
    place() {
      if (!this.w || !this.box) return;
      const W = this.box.width, H = this.box.height, w = this.cw * this.z, h = this.ch * this.z;
      this.tx = w <= W ? (W - w) / 2 : clamp(this.tx, W - w, 0);
      this.ty = h <= H ? (H - h) / 2 : clamp(this.ty, H - h, 0);
      this.pic.style.transform = 'translate3d(' + this.tx + 'px,' + this.ty + 'px,0) scale(' + this.z + ')';
      this.el.querySelector('[data-act=fit]').hidden = this.z <= 1.01;
      this.cursorPlace();
    }
    zoom(to, cx, cy) {
      const z = clamp(to, 1, 8), f = z / this.z;
      this.tx = cx - (cx - this.tx) * f; this.ty = cy - (cy - this.ty) * f; this.z = z;
      this.place(); this.askView();
    }
    /** Pictures are asked for at the size they are shown, in steps, so a pinch
     *  sharpens once it settles instead of restarting the encoder all the way. */
    askView(now) {
      clearTimeout(this.viewTimer);
      const go = () => {
        const r = this.stage.getBoundingClientRect(), dpr = Math.min(window.devicePixelRatio || 1, 3);
        const step = this.z > 2.6 ? 3 : this.z > 1.6 ? 2 : this.z > 1.15 ? 1.5 : 1;
        const w = Math.round(Math.min(3840, r.width * dpr * step)), h = Math.round(Math.min(3840, r.height * dpr * step));
        if (!w || !h || (this.asked && Math.abs(this.asked[0] - w) < 40 && Math.abs(this.asked[1] - h) < 40)) return;
        // The keyboard sliding up only covers the picture.
        if (this.asked && this.el.classList.contains('scr-kb') && this.asked[0] === w) return;
        this.asked = [w, h];
        this.engine({ t: 'view', view: { w, h } });
      };
      if (now) go(); else this.viewTimer = setTimeout(go, 280);
    }
    /** Keeps the pointer in sight when zoomed in. */
    follow() {
      if (this.z <= 1.01 || !this.box) return;
      const m = Math.min(60, this.box.width / 5), px = this.tx + this.x * this.cw * this.z, py = this.ty + this.y * this.ch * this.z;
      if (px < m) this.tx += m - px; else if (px > this.box.width - m) this.tx -= px - (this.box.width - m);
      if (py < m) this.ty += m - py; else if (py > this.box.height - m) this.ty -= py - (this.box.height - m);
      this.place();
    }
    at(cx, cy) {
      const b = this.box || this.stage.getBoundingClientRect();
      return { x: clamp((cx - b.left - this.tx) / ((this.cw || 1) * this.z), 0, 1), y: clamp((cy - b.top - this.ty) / ((this.ch || 1) * this.z), 0, 1) };
    }

    // ── The pointer, drawn here ──
    cursorSet(m) {
      if (m.id !== undefined && !m.png && !m.rgba) { const c = this.cursors.get(m.id); if (c) this.cursorUse(c); return; }
      let url = '', w = m.w, h = m.h;
      if (m.png && /^[A-Za-z0-9+/=]+$/.test(m.png)) url = 'data:image/png;base64,' + m.png;
      else if (m.rgba && w && h && w <= 256 && h <= 256) {
        const raw = atob(m.rgba), c = document.createElement('canvas'); c.width = w; c.height = h;
        const g = c.getContext('2d'), d = g.createImageData(w, h);
        for (let i = 0; i < d.data.length; i++) d.data[i] = raw.charCodeAt(i);
        g.putImageData(d, 0, 0); url = c.toDataURL();
      }
      if (!url) return;
      const s = m.scale || 1, c = { url, s, w: w / s, h: h / s, hx: (m.hx || 0) / s, hy: (m.hy || 0) / s };
      if (m.id !== undefined) this.cursors.set(m.id, c);
      this.cursorUse(c);
    }
    cursorUse(c) {
      this.cur = c;
      this.cursor.src = c.url; this.cursor.style.width = c.w + 'px'; this.cursor.style.height = c.h + 'px';
      const hot = Math.round(c.hx) + ' ' + Math.round(c.hy);
      this.stage.style.cursor = 'url(' + c.url + ') ' + hot + ', default';
      if (c.s > 1) this.stage.style.cursor = 'image-set(url(' + c.url + ') ' + c.s + 'x) ' + hot + ', default';
      this.cursorPlace();
    }
    cursorPlace() {
      const c = this.cur; if (!c || !this.w) return;
      this.cursor.hidden = !this.fingers;
      if (this.fingers) this.cursor.style.transform = 'translate3d(' + (this.tx + this.x * this.cw * this.z - c.hx) + 'px,' + (this.ty + this.y * this.ch * this.z - c.hy) + 'px,0)';
    }

    // ── Sending ──
    /** The last position of each screen refresh goes out; the rest are already old. */
    move(x, y) {
      this.x = clamp(x, 0, 1); this.y = clamp(y, 0, 1);
      if (this.moving) return;
      this.moving = requestAnimationFrame(() => { this.moving = 0; this.send({ t: 'm', x: this.x, y: this.y, b: this.buttons }); });
      this.cursorPlace();
    }
    flush() { if (this.moving) { cancelAnimationFrame(this.moving); this.moving = 0; this.send({ t: 'm', x: this.x, y: this.y, b: this.buttons }); } }
    button(b, down, n) {
      if (this.viewOnly) return;
      this.flush();
      this.buttons = down ? this.buttons | 1 << b : this.buttons & ~(1 << b);
      this.send({ t: 'b', b, d: down ? 1 : 0, x: this.x, y: this.y, n: n || 1, m: this.modBits() });
    }
    tap(b) {
      const t = performance.now();
      this.taps = b === 0 && this.lastTap && t - this.lastTap.t < 400 && Math.hypot((this.x - this.lastTap.x) * this.cw, (this.y - this.lastTap.y) * this.ch) * this.z < 24 ? Math.min(3, this.taps + 1) : 1;
      this.lastTap = { t, x: this.x, y: this.y };
      this.button(b, true, this.taps); this.button(b, false, this.taps);
      this.unstick();
    }
    wheel(dx, dy, p) {
      if (this.viewOnly) return;
      this.w_ = this.w_ || { dx: 0, dy: 0 };
      this.w_.dx += dx; this.w_.dy += dy;
      if (p) { this.wheelGo(p); return; }
      if (!this.wheeling) this.wheeling = requestAnimationFrame(() => this.wheelGo('move'));
    }
    wheelGo(p) {
      cancelAnimationFrame(this.wheeling || 0); this.wheeling = 0;
      const w = this.w_ || { dx: 0, dy: 0 }; this.w_ = null;
      this.send({ t: 'w', x: this.x, y: this.y, dx: w.dx, dy: w.dy, p, m: this.modBits() });
    }
    modBits() { let n = 0; for (const k of [...this.sticky, ...this.held.keys()]) n |= { Shift: 1, Control: 2, Alt: 4, Meta: 8 }[k] || 0; return n; }
    key(k, down, code) {
      if (this.viewOnly) return;
      const name = k === 'Space' ? ' ' : k;
      if (down) this.held.set(name, code || codeOf(k)); else this.held.delete(name);
      this.send({ t: 'k', k: name, c: code || codeOf(k), d: down ? 1 : 0, m: this.modBits() });
    }
    chord(keys) { const ks = keys.split(' '); ks.forEach((k) => this.key(k, true)); ks.slice().reverse().forEach((k) => this.key(k, false)); }
    /** One key with whatever modifiers are lit on the key row. */
    press(k) { const m = MODS.filter((x) => this.sticky.has(x)); this.sticky.clear(); this.chord(m.concat(k).join(' ')); this.keysDraw(); }
    unstick() { if (this.sticky.size) { this.sticky.clear(); this.keysDraw(); } }
    releaseAll() { this.held.clear(); this.buttons = 0; this.sticky.clear(); this.keysDraw(); this.send({ t: 'release' }); }

    // ── Mouse and trackpad ──
    bindMouse() {
      const s = this.stage;
      this.on(s, 'mousedown', (e) => {
        e.preventDefault(); this.sheetClose();
        if (document.activeElement !== this.type) this.type.focus({ preventScroll: true });
        this.box = s.getBoundingClientRect();
        const p = this.at(e.clientX, e.clientY); this.x = p.x; this.y = p.y;
        this.button([0, 1, 2][e.button] || 0, true, clamp(e.detail || 1, 1, 3));
        this.clipFlush();
      });
      this.on(window, 'mousemove', (e) => {
        if (e.target !== s && !s.contains(e.target) && !this.buttons) return;
        this.fingers = false;
        const p = this.at(e.clientX, e.clientY); this.move(p.x, p.y);
        if (this.box && e.clientY - this.box.top < 6) this.wake();
      });
      this.on(window, 'mouseup', (e) => { if (this.buttons & (1 << e.button)) { const p = this.at(e.clientX, e.clientY); this.x = p.x; this.y = p.y; this.button(e.button, false, clamp(e.detail || 1, 1, 3)); } });
      this.on(s, 'contextmenu', (e) => e.preventDefault());
      this.on(s, 'wheel', (e) => {
        e.preventDefault();
        if (e.ctrlKey) { const b = this.box; this.zoom(this.z * Math.exp(-e.deltaY / 120), e.clientX - b.left, e.clientY - b.top); return; }
        const by = e.deltaMode === 1 ? 18 : e.deltaMode === 2 ? this.box.height : 1;
        this.wheel(e.deltaX * by, e.deltaY * by);
      }, { passive: false });
    }

    // ── Fingers ──
    bindTouch() {
      const s = this.stage;
      let g = null, press = 0;
      const now = () => performance.now();
      const mid = (ts) => { let x = 0, y = 0; for (const t of ts) { x += t.clientX; y += t.clientY; } return { x: x / ts.length, y: y / ts.length }; };
      const gap = (ts) => (ts.length < 2 ? 0 : Math.hypot(ts[0].clientX - ts[1].clientX, ts[0].clientY - ts[1].clientY));
      const stop = () => { clearTimeout(press); press = 0; };
      const pointAt = (p) => { const q = this.at(p.x, p.y); this.x = q.x; this.y = q.y; this.cursorPlace(); };
      this.on(s, 'touchstart', (e) => {
        e.preventDefault();
        this.fingers = true; this.sheetClose(); cancelAnimationFrame(this.coast || 0); this.coast = 0;
        const n = e.touches.length, p = mid(e.touches);
        if (!g) g = { most: 0, t0: now(), start: p, dragging: false, kind: '', v: [] };
        g.most = Math.max(g.most, n); g.last = p; g.start = n > 1 && g.most === n ? p : g.start; g.gap0 = gap(e.touches); g.z0 = this.z; g.v = [];
        stop();
        if (n === 1 && g.most === 1) {
          // A tap and then a finger that stays down is a drag, as on a trackpad.
          g.second = !!(this.lastTap && now() - this.lastTap.t < 280);
          press = setTimeout(() => {
            if (!g || g.kind) return;
            if (this.mode === 'touch') { pointAt(g.last); this.button(2, true); this.button(2, false); g.kind = 'done'; }
            else { this.button(0, true); g.kind = 'drag'; g.dragging = true; }
            nativeSay('haptic');
          }, 460);
        }
        this.cursorPlace();
      }, { passive: false });
      this.on(s, 'touchmove', (e) => {
        e.preventDefault(); if (!g) return;
        const n = e.touches.length, p = mid(e.touches), dx = p.x - g.last.x, dy = p.y - g.last.y, far = Math.hypot(p.x - g.start.x, p.y - g.start.y), t = now();
        if (g.lastN !== undefined && g.lastN !== n) { g.last = p; g.lastN = n; return; }
        g.lastN = n;
        if (n === 1 && g.most === 1) {
          if (!g.kind) {
            if (far < 7) return;
            stop();
            if (g.second) { g.kind = 'drag'; g.dragging = true; if (this.mode === 'touch') pointAt(g.start); this.button(0, true, 1); }
            else g.kind = this.mode === 'trackpad' ? 'point' : this.z > 1.01 ? 'pan' : 'scroll';
          }
          if (g.kind === 'point' || (g.kind === 'drag' && this.mode === 'trackpad')) {
            // Slow is exact, fast covers ground: a phone is much smaller than the screen it moves over.
            const v = Math.hypot(dx, dy) / Math.max(4, t - (g.t || t - 16)), gain = 0.85 + Math.min(2.4, v * 1.5);
            this.move(this.x + dx * gain / (this.cw * this.z), this.y + dy * gain / (this.ch * this.z)); this.follow();
          } else if (g.kind === 'drag') { const q = this.at(p.x, p.y); this.move(q.x, q.y); this.follow(); }
          else if (g.kind === 'pan') { this.tx += dx; this.ty += dy; this.place(); }
          else if (g.kind === 'scroll') scroll(dx, dy, t);
        } else if (n === 2) {
          stop();
          const d = gap(e.touches);
          if (!g.kind || g.kind === 'point') {
            if (Math.abs(d - g.gap0) > 22 && Math.abs(d - g.gap0) > far) g.kind = 'pinch';
            else if (far > 8) g.kind = 'scroll';
            else return;
            if (this.mode === 'touch' && g.kind === 'scroll') pointAt(g.start);
          }
          if (g.kind === 'pinch') { const b = this.box; this.tx += dx; this.ty += dy; this.zoom(g.z0 * d / (g.gap0 || 1), p.x - b.left, p.y - b.top); }
          else if (g.kind === 'scroll') scroll(dx, dy, t);
        }
        g.last = p; g.t = t;
      }, { passive: false });
      const scroll = (dx, dy, t) => {
        if (!g.scrolling) { g.scrolling = true; this.wheel(0, 0, 'begin'); }
        this.wheel(-dx, -dy); g.v.push([t, dx, dy]); if (g.v.length > 6) g.v.shift();
      };
      const finish = (e) => {
        e.preventDefault(); stop(); if (!g) return;
        if (e.touches.length) { g.lastN = undefined; g.last = mid(e.touches); return; }
        const quick = now() - g.t0 < 300, was = g; g = null;
        if (was.dragging) { this.flush(); this.button(0, false); return; }
        if (was.scrolling) { this.glide(was.v, now()); return; }
        if (was.kind || !quick || e.type === 'touchcancel') return;
        if (was.most === 1) { if (this.mode === 'touch') pointAt(was.start); this.tap(0); }
        else if (was.most === 2) { if (this.mode === 'touch') pointAt(was.start); this.tap(2); nativeSay('haptic'); }
        else if (was.most === 3) this.typing(!this.isTyping);
        this.clipFlush();
      };
      this.on(s, 'touchend', finish, { passive: false });
      this.on(s, 'touchcancel', finish, { passive: false });
      // Safari's own pinch would zoom the page around the picture.
      this.on(this.el, 'gesturestart', (e) => e.preventDefault(), { passive: false });
    }
    /** A flick keeps going and slows down, as every list on the phone does. */
    glide(v, end) {
      const recent = v.filter((x) => end - x[0] < 90), span = recent.length > 1 ? recent[recent.length - 1][0] - recent[0][0] : 0;
      let vx = 0, vy = 0;
      if (span > 8) { for (const x of recent.slice(1)) { vx += x[1]; vy += x[2]; } vx /= span; vy /= span; }
      this.wheel(0, 0, 'end');
      if (Math.hypot(vx, vy) < .25) return;
      let last = performance.now(), first = true;
      const step = (t) => {
        const dt = Math.min(40, t - last); last = t;
        const f = Math.pow(.998, dt); vx *= f; vy *= f;
        const done = Math.hypot(vx, vy) < .03;
        this.wheel(done ? 0 : -vx * dt, done ? 0 : -vy * dt, done ? 'mend' : first ? 'mbegin' : 'mmove'); first = false;
        this.coast = done ? 0 : requestAnimationFrame(step);
      };
      this.coast = requestAnimationFrame(step);
    }

    // ── Keys ──
    bindKeys() {
      this.on(window, 'keydown', (e) => this.hard(e, true), true);
      this.on(window, 'keyup', (e) => this.hard(e, false), true);
      const t = this.type, reset = () => { t.value = '  '; try { t.setSelectionRange(2, 2); } catch (e) { /* not focused */ } };
      reset();
      this.on(t, 'compositionstart', () => { this.composing = true; });
      this.on(t, 'compositionend', (e) => { this.composing = false; if (e.data) this.text(e.data); reset(); });
      this.on(t, 'input', (e) => {
        if (this.composing || e.isComposing) return;
        const v = t.value;
        if (e.inputType === 'insertFromPaste') this.pasteText(v.trimStart());
        else if (e.inputType === 'insertLineBreak' || e.inputType === 'insertParagraph') this.press('Enter');
        else if (v.length < 2) this.press('Backspace');
        else if (v.length > 2) this.text(v.slice(2));
        reset();
      });
      this.on(t, 'paste', (e) => {
        e.preventDefault();
        this.pasteText((e.clipboardData && e.clipboardData.getData('text/plain')) || '');
      });
      this.on(t, 'blur', () => { if (this.isTyping) this.typing(false); });
    }
    text(s) {
      if (this.viewOnly) return;
      if (this.sticky.size && s.length === 1) { this.press(s === ' ' ? 'Space' : s.toLowerCase()); return; }
      this.unstick();
      if (s === '\n') this.press('Enter'); else this.send({ t: 'text', s });
    }
    pasteText(s) {
      if (this.viewOnly) return;
      if (s) this.send({ t: 'clip', text: s });
      this.releaseHeld();
      this.chord(this.os === 'mac' ? 'Meta v' : 'Control v');
    }
    releaseHeld() { for (const k of [...this.held.keys()]) this.key(k, false); }
    /** A real keyboard. The computer in front of you and the far one may put
     *  Copy on different keys, so ⌘ and Ctrl trade places when they differ. */
    hard(e, down) {
      if (this.ended || this.el.dataset.status !== 'live' || !this.sheet.hidden) return;
      const a = document.activeElement;
      if (a && a !== document.body && a !== this.type && !this.el.contains(a)) return;
      if (e.isComposing || e.keyCode === 229 || e.key === 'Unidentified' || e.key === 'Dead') return;
      // A phone's own keyboard arrives as text in the box instead.
      if (this.isTyping && !e.code) return;
      let k = e.key, code = e.code;
      const cmd = e.metaKey || e.ctrlKey;
      if (down && cmd && !e.altKey && !e.shiftKey && code === 'KeyV' && (MAC_HERE ? e.metaKey : e.ctrlKey)) { this.type.focus({ preventScroll: true }); e.stopPropagation(); return; }
      if (this.os === 'mac' ? !MAC_HERE : MAC_HERE) {
        if (this.os === 'mac' && k === 'Control') { k = 'Meta'; code = 'MetaLeft'; }
        else if (this.os === 'linux' && k === 'Meta') { k = 'Control'; code = 'ControlLeft'; }
      }
      e.preventDefault(); e.stopPropagation();
      if (this.viewOnly) return;
      if (down && this.sticky.size && !MODS.includes(k)) { this.press(k === ' ' ? 'Space' : k.length === 1 ? k.toLowerCase() : k); return; }
      if (down) {
        this.key(k === ' ' ? 'Space' : k, true, code);
        // macOS never says a key came up while ⌘ is held.
        if (e.metaKey && k !== 'Meta' && !MODS.includes(e.key)) this.key(k === ' ' ? 'Space' : k, false, code);
      } else {
        const was = [...this.held].find(([name, c]) => c === code || name === k);
        if (was) this.key(was[0], false, code);
      }
    }
    keyLock() {
      // Lets ⌘W, ⌘T and Escape reach the far computer in full screen (Chrome, Edge).
      if (navigator.keyboard && navigator.keyboard.lock) { if (document.fullscreenElement) navigator.keyboard.lock().catch(() => {}); else navigator.keyboard.unlock(); }
    }
    typing(on) {
      this.isTyping = on; this.keys.hidden = !on; this.el.classList.toggle('scr-typing', on);
      this.el.querySelector('[data-act=keyboard]').classList.toggle('on', on);
      if (on) this.type.focus({ preventScroll: true }); else if (document.activeElement === this.type) this.type.blur();
      this.layout(); if (on) this.follow();
    }
    keysDraw() {
      const mac = this.os === 'mac';
      const mods = mac ? [['Meta', '⌘'], ['Control', '⌃'], ['Alt', '⌥'], ['Shift', '⇧']] : [['Control', 'Ctrl'], ['Alt', 'Alt'], ['Meta', 'Super'], ['Shift', '⇧']];
      const keys = [['Escape', 'esc'], ['Tab', 'tab']], after = [['ArrowLeft', '←'], ['ArrowUp', '↑'], ['ArrowDown', '↓'], ['ArrowRight', '→'], ['Delete', 'del'], ['Home', 'home'], ['End', 'end'], ['PageUp', 'pg↑'], ['PageDown', 'pg↓']].concat([...Array(12)].map((_, i) => ['F' + (i + 1), 'F' + (i + 1)]));
      const one = ([k, l]) => '<button type="button" data-key="' + k + '" aria-label="' + k + '"' + (MODS.includes(k) ? ' aria-pressed="' + this.sticky.has(k) + '"' : '') + '>' + l + '</button>';
      this.keys.innerHTML = keys.concat(mods, after).map(one).join('');
    }

    // ── Clipboard ──
    clipHere(text) {
      this.clip = text;
      if (navigator.clipboard && document.hasFocus()) navigator.clipboard.writeText(text).then(() => { this.clip = null; }, () => {});
    }
    /** Safari lets a page fill the clipboard only during a tap or click. */
    clipFlush() { if (this.clip && navigator.clipboard) { const t = this.clip; this.clip = null; navigator.clipboard.writeText(t).catch(() => { this.clip = t; }); } }

    // ── Controls ──
    click(e) {
      const k = e.target.closest('[data-key]');
      if (k) {
        const name = k.dataset.key;
        if (MODS.includes(name)) { this.sticky.has(name) ? this.sticky.delete(name) : this.sticky.add(name); const at = this.keys.scrollLeft; this.keysDraw(); this.keys.scrollLeft = at; }
        else this.press(name);
        if (this.isTyping) this.type.focus({ preventScroll: true });
        return;
      }
      const b = e.target.closest('[data-act]'); if (!b) return;
      this.wake();
      const act = b.dataset.act;
      if (act === 'close') close();
      else if (act === 'retry') this.engine({ t: 'retry' });
      else if (act === 'keyboard') this.typing(!this.isTyping);
      else if (act === 'mode') { this.mode = this.mode === 'touch' ? 'trackpad' : 'touch'; store.set('mode', this.mode); this.modeShow(); this.say(this.mode === 'touch' ? 'Touch: tap where you want to click' : 'Trackpad: slide to move the pointer', 2200); }
      else if (act === 'fit') { this.z = 1; this.place(); this.askView(); }
      else if (act === 'full') this.fullToggle();
      else if (act === 'grip') this.wake();
      else if (act === 'displays') this.sheetOpen(this.displays.map((d) => ({ label: d.name, note: d.w + ' × ' + d.h, on: d.id === this.display, run: () => { this.z = 1; this.engine({ t: 'display', id: d.id }); } })));
      else if (act === 'more') this.menu();
      else if (act === 'pick') { const it = this.items[+b.dataset.i]; if (!it.stay) this.sheetClose(); it.run(); }
    }
    modeShow() {
      const b = this.el.querySelector('[data-act=mode]'), touch = this.mode === 'touch';
      b.innerHTML = icon(touch ? 'hand' : 'pointer'); b.title = touch ? 'Touch mode' : 'Trackpad mode'; b.setAttribute('aria-label', b.title);
      b.hidden = !TOUCH();
    }
    menu() {
      const q = Object.entries(QUALITY).map(([id, v]) => ({ label: v.label, on: this.quality === id, run: () => { this.quality = id; store.set('quality', id); this.engine({ t: 'options', options: { cap: v.cap, fps: v.fps } }); } }));
      this.sheetOpen([{ head: 'Send' }].concat(SEND[this.os].map(([label, keys]) => ({ label, run: () => this.chord(keys) })),
        [{ label: 'Paste my clipboard', run: () => this.pasteAsk() }, { head: 'Picture' }], q,
        [{ head: 'Session' }, { label: 'Only watch', on: this.viewOnly, run: () => { this.releaseAll(); this.viewOnly = !this.viewOnly; this.engine({ t: 'options', options: { viewOnly: this.viewOnly } }); this.say(this.viewOnly ? 'Watching only' : 'You have control', 2000); } },
          { label: 'Show speed', on: !!this.showStats, run: () => { this.showStats = !this.showStats; this.say(''); if (this.showStats) this.statsShow(); } }]));
    }
    async pasteAsk() {
      try { this.pasteText(await navigator.clipboard.readText()); }
      catch (e) { this.say('This browser did not share its clipboard', 3000); }
    }
    statsShow() {
      const s = this.stats; if (!s) return;
      this.say(s.fps + ' fps · ' + s.late + ' ms · ' + (s.kbps / 1000).toFixed(1) + ' Mbps · ' + s.w + ' × ' + s.h);
    }
    sheetOpen(items) {
      if (!this.sheet.hidden) { this.sheetClose(); return; }
      this.items = items;
      this.sheet.innerHTML = items.map((it, i) => (it.head ? '<div class="scr-sheet-h">' + esc(it.head) + '</div>'
        : '<button type="button" data-act="pick" data-i="' + i + '"' + (it.on ? ' aria-checked="true"' : '') + '><span>' + esc(it.label) + '</span>' + (it.note ? '<small>' + esc(it.note) + '</small>' : '') + '</button>')).join('');
      this.sheet.hidden = false; this.releaseHeld();
    }
    sheetClose() { this.sheet.hidden = true; }
    /** The bar steps aside while you work and comes back at a touch of the grip. */
    wake() {
      this.el.classList.add('scr-awake'); clearTimeout(this.barTimer);
      this.barTimer = setTimeout(() => { if (this.sheet.hidden) this.el.classList.remove('scr-awake'); else this.wake(); }, 3500);
    }
    fill(on) {
      this.filled = on; this.el.classList.toggle('scr-fill', on); document.body.classList.toggle('scr-filled', on);
      nativeSay(on ? 'enter' : 'leave'); this.wake(); this.layout();
    }
    fullToggle() {
      if (document.fullscreenElement) { document.exitFullscreen().catch(() => {}); return; }
      if (this.filled) { this.fill(false); return; }
      if (this.el.requestFullscreen) this.el.requestFullscreen().catch(() => this.fill(true)); else this.fill(true);
    }
    awake() { if (navigator.wakeLock && !document.hidden) navigator.wakeLock.request('screen').then((l) => { if (this.ended) l.release(); else this.lock = l; }, () => {}); }
  }

  function close() { if (live) { live.end(); onPlace(); load(); } }

  window.AmuxScreens = {
    mount(el, place) {
      onPlace = place || (() => {});
      if (root !== el) {
        root = el;
        el.innerHTML = '<div class="scr-home"><header class="scr-head"><h2>Screens</h2><p>See and use your computers from here.</p></header><div class="scr-list"></div></div>';
        el.addEventListener('click', onListClick);
      }
      clearInterval(listTimer);
      listTimer = setInterval(() => { if (!document.hidden && !live) load(); }, 5000);
      if (bridge('amuxSettings')) window._macSettingsSend('state');
      draw(); load();
    },
    leave() { clearInterval(listTimer); listTimer = 0; if (live) live.end(); },
    /** The open computer, for the address bar and Back. */
    get place() { return live ? live.host.id : wantHost; },
    name(id) { const h = (hosts || []).find((x) => x.id === id); return h ? h.name : 'Screen'; },
    go(id) { if (!id) { wantHost = ''; close(); } else if (!live || live.host.id !== id) { if (hosts && hosts.some((h) => h.id === id && h.ready)) open(id); else { wantHost = id; load(); } } },
    /** The Mac app said something new about itself. */
    mac() { if (!live && root) load(); },
    get live() { return live; },
  };
})();
