// The part of Screens that must never stutter: the socket, the decoder, the
// canvas and the pacing. It runs in a worker with an OffscreenCanvas, so a
// busy dashboard cannot delay a picture. A browser without one runs the same
// code on the page (screens.js).
//
// Pacing lives here, once, for every kind of host (docs/design/screens.md).
// The host stamps each picture with its own clock. The least delay ever seen is
// the path itself; anything above it is a queue somewhere, and the Pilot asks
// for less until the queue is gone. The host sends nothing past `win`
// unacknowledged pictures, so a queue cannot build while the Pilot thinks.
(function (root) {
  'use strict';
  const HEADER = 16;

  /** Rate, frame rate, picture size and window from what arrives. Pure. */
  class Pilot {
    constructor(opts) {
      const o = opts || {};
      this.cap = o.cap || 30000;       // kbps, by quality choice
      this.floor = 500;
      this.kbps = Math.min(o.start || 8000, this.cap);
      this.maxFps = o.fps || 60;
      this.fps = this.maxFps;
      this.scale = 1;
      this.win = 3;
      this.rtt = 0;
      this.trips = [];
      this.path = 0;
      this.base = Infinity;            // least (arrival - capture) seen
      this.baseAt = 0;
      this.lates = [];
      this.room = [];                  // kbps seen between pictures that queued
      this.came = 0;
      this.bytes = 0;
      this.frames = 0;
      this.good = 0;
      this.bad = 0;
      this.at = 0;
      this.slowDecode = 0;
      this.told = this.kbps;           // the rate the host was last given
    }
    pong(rtt) {
      this.rtt = this.rtt ? this.rtt * 0.8 + rtt * 0.2 : rtt;
      // The path without its queue: the least of the last 12 or so. Sizing the
      // window by a round trip that holds a queue would let the queue grow.
      this.trips.push(rtt); if (this.trips.length > 12) this.trips.shift();
      this.path = Math.min(...this.trips);
    }
    /** One picture arrived: its capture time, when, and its size. */
    arrived(captured, now, bytes) {
      const d = now - captured;
      // Clocks drift and routes change: the floor is measured again every 20 s.
      if (d < this.base || now - this.baseAt > 20000) { this.base = d; this.baseAt = now; }
      this.lates.push(d - this.base);
      // This one was ready before the last had finished arriving, so the time
      // between them is how long the path took to carry it. On a thin link that
      // follows its size; after a stall on a busy computer they come in a bunch.
      if (this.came && captured + this.base < this.came && bytes > 2000) this.room.push(bytes * 8 / Math.max(0.05, now - this.came));
      this.came = now;
      this.bytes += bytes; this.frames++;
    }
    decoded(queue) { if (queue > 2) this.slowDecode++; }
    /** Every 250 ms. Returns the new wishes when they changed, else null. */
    tick(now) {
      if (!this.at) { this.at = now; return null; }
      const span = now - this.at;
      if (span < 240) return null;
      const before = this.wish();
      const lates = this.lates.sort((a, b) => a - b), late = lates.length ? lates[lates.length >> 1] : 0;
      const sent = this.bytes * 8 / span;             // kbps that really came
      const n = this.frames;
      this.at = now; this.lates = []; this.bytes = 0; this.frames = 0;
      const room = this.room.sort((a, b) => a - b), fits = room.length ? room[room.length >> 1] : Infinity;
      this.room = [];
      if (n >= 2 && late > 22 && fits < this.kbps * 1.15) {
        // A queue on the way, and the path itself is why. Under what it carries,
        // so the queue drains; at once when it is long, else on a second look,
        // because one large picture is not a slow link.
        this.good = 0;
        if (++this.bad >= 2 || late > 150) { this.kbps = Math.max(this.floor, this.kbps * 0.4, Math.min(this.kbps, fits) * 0.85); this.bad = 0; }
      } else if (n >= 2 && late < 18) {
        this.bad = 0; this.good++;
        // Only a rate that is being used says whether more would fit.
        if (this.good >= 2 && sent > this.kbps * 0.5) this.kbps = Math.min(this.cap, this.kbps * 1.12);
      }
      // A slow device or a thin link gets a steady 30 before it gets a blur.
      if (this.slowDecode > 3 || this.kbps < 1800) this.fps = Math.min(this.maxFps, 30);
      else if (this.kbps > 3000 && !this.slowDecode) this.fps = this.maxFps;
      this.slowDecode = 0;
      if (this.kbps < 900) this.scale = 0.6;
      else if (this.kbps < 1800 && this.scale > 0.8) this.scale = 0.8;
      else if (this.kbps > 2600) this.scale = 1;
      // Enough on the way to fill the path, and two more for the uneven moments.
      this.win = Math.max(3, Math.min(14, Math.ceil(this.path * this.fps / 1000) + 2));
      const after = this.wish();
      const moved = after.fps !== before.fps || after.scale !== before.scale || after.win !== before.win
        || Math.abs(after.kbps - this.told) > this.told * 0.08;
      if (!moved) return null;
      this.told = after.kbps;
      return after;
    }
    wish() { return { kbps: Math.round(this.kbps), fps: this.fps, win: this.win, scale: this.scale }; }
  }

  const bytesOf = (b64) => { const s = atob(b64), u = new Uint8Array(s.length); for (let i = 0; i < s.length; i++) u[i] = s.charCodeAt(i); return u; };
  const percentile = (list, p) => { if (!list.length) return 0; const s = list.slice().sort((a, b) => a - b); return s[Math.min(s.length - 1, Math.floor(s.length * p))]; };

  /**
   * One viewer. `post` says things to the page: status, text messages the page
   * draws (cursor, displays, clipboard) and a stats line each second.
   */
  function createEngine(canvas, post) {
    const ctx = canvas.getContext('2d', { alpha: false, desynchronized: true });
    let ws = null, url = '', decoder = null, config = null, pilot = null, view = { w: 1280, h: 800, max: 0 };
    let retry = 0, retryTimer = 0, timer = 0, closed = false, paused = false, wantKey = false;
    let lastHeard = 0, lastPing = 0, waiting = null, raf = 0, options = {}, display = '';
    // Shown now, and shown at least once: every new connection starts not live,
    // whoever asked for it (a drop, the page coming back, Try again).
    let live = false, ever = false;
    let stats = { shown: 0, gaps: [], last: 0, decode: [], late: [], encode: [], epoch: [], paint: [], ready: 0, readyAt: 0, apart: [], bytes: 0 };
    const meta = new Map();            // seq -> { at, captured, encode }
    const hasDecoder = typeof VideoDecoder === 'function';
    const now = () => performance.now();
    const say = (m) => { if (ws && ws.readyState === 1) { ws.send(JSON.stringify(m)); return true; } return false; };
    const raffle = root.requestAnimationFrame ? (f) => root.requestAnimationFrame(f) : (f) => setTimeout(() => f(now()), 4);

    function wishes() {
      const w = pilot.wish();
      return { w: Math.round(view.w * w.scale), h: Math.round(view.h * w.scale), fps: w.fps, kbps: w.kbps, win: w.win };
    }
    function begin() {
      pilot = new Pilot(options);
      say(Object.assign({ t: 'start', codecs: hasDecoder ? ['h264', 'jpeg'] : ['jpeg'], view_only: !!options.viewOnly }, wishes()));
      if (display) say({ t: 'display', id: display });
    }
    function open(u, opts) {
      url = u; options = opts || options; closed = false;
      connect();
      if (!timer) timer = setInterval(beat, 125);
    }
    function connect() {
      clearTimeout(retryTimer); retryTimer = 0;
      dropSocket();
      live = false;
      post({ t: 'status', status: ever ? 'reconnecting' : 'connecting' });
      const s = ws = new WebSocket(url);
      s.binaryType = 'arraybuffer';
      lastHeard = now();
      s.onopen = () => { if (ws === s) begin(); };
      s.onmessage = (e) => { if (ws === s) { lastHeard = now(); typeof e.data === 'string' ? text(e.data) : picture(e.data); } };
      s.onclose = () => { if (ws === s) lost(); };
    }
    function dropSocket() {
      const s = ws; ws = null;
      if (s) { s.onclose = s.onmessage = s.onopen = null; try { s.close(); } catch (e) { /* already closed */ } }
      closeDecoder(); meta.clear(); config = null;
    }
    function closeDecoder() {
      if (waiting) { waiting.close(); waiting = null; }
      if (decoder && decoder.state !== 'closed') decoder.close();
      decoder = null;
    }
    /** Again soon at first, then slower; the last picture stays up meanwhile. */
    function lost(final) {
      dropSocket();
      if (closed) return;
      if (final) { closed = true; post({ t: 'status', status: 'ended', code: final.code, error: final.error }); return; }
      retry++;
      live = false;
      post({ t: 'status', status: ever ? 'reconnecting' : 'connecting', tries: retry });
      if (!retryTimer) retryTimer = setTimeout(connect, Math.min(4000, 150 * Math.pow(1.7, retry - 1)));
    }
    // Reconnecting cannot fix these; the page says what to do instead.
    const FINAL = new Set(['host_not_ready', 'capture_failed', 'screens_off', 'stopped_by_owner']);

    function text(raw) {
      let m; try { m = JSON.parse(raw); } catch (e) { return; }
      if (m.t === 'pong') { pilot.pong(now() - m.at); return; }
      if (m.t === 'config') { configure(m); return; }
      if (m.t === 'error') { lost(FINAL.has(m.code) ? m : null); if (!FINAL.has(m.code)) post({ t: 'trouble', code: m.code, error: m.error }); return; }
      post({ t: 'host', m });
    }
    function configure(m) {
      closeDecoder();
      config = m; wantKey = true;
      if (m.codec === 'jpeg') return;
      const c = { codec: m.codec, description: bytesOf(m.desc), codedWidth: m.w, codedHeight: m.h, optimizeForLatency: true, hardwareAcceleration: 'prefer-hardware' };
      decoder = new VideoDecoder({ output: decoded, error: (e) => { console.warn('[screens] decoder', e && e.message); closeDecoder(); askKey(); } });
      try { decoder.configure(c); }
      catch (e) { console.warn('[screens] decoder setup', e && e.message); closeDecoder(); }
    }
    let askedKey = 0;
    function askKey() {
      wantKey = true;
      if (now() - askedKey > 400) { askedKey = now(); say({ t: 'key' }); }
    }
    function picture(buf) {
      const v = new DataView(buf), key = v.getUint8(1) & 1, seq = v.getUint32(4), captured = v.getFloat64(8), at = now();
      pilot.arrived(captured, at, buf.byteLength); stats.bytes += buf.byteLength;
      // Acknowledged on arrival: what waits in the decoder is this device's own
      // business, and holding the word back would halve the rate on a long path.
      say({ t: 'ack', seq });
      if (!config || (wantKey && !key)) return askKey();
      const info = { at, captured, encode: v.getUint16(2) / 100 };
      if (config.codec === 'jpeg') { jpeg(new Uint8Array(buf, HEADER), info); wantKey = false; return; }
      if (!decoder || decoder.state !== 'configured') { if (config) configure(config); return askKey(); }
      wantKey = false;
      meta.set(seq, info);
      try { decoder.decode(new EncodedVideoChunk({ type: key ? 'key' : 'delta', timestamp: seq, data: new Uint8Array(buf, HEADER) })); }
      catch (e) { console.warn('[screens] decode', e && e.message); askKey(); }
      pilot.decoded(decoder ? decoder.decodeQueueSize : 0);
    }
    let jpegBusy = false, jpegNext = null;
    async function jpeg(bytes, info) {
      if (jpegBusy) { jpegNext = [bytes, info]; return; }
      jpegBusy = true;
      try { const b = await createImageBitmap(new Blob([bytes], { type: 'image/jpeg' })); info.decoded = now(); show(b, info); }
      catch (e) { console.warn('[screens] jpeg', e && e.message); }
      jpegBusy = false;
      if (jpegNext) { const n = jpegNext; jpegNext = null; jpeg(n[0], n[1]); }
    }
    function decoded(frame) {
      const info = meta.get(frame.timestamp) || { at: now(), captured: 0, encode: 0 };
      for (const k of meta.keys()) { if (k > frame.timestamp) break; meta.delete(k); }
      info.decoded = now();
      stats.ready++; if (stats.readyAt) stats.apart.push(info.decoded - stats.readyAt); stats.readyAt = info.decoded;
      if (options.bench) stats.epoch.push(performance.timeOrigin + info.decoded - info.captured);
      show(frame, info);
    }
    /** The newest picture is drawn at the next refresh; an older one still
     *  waiting is dropped, because it could only be shown late. */
    function show(img, info) {
      if (waiting) waiting.close();
      waiting = img; waiting._info = info;
      if (!raf) { raf = 1; raffle(paint); }
    }
    function paint() {
      raf = 0;
      const img = waiting; waiting = null;
      if (!img) return;
      const w = img.displayWidth || img.width, h = img.displayHeight || img.height;
      if (canvas.width !== w || canvas.height !== h) { canvas.width = w; canvas.height = h; post({ t: 'size', w, h }); }
      const from = now();
      ctx.drawImage(img, 0, 0, w, h);
      const i = img._info, t = now();
      stats.paint.push(t - from);
      img.close();
      if (stats.last) stats.gaps.push(t - stats.last);
      stats.last = t; stats.shown++;
      stats.decode.push(i.decoded - i.at); stats.encode.push(i.encode);
      stats.late.push(t - i.captured - pilot.base + pilot.rtt / 2 + i.encode);
      if (!live) { live = ever = true; retry = 0; post({ t: 'status', status: 'live' }); }
    }
    let statAt = 0;
    function beat() {
      const t = now();
      if (closed || !ws) return;
      if (ws.readyState === 1) {
        if (t - lastPing > 1000) { lastPing = t; say({ t: 'ping', at: t }); }
        if (!paused && pilot && pilot.tick(t)) say(Object.assign({ t: 'rate' }, wishes()));
      }
      // The host answers a ping each second, so silence is a dead path. TCP can
      // take a minute to say so; a phone that changed networks cannot wait.
      if (t - lastHeard > (ws.readyState === 1 ? 4000 : 9000)) lost();
      if (t - statAt >= 1000 && pilot) {
        const span = (t - statAt) / 1000; statAt = t;
        const s = stats;
        post({ t: 'stats', ready: Math.round(s.ready / span), apart95: +percentile(s.apart, .95).toFixed(1), fps: Math.round(s.shown / span), kbps: pilot.wish().kbps, came: Math.round(s.bytes * 8 / span / 1000), rtt: Math.round(pilot.rtt), scale: pilot.scale, win: pilot.win,
          late: Math.round(percentile(s.late, .5)), late95: Math.round(percentile(s.late, .95)), encode: +percentile(s.encode, .5).toFixed(1), decode: +percentile(s.decode, .5).toFixed(1), paint: +percentile(s.paint, .95).toFixed(1),
          gap95: +percentile(s.gaps, .95).toFixed(1), gapMax: +percentile(s.gaps, 1).toFixed(1), w: canvas.width, h: canvas.height, epoch: percentile(s.epoch, .5), epoch95: percentile(s.epoch, .95) });
        stats = { shown: 0, gaps: [], last: s.last, decode: [], late: [], encode: [], epoch: [], paint: [], ready: 0, readyAt: s.readyAt, apart: [], bytes: 0 };
      }
    }
    return {
      take(m) {
        switch (m.t) {
          case 'open': retry = 0; open(m.url, m.options); break;
          case 'send': say(m.m); break;
          case 'display': display = m.id; say({ t: 'display', id: m.id }); break;
          case 'view': view = m.view; if (pilot && !paused) say(Object.assign({ t: 'rate' }, wishes())); break;
          case 'options': {
            options = Object.assign({}, options, m.options);
            if (!pilot) break;
            pilot.cap = options.cap || pilot.cap; pilot.maxFps = options.fps || pilot.maxFps; pilot.fps = pilot.maxFps;
            pilot.kbps = Math.min(pilot.kbps, pilot.cap); if (m.options.viewOnly !== undefined) say({ t: 'view_only', on: !!m.options.viewOnly });
            say(Object.assign({ t: 'rate' }, wishes()));
            break;
          }
          case 'pause': paused = true; say({ t: 'pause' }); break;
          case 'resume':
            // The page was hidden. The socket may have died without a word.
            paused = false; stats.last = 0;
            if (closed) break;
            if (!ws || ws.readyState !== 1 || now() - lastHeard > 3000) { retry = 0; connect(); }
            else begin();
            break;
          case 'retry': closed = false; retry = 0; connect(); break;
          case 'snapshot':
            Promise.resolve().then(async () => {
              if (!ever) return null;
              const w = 480, h = Math.max(1, Math.round(w * canvas.height / canvas.width));
              const c = root.OffscreenCanvas ? new OffscreenCanvas(w, h) : Object.assign(document.createElement('canvas'), { width: w, height: h });
              c.getContext('2d').drawImage(canvas, 0, 0, w, h);
              return c.convertToBlob ? c.convertToBlob({ type: 'image/jpeg', quality: .6 }) : new Promise((r) => c.toBlob(r, 'image/jpeg', .6));
            }).catch(() => null).then((blob) => post({ t: 'snapshot', blob }));
            break;
          case 'close': closed = true; clearInterval(timer); timer = 0; clearTimeout(retryTimer); dropSocket(); break;
        }
      },
    };
  }

  root.AmuxScreensEngine = { Pilot, createEngine };
  // A worker has no document; a page and a Node test do not want its messages.
  if (typeof root.importScripts === 'function') {
    let engine = null;
    root.onmessage = (e) => {
      if (e.data.t === 'canvas') { engine = createEngine(e.data.canvas, (m) => root.postMessage(m)); return; }
      if (engine) engine.take(e.data);
    };
  }
})(typeof self !== 'undefined' ? self : globalThis);
