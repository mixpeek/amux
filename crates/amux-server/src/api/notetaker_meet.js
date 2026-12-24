// amux's notetaker inside a Google Meet page (api/notetaker.rs puts it in
// before the page loads). It listens and never speaks: it has no microphone or
// camera. Meet decodes the call in its own code and plays it through Web Audio,
// so the call's tracks are silent to a recorder; what goes to the speakers is
// what is recorded (measured in a real Meet, 2026-12-23).
(() => {
  if (window.__amuxNote) return;
  const N = window.__amuxNote = { outs: [], q: [], seq: 0, turns: [], cmds: [], said: 0, seen: new Set(), moves: [] };
  const connect = AudioNode.prototype.connect, byCtx = new Map();
  AudioNode.prototype.connect = function (to, ...rest) {
    if (to instanceof AudioDestinationNode && !(this.context instanceof OfflineAudioContext)) {
      let o = byCtx.get(this.context);
      if (!o) {
        const tap = this.context.createAnalyser(), dest = this.context.createMediaStreamDestination();
        connect.call(tap, dest);
        o = { tap, dest, ctx: this.context };
        byCtx.set(this.context, o); N.outs.push(o);
        if (N.mix) N.mixIn(o);
      }
      connect.call(this, o.tap);
    }
    return connect.call(this, to, ...rest);
  };
  if (navigator.mediaDevices) navigator.mediaDevices.getUserMedia = async () => { throw new DOMException('the notetaker only listens', 'NotAllowedError'); };

  const label = b => (b.getAttribute('aria-label') || b.innerText || '').trim();
  const find = re => [...document.querySelectorAll('button,[role=button]')].find(b => !b.disabled && b.getClientRects().length && (re.test((b.innerText || '').trim()) || re.test(label(b))));
  const press = re => { const b = find(re); if (b) b.click(); return !!b; };
  const body = () => document.body ? document.body.innerText : '';

  // Where the page is, moving it one step towards the call.
  N.step = () => {
    const t = body();
    if (/You can't join this video call|denied your request|No one responded to your request|Check your meeting code|not allowed to join/i.test(t)) return { at: 'refused', why: t.replace(/\s+/g, ' ').slice(0, 160) };
    if (/You left the meeting|You've been removed|The meeting has ended|call has ended/i.test(t)) return { at: 'ended', why: t.replace(/\s+/g, ' ').slice(0, 80) };
    if (/Asking to be let in|when someone lets you in|Please wait until a meeting host/i.test(t)) return { at: 'waiting' };
    if (find(/^Leave call/i)) return { at: 'in' };
    if (/\bSign in\b/i.test(t) && document.querySelector('input[type=text]')) return { at: 'signed_out' };
    // "Switch here" would end the call on the owner's own device: never pressed.
    for (const re of [/^Continue without microphone/i, /^Got it$/i, /^Join here too$/i, /^(Join now|Ask to join|Join anyway)$/i]) if (press(re)) break;
    return { at: 'lobby' };
  };

  // The clock counts recorded time, so a pause leaves no hole in it.
  const now = () => N.clock + (N.since ? Date.now() - N.since : 0);
  // Kept on `o`: a source nobody holds is collected, and the recording goes silent.
  N.mixIn = o => { try { o.src = N.mix.ctx.createMediaStreamSource(o.dest.stream); o.src.connect(N.mix.in); } catch (e) { N.err = String(e); } };
  N.start = async () => {
    if (N.rec) return true;
    const ctx = new AudioContext(); await ctx.resume();
    const input = ctx.createAnalyser(), out = ctx.createMediaStreamDestination();
    input.connect(out);
    N.mix = { ctx, in: input }; N.outs.forEach(N.mixIn);
    N.clock = 0; N.since = Date.now(); N.level = 0;
    const r = N.rec = new MediaRecorder(out.stream, { mimeType: 'audio/webm;codecs=opus', audioBitsPerSecond: 32000 });
    let from = 0;
    r.ondataavailable = e => { const to = now(); if (e.data.size) N.q.push({ seq: N.seq++, from, to, blob: e.data }); from = to; };
    r.start(1000);
    const buf = new Float32Array(input.fftSize);
    N.meter = setInterval(() => { input.getFloatTimeDomainData(buf); let p = 0; for (const v of buf) p = Math.max(p, Math.abs(v)); N.level = p; hear(); }, 250);
    return ctx.state === 'running';
  };
  N.pause = () => { if (N.since) { N.rec.pause(); N.clock = now(); N.since = 0; } };
  N.resume = () => { if (N.rec && !N.since) { N.rec.resume(); N.since = Date.now(); } };

  // Who is speaking: the voice mark on a person's tile moves while they talk
  // and is still when they do not. Its class names change with every Meet
  // release, so only the moving is read.
  new MutationObserver(ms => {
    const at = Date.now();
    for (const m of ms) { const t = m.target.closest && m.target.closest('[data-participant-id]'); if (t && m.target !== t) N.moves.push([at, t.dataset.participantId]); }
  }).observe(document, { subtree: true, attributes: true, attributeFilter: ['class'] });
  const nameOf = id => {
    for (const t of document.querySelectorAll('[data-participant-id="' + CSS.escape(id) + '"]'))
      for (const e of t.querySelectorAll('.notranslate')) { const n = (e.innerText || '').split('\n')[0].trim(); if (n && !/^[a-z0-9]+(_[a-z0-9]+)+$/.test(n)) return n.slice(0, 80); }
    return '';
  };
  function hear() {
    const at = Date.now(); N.moves = N.moves.filter(m => at - m[0] < 800);
    if (!N.since || N.level < 0.01) return;
    const n = {}; let best = '', most = 2;
    for (const m of N.moves) { n[m[1]] = (n[m[1]] || 0) + 1; if (n[m[1]] > most) { most = n[m[1]]; best = m[1]; } }
    const name = best && nameOf(best); if (!name) return;
    const t = now(), last = N.turns[N.turns.length - 1];
    if (last && last[2] === name && t - last[1] < 2000) last[1] = t;
    else N.turns.push([Math.max(0, Math.round(t - 400)), Math.round(t), name]);
  }

  // The chat: one notice when it starts, and three words it obeys.
  N.openChat = () => document.querySelector('textarea') ? true : (press(/^Chat with everyone/i), false);
  N.say = text => {
    const e = document.querySelector('textarea'); if (!e) return false;
    e.focus(); document.execCommand('insertText', false, text);
    return new Promise(r => setTimeout(() => r(press(/^Send a message/i)), 400));
  };
  const commands = () => {
    for (const m of document.querySelectorAll('[data-message-id]')) {
      const id = m.dataset.messageId; if (N.seen.has(id)) continue; N.seen.add(id);
      for (const l of (m.innerText || '').split('\n')) { const c = /^\/amux (pause|resume|leave)$/i.exec(l.trim()); if (c) N.cmds.push([++N.said, c[1].toLowerCase()]); }
    }
  };

  // Everything new since `ack` (sound) and `heard` (chat commands): kept here
  // until the server says it has it, so a lost answer loses nothing.
  N.take = async (ack, heard = -1) => {
    N.q = N.q.filter(c => c.seq > ack); N.cmds = N.cmds.filter(c => c[0] > heard); commands();
    const c = N.q.slice(0, 60), out = { ...N.step(), level: N.level, clock: Math.round(now() || 0), paused: !!N.rec && !N.since, turns: N.turns.map(t => [Math.round(t[0]), Math.round(t[1]), t[2]]), cmds: N.cmds.map(c => c[1]), heard: N.said, err: N.err || '' };
    out.others = Math.max(0, new Set([...document.querySelectorAll('[data-participant-id]')].map(e => e.dataset.participantId)).size - 1);
    if (c.length) {
      const u = new Uint8Array(await new Blob(c.map(x => x.blob)).arrayBuffer()); let s = '';
      for (let i = 0; i < u.length; i += 32768) s += String.fromCharCode(...u.subarray(i, i + 32768));
      out.sound = { last: c[c.length - 1].seq, from: Math.round(c[0].from), to: Math.round(c[c.length - 1].to), b64: btoa(s) };
    }
    return out;
  };
  N.stop = () => new Promise(r => {
    clearInterval(N.meter);
    if (!N.rec || N.rec.state === 'inactive') return r(true);
    N.rec.addEventListener('stop', () => { N.clock = now(); N.since = 0; r(true); }, { once: true });
    N.rec.stop();
  });
  N.leave = () => press(/^Leave call/i);
})();
