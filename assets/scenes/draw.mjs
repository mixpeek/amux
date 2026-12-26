#!/usr/bin/env node
// The art behind every interactive figure on amux.io, drawn in VectorCraft.
//
//   node assets/scenes/draw.mjs [name...]            draw the scenes in VectorCraft, save them, export them
//   node assets/scenes/draw.mjs --export [name...]   export the saved .vectorcraft files, keeping hand edits
//
// Each scene is one VectorCraft document with two artboards: "wide" (1000x560) and "tall" (400x420, phones and
// narrow columns). Edit assets/scenes/<name>.vectorcraft in the amux Craft tab, then run --export.
// site/ix/scenes.js finds the parts by their layer names (bar-1-2, sun, yes ...) and moves them, so keep the names.
// A layer named slot-* is an empty box that says where live text goes.
// Pictures follow the brand: every bar is a stretch of work, color is the hour, burnt apricot means you.
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const OUT = path.resolve(HERE, '../../site/ix/art');
const CLI = process.env.VECTORCRAFT_CLI ?? path.join(os.homedir(), '.amux/tools/vectorcraft/cli/current/vectorcraft-cli');
const HOURS = ['#125A61', '#1D6A71', '#2F8288', '#428E92', '#6DA9A8', '#98C0B9', '#C3D9D1', '#EEDCAC', '#F5DDA7', '#F6CB91', '#F5C387', '#F0A779', '#EA8F5F'];
const hour = f => HOURS[Math.max(0, Math.min(HOURS.length - 1, Math.round(f * (HOURS.length - 1))))];
const TRACK = '#DCE3DD', LINE = '#B9C2BC', CARD = '#FFFFFF', INK = '#17191A', YOU = '#D1521B', TEAL = '#0D7377', NIGHT = '#0B3B42';

function sheet(ox) {
  const items = [];
  const add = (name, cmd, params, paint) => items.push({ name, cmd, params, paint });
  const s = {
    items,
    rect: (name, x, y, w, h, r, fill, stroke, sw, op) => add(name, 'shape.rectangle', { x: x + ox, y, width: w, height: h, radius: Math.min(r, w / 2, h / 2) }, { fill, stroke, sw, op }),
    circle: (name, x, y, r, fill, stroke, sw, op) => add(name, 'shape.ellipse', { x: x - r + ox, y: y - r, width: 2 * r, height: 2 * r }, { fill, stroke, sw, op }),
    // every number pair in `d` is an absolute x y
    path: (name, d, fill, stroke, sw, op, dash) => { let i = 0; add(name, 'path.create', { d: d.replace(/-?\d+(?:\.\d+)?/g, n => (i++ % 2 ? n : String(+n + ox))) }, { fill, stroke, sw, op, dash }); },
    slot: (name, x, y, w, h) => s.rect('slot-' + name, x, y, w, h, 0, null, null),
  };
  return s;
}

const NIGHT_JOBS = [[[0, 27], [28, 25], [55, 33]], [[4, 31], [37, 23], [62, 22]], [[12, 32], ['ask', 46, 27], [75, 23]], [[20, 24], [62, 32]], [[0, 38], ['wait', 39, 22], [62, 37]]];

// a phone is too narrow for three labelled bars in a lane
const NIGHT_JOBS_TALL = [[[0, 45], [46, 48]], [[4, 48], [53, 39]], [[8, 40], ['ask', 49, 50]], [[12, 38], [57, 40]], [[0, 38], ['wait', 39, 21], [61, 38]]];

const SCENES = {
  /* Drag the sun through the night; the bars fill as it moves. */
  night(s, T) {
    const [sx, sy, sw, sh] = T ? [10, 10, 380, 116] : [20, 20, 960, 196];
    s.rect('sky', sx, sy, sw, sh, T ? 20 : 28, NIGHT);
    const stars = [[.06, .3], [.14, .62], [.2, .2], [.29, .44], [.37, .16], [.46, .3], [.56, .14], [.64, .4], [.72, .2], [.8, .5], [.88, .22], [.95, .55]];
    stars.forEach(([x, y], i) => s.circle(`star-${i + 1}`, sx + x * sw, sy + y * sh, (T ? 1.3 : 2.4) + (i % 3) * (T ? .4 : .8), '#F6E7C6'));
    s.path('arc', T ? 'M40 104 C110 18 290 18 360 104' : 'M90 186 C270 6 730 6 910 186', null, '#FFFFFF', T ? 1.5 : 2, 38, T ? [1, 6] : [1, 10]);
    const [cx, cy, k] = T ? [360, 104, .55] : [910, 186, 1];
    s.circle('halo-2', cx, cy, 74 * k, '#F5C387', null, 0, 22); s.circle('halo-1', cx, cy, 50 * k, '#F5C387', null, 0, 40); s.circle('sun', cx, cy, 30 * k, '#F0A779');
    s.slot('time', sx + sw * .3, T ? 56 : 96, sw * .4, T ? 34 : 64); s.slot('say', sx + sw * .2, T ? 90 : 162, sw * .6, T ? 24 : 36);
    const [y0, dy, h, x0, w] = T ? [142, 45, 34, 58, 330] : [240, 62, 46, 128, 844];
    (T ? NIGHT_JOBS_TALL : NIGHT_JOBS).forEach((lane, i) => {
      s.slot(`lane-${i + 1}`, T ? 10 : 24, y0 + i * dy, T ? 46 : 100, h);
      s.rect(`track-${i + 1}`, x0, y0 + i * dy + h / 2 - (T ? 1 : 1.5), w, T ? 2 : 3, 2, TRACK);
      lane.forEach((b, j) => {
        const kind = typeof b[0] === 'string' ? b[0] : '', [a, n] = kind ? b.slice(1) : b;
        const X = x0 + a / 100 * w, W = n / 100 * w;
        if (kind === 'ask') s.rect('ask', X, y0 + i * dy, W, h, h / 2, CARD, YOU, T ? 2.5 : 4);
        else if (kind === 'wait') s.rect('wait', X, y0 + i * dy, W, h, h / 2, CARD, LINE, T ? 1.5 : 2.5);
        else s.rect(`bar-${i + 1}-${j + 1}`, X, y0 + i * dy, W, h, h / 2, hour((a + n * .5) / 100));
      });
    });
    if (T) s.slot('foot', 14, 374, 372, 36);
  },

  /* Drop a job on a worker; it runs, is handed over for review, and lands in Done. */
  relay(s, T) {
    const paths = T
      ? ['M56 104 L56 160 C56 200 152 190 152 232 L152 330', 'M152 104 L152 160 C152 200 56 190 56 232 L56 330', 'M248 104 L248 160 C248 200 344 190 344 232 L344 330', 'M344 104 L344 160 C344 200 248 190 248 232 L248 330']
      : ['M330 104 L440 104 C530 104 520 222 610 222 L800 222', 'M330 222 L440 222 C530 222 520 104 610 104 L800 104', 'M330 340 L440 340 C530 340 520 458 610 458 L800 458', 'M330 458 L440 458 C530 458 520 340 610 340 L800 340'];
    paths.forEach((d, i) => s.path(`track-${i + 1}`, d, null, TRACK, T ? 40 : 56));
    [1, 0, 3, 2].forEach((r, i) => (T ? s.circle(`check-${i + 1}`, 56 + r * 96, 262, 13, CARD, LINE, 2) : s.circle(`check-${i + 1}`, 690, 104 + r * 118, 18, CARD, LINE, 3)));
    for (let i = 0; i < 4; i++) T ? s.slot(`worker-${i + 1}`, 10 + i * 96, 64, 92, 18) : s.slot(`worker-${i + 1}`, 306, 44 + i * 118, 130, 26);
    if (T) { s.rect('job-3', 116, 20, 168, 38, 19, hour(.62)); s.rect('job-2', 104, 14, 192, 38, 19, hour(.35)); s.rect('job-1', 90, 8, 220, 38, 19, hour(.08)); }
    else { s.rect('tray', 24, 44, 236, 474, 28, CARD, LINE, 1.5); s.slot('tray', 44, 66, 196, 32); for (let i = 0; i < 3; i++) s.rect(`job-${i + 1}`, 42, 124 + i * 70, 200, 52, 26, hour([.08, .35, .75][i])); s.slot('hint', 44, 352, 196, 140); }
    if (T) { s.rect('done', 12, 356, 376, 54, 20, CARD, LINE, 1.2); s.slot('done', 26, 362, 90, 42); s.slot('stack', 122, 370, 254, 26); }
    else { s.rect('done', 842, 44, 134, 474, 28, CARD, LINE, 1.5); s.slot('done', 852, 60, 114, 76); s.slot('stack', 860, 146, 98, 356); }
  },

  /* Swipe the card on the phone; the worker that was waiting gets going. */
  phone(s, T) {
    const [y0, dy, h, x0, w] = T ? [24, 48, 26, 14, 372] : [120, 140, 56, 36, 560];
    for (let i = 0; i < 3; i++) { s.slot(`worker-${i + 1}`, x0 + 4, y0 + i * dy - (T ? 16 : 34), 200, T ? 14 : 26); s.rect(`track-${i + 1}`, x0, y0 + i * dy, w, h, h / 2, TRACK); s.rect(`bar-${i + 1}`, x0, y0 + i * dy, w * [.86, .5, .68][i], h, h / 2, hour([.12, .34, .8][i])); }
    const gx = x0 + w * .5;
    s.path('wire', T ? 'M200 98 C240 118 200 140 200 172' : `M${gx + 26} 288 C520 288 560 206 700 206`, null, YOU, T ? 2 : 3, 100, T ? [2, 5] : [2, 9]);
    s.circle('gate', gx, y0 + dy + h / 2, T ? 12 : 22, CARD, YOU, T ? 3 : 5);
    const [px, py, pw, ph] = T ? [70, 166, 260, 300] : [700, 22, 262, 520];
    s.rect('phone', px, py, pw, ph, T ? 32 : 44, CARD, INK, T ? 4 : 6); s.rect('notch', px + pw / 2 - (T ? 26 : 34), py + (T ? 11 : 16), T ? 52 : 68, T ? 8 : 12, 8, INK);
    s.slot('app', px + 20, py + (T ? 24 : 44), pw - 40, T ? 20 : 34);
    const [cx, cy, cw, ch] = T ? [px + 16, 214, pw - 32, 186] : [px + 18, 116, pw - 36, 250];
    s.rect('card-back', cx + 10, cy + (T ? 10 : 14), cw - 20, ch, 20, CARD, LINE, 1.5);
    s.rect('card', cx, cy, cw, ch, T ? 20 : 24, CARD, YOU, T ? 2.5 : 3.5);
    s.slot('who', cx + 16, cy + 12, cw - 32, T ? 18 : 28); s.slot('ask', cx + 16, cy + (T ? 32 : 46), cw - 32, T ? 84 : 116);
    const bw = (cw - 42) / 2, bh = T ? 38 : 46, by = cy + ch - bh - 14;
    s.rect('no', cx + 14, by, bw, bh, bh / 2, CARD, LINE, 1.5); s.rect('yes', cx + 28 + bw, by, bw, bh, bh / 2, TEAL);
    if (!T) s.slot('log', cx, cy + ch + 26, cw, 110);
  },

  /* Turn the hand past the usage limit; work waits, then resumes by itself. */
  limit(s, T) {
    const [cx, cy, R, sw] = T ? [200, 158, 124, 32] : [290, 290, 210, 52], q = R * Math.SQRT1_2, f = n => n.toFixed(1);
    // a 270 degree dial, open at the bottom, as three quarter turns
    const pt = a => [cx + R * Math.cos(a), cy + R * Math.sin(a)], K = R * .5522847, a0 = Math.PI * .75;
    let d = `M${pt(a0).map(f).join(' ')}`;
    for (let k = 0; k < 3; k++) { const a = a0 + k * Math.PI / 2, b = a + Math.PI / 2, [x1, y1] = pt(a), [x2, y2] = pt(b); d += ` C${f(x1 - K * Math.sin(a))} ${f(y1 + K * Math.cos(a))} ${f(x2 + K * Math.sin(b))} ${f(y2 - K * Math.cos(b))} ${f(x2)} ${f(y2)}`; }
    s.path('dial', d, null, TRACK, sw);
    const end = pt(a0 + Math.PI * 1.5); s.circle('hand', end[0], end[1], T ? 24 : 38, CARD, INK, T ? 3 : 5);
    s.slot('time', cx - R * .62, cy - (T ? 34 : 56), R * 1.24, T ? 40 : 66); s.slot('state', cx - R * .7, cy + (T ? 12 : 22), R * 1.4, T ? 22 : 34);
    s.slot('from', cx - q - (T ? 34 : 60), cy + q + (T ? 26 : 44), T ? 68 : 120, T ? 16 : 26); s.slot('to', cx + q - (T ? 34 : 60), cy + q + (T ? 26 : 44), T ? 68 : 120, T ? 16 : 26);
    const [ux, uy, uw, uh, ug] = T ? [15, 326, 31, 26, 6] : [570, 104, 32, 84, 8];
    s.slot('usage', T ? 130 : ux, T ? 304 : 58, T ? 140 : 392, T ? 16 : 32);
    for (let i = 0; i < 10; i++) s.rect(`use-${i + 1}`, ux + i * (uw + ug), uy, uw, uh, T ? 8 : 12, hour(.05 + i * .05));
    if (T) s.rect('row-1', 15, 366, 370, 42, 21, CARD, LINE, 1.2);
    else for (let i = 0; i < 4; i++) s.rect(`row-${i + 1}`, 570, 224 + i * 74, 392, 58, 29, CARD, LINE, 1.5);
  },

  /* Grow a worktree for each agent; tap a finished one to merge it. */
  branches(s, T) {
    const y = T ? 318 : 452, n = 4;
    s.path('trunk', T ? 'M22 318 L378 318' : 'M44 452 L956 452', null, TRACK, T ? 28 : 46);
    for (let i = 0; i < n; i++) {
      const Y = T ? 40 + i * 62 : 60 + i * 86, a = T ? 26 + i * 16 : 70 + i * 62, b = T ? 374 - i * 16 : 930 - i * 62, c = T ? 44 : 96, k = T ? 24 : 54;
      s.path(`branch-${i + 1}`, `M${a} ${y} C${a + k} ${y} ${a + c - k} ${Y} ${a + c} ${Y} L${b - c} ${Y} C${b - c + k} ${Y} ${b - k} ${y} ${b} ${y}`, null, TRACK, T ? 32 : 48);
      s.circle(`check-${i + 1}`, b - c - (T ? 2 : 6), Y, T ? 13 : 19, CARD, LINE, T ? 2 : 3);
    }
    s.slot('trunk', T ? 60 : 90, y - 14, T ? 280 : 820, 28);
    s.rect('plus', T ? 100 : 380, T ? 360 : 494, T ? 200 : 240, T ? 44 : 52, 26, TEAL);
  },

  /* Papers ride the belt; the odd one comes to your desk. */
  sorter(s, T) {
    const [bx, by, bw] = T ? [-20, 178, 440] : [-30, 420, 720];
    s.rect('belt', bx, by, bw, T ? 12 : 20, 10, TRACK);
    for (let i = 0; i < (T ? 10 : 11); i++) s.circle(`roller-${i + 1}`, bx + (T ? 38 : 46) + i * (T ? 42 : 62), by + (T ? 22 : 36), T ? 7 : 12, CARD, LINE, T ? 2 : 3);
    const [px, py, pw] = T ? [42, 82, 74] : [90, 256, 126], u = pw / 126;
    s.rect('paper-sheet', px, py, pw, T ? 94 : 160, 14 * u, CARD, LINE, T ? 1.5 : 2.5); s.rect('paper-band', px + 16 * u, py + 18 * u, 60 * u, 14 * u, 7 * u, hour(.2));
    [92, 74, 84, 50].forEach((w, i) => s.rect(`paper-line-${i + 1}`, px + 16 * u, py + (50 + i * 22) * u, w * u, 8 * u, 4 * u, TRACK));
    s.circle('paper-mark', px + pw - 8 * u, py + 8 * u, 18 * u, TEAL);
    const [gx, gy, gw, gh] = T ? [158, 44, 100, 146] : [336, 196, 176, 244];
    s.rect('gate', gx, gy, gw, gh, T ? 22 : 34, '#C3D9D1', null, 0, 55); s.rect('beam', gx + 8, gy + gh / 2, gw - 16, T ? 4 : 6, 3, TEAL);
    s.rect('gate-top', gx - (T ? 8 : 14), gy - (T ? 14 : 24), gw + (T ? 16 : 28), T ? 26 : 44, 22, hour(.05)); s.slot('gate', gx - (T ? 8 : 14), gy - (T ? 14 : 24), gw + (T ? 16 : 28), T ? 26 : 44);
    if (!T) s.slot('head', 36, 36, 620, 90);
    const D = T ? [14, 220, 372, 128] : [706, 28, 268, 300];
    s.rect('desk', ...D, T ? 20 : 26, CARD, YOU, T ? 2.5 : 3.5); s.slot('who', D[0] + 18, D[1] + (T ? 10 : 18), D[2] - 36, T ? 18 : 28); s.slot('ask', D[0] + 18, D[1] + (T ? 30 : 54), D[2] - 36, T ? 44 : 156);
    const b2 = (D[2] - 46) / 2, bh = T ? 36 : 50, yy = D[1] + D[3] - bh - (T ? 10 : 18);
    s.rect('no', D[0] + 18, yy, b2, bh, bh / 2, CARD, LINE, 1.5); s.rect('yes', D[0] + 28 + b2, yy, b2, bh, bh / 2, TEAL);
    const Y = T ? [14, 360, 372, 50] : [706, 350, 268, 176];
    s.rect('tray', ...Y, T ? 18 : 26, CARD, LINE, 1.5); s.slot('done', Y[0] + 18, Y[1] + (T ? 6 : 14), T ? 104 : 232, T ? 38 : 40); s.slot('stack', T ? 130 : Y[0] + 18, Y[1] + (T ? 13 : 66), T ? 240 : 232, T ? 24 : 96);
  },

  /* Slide from one agent to six and watch the same night. */
  versus(s, T) {
    const [x0, w, h] = T ? [70, 262, 26] : [150, 700, 40], n = 5;
    const lane = (id, y, off) => {
      s.slot(`name-${id}`, T ? 10 : 24, y, T ? 58 : 122, h); s.rect(`track-${id}`, x0, y, w, h, h / 2, TRACK);
      let x = x0;
      for (let j = 0; j < n; j++) { const W = w * [.24, .17, .22, .16, .21][(j + off) % n]; s.rect(`bar-${id}-${j + 1}`, x, y, W - (T ? 3 : 6), h, h / 2, hour((x - x0 + W / 2) / w)); x += W; }
    };
    lane('0', T ? 34 : 58, 0); s.slot('one', T ? 340 : 866, T ? 34 : 58, T ? 54 : 120, h);
    s.slot('head-one', T ? 10 : 24, T ? 8 : 16, T ? 380 : 700, T ? 18 : 28); s.slot('head-team', T ? 10 : 24, T ? 78 : 130, T ? 380 : 700, T ? 18 : 28);
    for (let i = 0; i < 6; i++) lane(String(i + 1), T ? 104 + i * 36 : 174 + i * 50, i + 1);
    s.slot('team', T ? 340 : 866, T ? 170 : 280, T ? 54 : 120, T ? 46 : 90);
    s.path('rail', T ? 'M36 362 L364 362' : 'M170 512 L830 512', null, LINE, T ? 6 : 8);
    for (let i = 0; i < 6; i++) s.circle(`stop-${i + 1}`, T ? 36 + i * 65.6 : 170 + i * 132, T ? 362 : 512, T ? 5 : 7, CARD, LINE, 2);
    s.circle('knob', T ? 364 : 830, T ? 362 : 512, T ? 20 : 26, TEAL); s.slot('hint', T ? 10 : 862, T ? 388 : 498, T ? 380 : 130, T ? 22 : 28);
  },

  /* Shut the laptop; the server keeps going. */
  lid(s, T) {
    s.path('wire-laptop', T ? 'M110 276 C110 236 130 250 130 208' : 'M296 300 C330 300 330 270 372 270', null, TEAL, T ? 3 : 5); s.path('wire-phone', T ? 'M306 262 C306 232 290 244 290 208' : 'M790 300 C750 300 750 270 700 270', null, TEAL, T ? 3 : 5);
    const S = T ? [14, 12, 372, 196] : [372, 62, 328, 436];
    s.rect('server', ...S, T ? 24 : 34, CARD, TEAL, T ? 2.5 : 4); s.slot('server', S[0] + 20, S[1] + (T ? 8 : 18), S[2] - 40, T ? 22 : 36);
    const [y0, dy, h, x, w] = T ? [46, 39, 30, 30, 340] : [138, 86, 56, 398, 276];
    for (let i = 0; i < 4; i++) { s.rect(`track-${i + 1}`, x, y0 + i * dy, w, h, h / 2, TRACK); s.rect(`bar-${i + 1}`, x, y0 + i * dy, w * [.8, .55, .7, .42][i], h, h / 2, hour([.08, .3, .62, .85][i])); }
    const L = T ? [34, 276, 152, 96] : [48, 212, 236, 156];
    s.rect('screen', ...L, T ? 10 : 16, CARD, INK, T ? 4 : 6); for (let i = 0; i < 3; i++) s.rect(`screen-bar-${i + 1}`, L[0] + L[2] * .12, L[1] + L[3] * (.2 + i * .23), L[2] * [.7, .5, .62][i], L[3] * .13, 20, hour([.08, .3, .62][i]));
    s.rect('base', L[0] - L[2] * .1, L[1] + L[3], L[2] * 1.2, T ? 10 : 16, 8, INK); s.slot('laptop', L[0] - 20, L[1] + L[3] + (T ? 16 : 28), L[2] + 40, T ? 20 : 30);
    const P = T ? [268, 262, 76, 126] : [790, 172, 148, 262];
    s.rect('phone', ...P, T ? 16 : 28, CARD, INK, T ? 4 : 6); for (let i = 0; i < 4; i++) s.rect(`phone-bar-${i + 1}`, P[0] + P[2] * .16, P[1] + P[3] * (.18 + i * .17), P[2] * [.66, .44, .58, .36][i], P[3] * .09, 20, hour([.08, .3, .62, .85][i]));
    s.slot('phone', P[0] - 40, P[1] + P[3] + (T ? 6 : 14), P[2] + 80, T ? 20 : 30);
  },

  /* Start a box for one goal; it works, meets the goal and folds itself away. */
  box(s, T) {
    const [x, y, w, h] = T ? [70, 100, 260, 214] : [330, 130, 340, 296], f = T ? 40 : 56;
    s.rect('shadow', x + 20, y + h + (T ? 8 : 12), w - 40, T ? 8 : 12, 6, TRACK);
    s.path('flap-1', `M${x} ${y} L${x - f} ${y - f} L${x + w * .5 - f} ${y - f} L${x + w * .5} ${y} Z`, '#F6CB91', '#FFFFFF', T ? 2 : 3); s.path('flap-2', `M${x + w * .5} ${y} L${x + w * .5 + f} ${y - f} L${x + w + f} ${y - f} L${x + w} ${y} Z`, '#F5C387', '#FFFFFF', T ? 2 : 3);
    s.rect('body', x, y, w, h, T ? 16 : 22, CARD, TEAL, T ? 2.5 : 4); s.slot('goal', x + 16, y + (T ? 14 : 22), w - 32, T ? 24 : 36);
    for (let i = 0; i < 3; i++) { const Y = y + (T ? 56 : 80) + i * (T ? 48 : 66); s.rect(`track-${i + 1}`, x + 20, Y, w - 40, T ? 36 : 50, 25, TRACK); s.rect(`bar-${i + 1}`, x + 20, Y, w - 40, T ? 36 : 50, 25, hour([.08, .4, .8][i])); }
    s.slot('state', T ? 20 : 200, T ? 14 : 24, T ? 360 : 600, T ? 24 : 34);
    s.rect('plus', T ? 100 : 380, T ? 352 : 476, T ? 200 : 240, T ? 46 : 54, 27, TEAL);
  },
};

const BOARDS = ['wide', 'tall'];

function steps(name) {
  const out = [['file.new', { width: 1000, height: 560, units: 'Pixels', name: `amux scene ${name}` }], ['artboard.new', { x: 1060, y: 0, width: 400, height: 420, name: 'tall' }]];
  for (const [layer, ox] of [['wide', 0], ['tall', 1060]]) {
    const s = sheet(ox); SCENES[name](s, layer === 'tall');
    for (const it of s.items) {
      const n = out.push([it.cmd, it.params]) - 1, p = it.paint;
      out.push(['object.setProps', { id: `$${n}.id`, name: it.name, ...(p.op ? { opacity: p.op } : {}) }]);
      out.push(['paint.setFill', p.fill ? { color: p.fill } : { none: true }], ['paint.setStroke', p.stroke ? { color: p.stroke } : { none: true }]);
      if (p.stroke) out.push(['stroke.set', { weight: p.sw, cap: 'round', join: 'round', dash: p.dash ?? null }]);
    }
  }
  return out;
}

function run(list, input) {
  const r = spawnSync(CLI, ['run', ...(input ? ['--in', input] : []), '--commands', '-'], { input: JSON.stringify(list.map(([command, params]) => ({ command, params }))), encoding: 'utf8', maxBuffer: 1 << 28 });
  if (r.error || r.status !== 0) throw new Error((r.stderr || r.error?.message || r.stdout).slice(0, 800));
}

// Site colors the page re-tints in dark mode. The hex stays as the fallback, so the file also works as an <img>.
const VARS = { [TRACK]: '--s-track', [LINE]: '--s-line', [CARD]: '--s-card', [INK]: '--s-ink', [YOU]: '--s-you', [TEAL]: '--s-teal' };
function tidy(svg) {
  svg = svg.replace(/<\?xml[^>]*>\s*/, '').replace(/ xmlns:xlink="[^"]*"/, '').replace(/\s*<title>[\s\S]*?<\/title>/, '').replace(/ stroke-miterlimit="\d+"/g, '');
  // names repeat on the two artboards, so VectorCraft numbers the second one's ids; data-name keeps the original
  svg = svg.replace(/ id="([^"]+)"(?: data-name="([^"]+)")?/g, (_, id, dn) => ` data-n="${(dn ?? id).replace(/\s/g, '-')}"`);
  for (const [hex, v] of Object.entries(VARS)) svg = svg.replace(new RegExp(`(fill|stroke)="${hex}"`, 'gi'), `$1="${hex.toLowerCase()}" style="$1:var(${v},${hex.toLowerCase()})"`);
  svg = svg.replace(/<[^>]+>/g, t => {
    const st = [...t.matchAll(/ style="([^"]*)"/g)].map(m => m[1]);
    return st.length > 1 ? t.replace(/ style="[^"]*"/g, '').replace(/(\/?>)$/, ` style="${st.join(';')}"$1`) : t;
  });
  // a straight path is exported as a <line>; the player measures and fills paths
  svg = svg.replace(/<line([^>]*?) x1="([^"]+)" y1="([^"]+)" x2="([^"]+)" y2="([^"]+)"/g, '<path$1 d="M$2 $3 L$4 $5"');
  return svg.replace(/\n\s*/g, '') + '\n';
}

function exportSvgs(name) {
  const file = path.join(HERE, `${name}.vectorcraft`), tmp = fs.mkdtempSync(path.join(os.homedir(), 'Craft/vectorcraft/scene-'));
  try {
    run(BOARDS.map((b, i) => ['document.export', { path: path.join(tmp, `${b}.svg`), format: 'svg', artboard: i }]), file);
    fs.mkdirSync(OUT, { recursive: true });
    for (const b of BOARDS) fs.writeFileSync(path.join(OUT, `${name}-${b}.svg`), tidy(fs.readFileSync(path.join(tmp, `${b}.svg`), 'utf8')));
  } finally { fs.rmSync(tmp, { recursive: true, force: true }); }
}

const args = process.argv.slice(2), only = args.includes('--export'), names = args.filter(a => !a.startsWith('--'));
for (const name of names.length ? names : Object.keys(SCENES)) {
  if (!only) run([...steps(name), ['document.save', { path: path.join(HERE, `${name}.vectorcraft`), options: { compress: true } }]]);
  exportSvgs(name);
  console.log(`${name}: ${BOARDS.map(b => `${b} ${(fs.statSync(path.join(OUT, `${name}-${b}.svg`)).size / 1024).toFixed(1)} KB`).join(', ')}`);
}
