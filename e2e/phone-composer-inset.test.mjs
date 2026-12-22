// The worker composer on a phone sits just clear of the home indicator, not a
// whole safe-area inset above it (owner screenshot, 2026-12-22: an empty band
// under Send). Chromium cannot emulate env(safe-area-inset-bottom), so this
// evaluates the shipped rule with the iPhone's 34px inset substituted.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

const css = readFileSync(new URL('../crates/amux-dashboard/static/app.css', import.meta.url), 'utf8');

function tokens() {
  const out = {};
  for (const m of css.matchAll(/--(space-[0-9-]+):\s*([0-9.]+)px/g)) out[m[1]] ??= Number(m[2]);
  return out;
}

// Evaluate a padding expression built from max(), calc(), var(--space-*),
// env(safe-area-inset-bottom) and px lengths, in px.
function evaluate(expr, inset) {
  const t = tokens();
  let js = expr
    .replace(/env\(safe-area-inset-bottom(?:,\s*0px)?\)/g, String(inset))
    .replace(/var\(--(space-[0-9-]+)\)/g, (_, k) => {
      assert.ok(k in t, `unknown token --${k}`);
      return String(t[k]);
    })
    .replace(/([0-9.]+)px/g, '$1')
    .replace(/\bmax\(/g, 'Math.max(')
    .replace(/\bmin\(/g, 'Math.min(')
    .replace(/\bcalc\(/g, '(');
  assert.match(js.replace(/Math\.(max|min)/g, ''), /^[0-9.\s+\-*/(),]+$/, `unexpected expression: ${expr}`);
  return Function(`return ${js}`)();
}

test('the phone composer clears the home indicator without a full inset band', () => {
  const m = css.match(/^\s*\.peek-cmd-bar\s*\{[^}]*padding-bottom:\s*([^;]+);/m);
  assert.ok(m, 'the .peek-cmd-bar padding-bottom rule is present');
  const onIphone = evaluate(m[1], 34);
  // The indicator occupies roughly 8 to 13pt from the edge; 16pt or more clears it.
  assert.ok(onIphone >= 16, `composer clears the home indicator (got ${onIphone}px)`);
  assert.ok(onIphone <= 24, `no empty band under the composer (got ${onIphone}px, the inset is 34px)`);
  // No inset (desktop, a phone without a home indicator): a small gap remains.
  const flat = evaluate(m[1], 0);
  assert.ok(flat >= 4 && flat <= 8, `a flat screen keeps a small gap (got ${flat}px)`);
});
