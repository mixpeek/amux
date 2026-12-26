// The Screens Pilot (screens-engine.js) against made-up links: does it find the
// rate a link can carry, keep the queue short on the way, and leave a good link
// alone? Pure arithmetic with its own clock, so it runs in milliseconds.
import test from 'node:test';
import assert from 'node:assert/strict';
import '../crates/amux-dashboard/static/screens-engine.js';
const { Pilot } = globalThis.AmuxScreensEngine;

/**
 * A host that sends what the Pilot asks for over a link of `mbps(t)` with `rtt`
 * ms there and back, and holds back once `win` pictures are unacknowledged.
 */
function drive({ mbps, rtt, seconds, options, busy = () => 1, stall = () => false }) {
  const p = new Pilot(options), late = [], shown = [];
  let wish = p.wish(), free = 0, flying = [];
  for (let t = 0; t < seconds * 1000; t += 1) {
    flying = flying.filter((f) => {
      if (!f.got && f.arrives <= t && !stall(t)) { f.got = true; p.arrived(f.sent - 5000, t, f.bytes); late.push([t, t - f.sent - rtt / 2]); shown.push(t); }
      return !f.got || f.arrives + rtt / 2 > t;       // the acknowledgement is still on its way back
    });
    if (t % 250 === 0) { p.pong(rtt); const w = p.tick(t + 1); if (w) wish = w; }
    if (t % Math.round(1000 / wish.fps) === 0 && flying.length < wish.win) {
      const bytes = wish.kbps * 1000 / 8 / wish.fps * busy(t);
      free = Math.max(free, t) + bytes * 8 / (mbps(t) * 1000);
      flying.push({ sent: t, arrives: free + rtt / 2, bytes });
    }
  }
  const after = (s, l) => l.filter((x) => (Array.isArray(x) ? x[0] : x) > s * 1000);
  const p95 = (s) => { const l = after(s, late).map((x) => x[1]).sort((a, b) => a - b); return l[Math.floor(l.length * .95)]; };
  return { p, p95, fps: (s) => after(s, shown).length / (seconds - s) };
}

test('a fast link keeps 60 pictures a second and climbs to the cap', () => {
  const r = drive({ mbps: () => 200, rtt: 4, seconds: 12, options: { cap: 30000, start: 10000 } });
  assert.equal(r.p.wish().fps, 60);
  assert.ok(r.p.wish().kbps > 28000, 'reached ' + r.p.wish().kbps);
  assert.ok(r.fps(2) > 58, 'showed ' + r.fps(2));
  assert.ok(r.p95(2) < 10, 'late by ' + r.p95(2));
});

test('a phone link is found within seconds and its queue stays short', () => {
  const r = drive({ mbps: () => 8, rtt: 50, seconds: 14, options: { cap: 30000, start: 10000 } });
  assert.ok(r.p.wish().kbps < 9500 && r.p.wish().kbps > 3500, 'settled at ' + r.p.wish().kbps);
  assert.ok(r.p95(4) < 90, 'late by ' + r.p95(4));
  assert.ok(r.fps(4) > 50, 'showed ' + r.fps(4));
});

test('a link that drops to a tenth is followed down, and back up', () => {
  const r = drive({ mbps: (t) => (t > 5000 && t < 12000 ? 2 : 20), rtt: 30, seconds: 26, options: { cap: 30000, start: 10000 } });
  assert.ok(r.p.wish().kbps > 9000, 'came back to ' + r.p.wish().kbps);
  assert.equal(r.p.wish().fps, 60);
});

test('a thin link gets a steady 30 and a smaller picture, not a long queue', () => {
  const r = drive({ mbps: () => 1, rtt: 120, seconds: 16, options: { cap: 30000, start: 10000 } });
  const w = r.p.wish();
  assert.equal(w.fps, 30);
  assert.ok(w.scale < 1);
  assert.ok(r.p95(6) < 160, 'late by ' + r.p95(6));
});

test('a long path has enough pictures on the way to stay at 60', () => {
  const r = drive({ mbps: () => 50, rtt: 150, seconds: 10, options: { cap: 20000, start: 8000 } });
  assert.ok(r.p.wish().win >= 11);
  assert.ok(r.fps(3) > 57, 'showed ' + r.fps(3));
});

test('a still screen says nothing about the link, so the rate is left alone', () => {
  const p = new Pilot({ start: 5000 });
  for (let t = 0; t < 10000; t += 250) { p.arrived(t - 3, t, 400); p.tick(t + 1); }
  assert.equal(p.wish().kbps, 5000);
});

test('one late picture is not taken for a slow link', () => {
  const p = new Pilot({ start: 8000 });
  let late = 0;
  for (let t = 1; t < 3000; t++) { if (t % 16 === 0) { const d = t > 1500 && !late ? (late = 1, 90) : 5; p.arrived(t - d, t, 9000); } if (t % 250 === 0) p.tick(t); }
  assert.ok(p.wish().kbps >= 8000);
});

test('a busy computer that stalls is not a slow network: the rate is left alone', () => {
  // For 240 of every 400 ms nothing is taken off a link with room to spare.
  const r = drive({ mbps: () => 300, rtt: 3, seconds: 12, options: { cap: 30000, start: 10000 }, stall: (t) => t % 400 < 240 });
  assert.ok(r.p.wish().kbps >= 10000, 'fell to ' + r.p.wish().kbps);
  assert.equal(r.p.wish().scale, 1);
});

test('the window follows the path, not the queue it made itself', () => {
  const p = new Pilot({});
  for (let i = 0; i < 40; i++) { p.pong(i < 4 ? 40 : 40 + (i % 5) * 90); p.tick(i * 250 + 1); }
  assert.ok(p.wish().win <= 5, 'window ' + p.wish().win);
});
