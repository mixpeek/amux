#!/usr/bin/env node
// One definition per control (owner, 2026-12-22: "make sure we have re-usable
// components (buttons, inputs, popups, etc.) so theres no deviations").
//
// Reads the markup in index.html and app.js and refuses, by file and line:
//   1. a button, input, select or textarea that styles its own look inline
//      (size, colour, border, padding, font). Layout (width, flex, margin) is fine.
//   2. a button or field with a class outside the known families. Use .btn
//      (.primary, .danger, .btn-sm, .btn-text) or .input (.input-sm).
//   3. an overlay built by hand instead of .modal-overlay > .modal or a showX helper,
//      by its class or by an inline position:fixed;inset:0. In every other script too,
//      where a raw <dialog> (.showModal) counts as one.
// Runtime-computed looks that exist today are counted in scripts/component-debt.json;
// the count may fall and never rise. `--update` lowers it.
import fs from 'node:fs';
const S = process.env.AMUX_STATIC || 'crates/amux-dashboard/static/', DEBT = 'scripts/component-debt.json';
const LOOK = /(?:^|;)\s*(padding(?:-\w+)?|font-size|font-weight|font-family|border(?:-(?:radius|color))?|background(?:-color)?|color|min-height|height)\s*:/;
const known = new Set(JSON.parse(fs.readFileSync(DEBT, 'utf8')).families), hard = [], debt = {};
const FULLSCREEN = /js-fallback|video-overlay|teleprompter-overlay|pointer-events:none|cursor:pointer/;
let n = 0;
for (const f of ['index.html', 'app.js']) {
  const t = fs.readFileSync(S + f, 'utf8');
  const starts = [0]; for (let i = t.indexOf('\n'); i >= 0; i = t.indexOf('\n', i + 1)) starts.push(i + 1);
  const line = at => { let lo = 0, hi = starts.length; while (hi - lo > 1) { const m = (lo + hi) >> 1; if (starts[m] <= at) lo = m; else hi = m; } return lo + 1; };
  for (const m of t.matchAll(/<(button|input|select|textarea)\b((?:[^>'"`]|"[^"]*"|'[^']*')*)>/g)) {
    const [, tag, a] = m;
    if (tag === 'input' && /type="(checkbox|radio|file|hidden|range|color)"/.test(a)) continue;
    n++;
    const at = f + ':' + line(m.index), style = (a.match(/\sstyle="([^"]*)"/) || [])[1] || '', cls = (a.match(/\sclass="([^"]*)"/) || [])[1] || '';
    const first = cls.split(/\s+/)[0], dynamic = /['`$+]/.test(style) || /['`$]/.test(cls);
    if (LOOK.test(style) && !(tag === 'textarea' && /^\s*(min-)?height:[^;]*;?\s*$/.test(style.replace(/(resize|width|flex|margin[\w-]*):[^;]*;?/g, '')))) {
      const id = dynamic || !/^(btn|input|search-input)$/.test(first) ? f : '';
      if (id) debt[id] = (debt[id] || 0) + 1; else hard.push(`${at} <${tag} class="${cls}"> styles itself: ${style.slice(0, 80)}`);
    }
    if (first && /^[a-z][\w-]*$/.test(first) && !known.has(first)) hard.push(`${at} <${tag}> uses "${first}", which is not a known control. Use ${tag === 'button' ? '.btn (.primary .danger .btn-sm .btn-text)' : '.input (.input-sm)'}`);
  }
  // An overlay styled in place is how "Get started" kept its own lavender box and a
  // white title in the light theme (2026-12-25). FULLSCREEN is what fills the screen
  // and is not a dialog: the boot fallback, video, teleprompter, inset debug, a photo.
  for (const m of t.matchAll(/<div\b[^>]*style="[^"]*position:\s*fixed;\s*inset:\s*0[^"]*"|cssText\s*=\s*'position:\s*fixed;\s*inset:\s*0[^\n]*/g)) {
    n++;
    if (!FULLSCREEN.test(m[0])) hard.push(`${f}:${line(m.index)} styles its own full-screen overlay. Use .modal-overlay > .modal, or a showX helper`);
  }
  for (const m of t.matchAll(/className\s*=\s*'([^']*\b[\w-]*(?:overlay|backdrop|popover|popup|modal)\b[^']*)'/g)) {
    const c = m[1].trim().split(/\s+/)[0]; n++;
    if (c === 'modal') continue;   // the standard box, inside its .modal-overlay
    if (!known.has(c)) hard.push(`${f}:${line(m.index)} builds its own popup "${c}". Use .modal-overlay > .modal, showConfirm/showPrompt, or .card-menu`);
  }
}
// The other scripts of the page (signatures.js opened four raw <dialog>s with a look of
// their own, unseen here until 2026-12-26). A popup menu may use one: say so on the line.
for (const f of fs.readdirSync(S).filter(x => x.endsWith('.js') && !['app.js', 'sw.js'].includes(x))) {
  fs.readFileSync(S + f, 'utf8').split('\n').forEach((l, i) => {
    if (!/\.showModal\(|position:\s*fixed;\s*inset:\s*0/.test(l)) return;
    n++;
    if (!/lint-components: menu/.test(l)) hard.push(`${f}:${i + 1} opens its own dialog. Use .modal-overlay > .modal, or a showX helper`);
  });
}
const saved = JSON.parse(fs.readFileSync(DEBT, 'utf8'));
for (const f of ['index.html', 'app.js']) if ((debt[f] || 0) > (saved.inline[f] || 0)) hard.push(`${f}: ${debt[f]} controls with a look computed at runtime, ${saved.inline[f]} allowed. Move the new one to a class`);
if (process.argv.includes('--update')) { saved.inline = { 'index.html': debt['index.html'] || 0, 'app.js': debt['app.js'] || 0 }; fs.writeFileSync(DEBT, JSON.stringify(saved, null, 1) + '\n'); }
if (!n) { console.error('lint-components: found no controls to check, so it checked nothing'); process.exit(2); }
for (const h of hard) console.error(h);
console.log(JSON.stringify({ measured: true, n_considered: n, problems: hard.length, runtime_styled: debt }));
process.exit(hard.length && !process.argv.includes('--update') ? 1 : 0);
