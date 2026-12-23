// The browser's Converse ends a call on an OpenAI error no reconnect can fix
// (2026-12-22: the account had no credits, and each reconnect re-minted a key
// and hit the same refusal). Runs the shipped _vxFatalReason from app.js.
// No credits no longer ends the call (_vxFallBack); a bad key still does.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';

const src = fs.readFileSync(new URL('../crates/amux-dashboard/static/app.js', import.meta.url), 'utf8');
const list = src.match(/const _VX_FATAL = \[[\s\S]*?\];/);
const fn = src.match(/function _vxFatalReason\(e\) \{[\s\S]*?\n\}/);
assert.ok(list && fn, '_VX_FATAL and _vxFatalReason are in app.js');
const fatalReason = new Function(list[0] + '\n' + fn[0] + '\nreturn _vxFatalReason;')();

test('no credits ends the call with a reason the owner can act on', () => {
  const why = fatalReason({ type: 'insufficient_quota', code: 'credit_balance_exhausted', message: 'You have no credits remaining.' });
  assert.match(why, /no credits left/);
  assert.match(why, /platform\.openai\.com/);
});

test('a bad key is fatal and names the code', () => {
  assert.match(fatalReason({ type: 'invalid_request_error', code: 'invalid_api_key', message: 'bad key' }), /invalid_api_key/);
});

test('a passing error is not fatal', () => {
  assert.equal(fatalReason({ type: 'invalid_request_error', code: 'rate_limit_exceeded', message: 'slow down' }), '');
  assert.equal(fatalReason(null), '');
});

test('the app ends the call on a fatal error instead of noting it and carrying on', () => {
  const at = src.indexOf('if (_vxFatalReason(m.error)) {');
  assert.ok(at > 0, 'the Realtime error branch checks _vxFatalReason');
  assert.match(src.slice(at, at + 400), /_vxEnd\(\);\s*return;/);
});
