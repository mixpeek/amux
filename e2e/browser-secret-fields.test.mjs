// What a worker reads of a page never holds a secret's value (2026-12-23: an
// unlabelled password field came back in `label`, one-time codes and API keys in
// `label` and `value`). Runs the shipped page script's own rule.
//   node --test e2e/browser-secret-fields.test.mjs
import fs from 'node:fs';
import test from 'node:test';
import assert from 'node:assert/strict';

const src = fs.readFileSync(new URL('../crates/amux-server/src/integrations/browser.rs', import.meta.url), 'utf8');
const block = name => { const at = src.indexOf('r#"', src.indexOf(`${name}: &str = r#"`)) + 3; return src.slice(at, src.indexOf('"#;', at)); };
const rule = block('SECRET_FIELD_JS'), state = block('STATE_JS');
const secret = new Function(rule + ';return amuxSecret;')();
const field = (o, label) => ({ type: 'text', name: '', id: '', autocomplete: '', placeholder: '', value: 'x',
  labels: label ? [{ innerText: label }] : [], ...o, getAttribute: k => o[k] ?? null });

test('secret fields are recognised, ordinary ones are not', () => {
  for (const [o, label] of [[{ type: 'password' }], [{ name: 'otp' }], [{ autocomplete: 'one-time-code' }], [{}, 'API key'], [{ placeholder: 'Enter code' }],
    [{ name: 'cvc' }], [{ value: 'sk_test_abcdefgh12345678' }], [{ value: '4242 4242 4242 4242' }]])
    assert.equal(secret(field(o, label)), true, JSON.stringify([o, label]));
  for (const [o, label] of [[{ name: 'email', value: 'a@b.co' }], [{ name: 'zip_code', value: '10014' }], [{}, 'Promo code'], [{ name: 'passengers', value: '2' }],
    [{ type: 'submit', value: 'Reset password' }], [{ name: 'q', value: 'weather' }]])
    assert.equal(secret(field(o, label)), false, JSON.stringify([o, label]));
});

test('a password shown with "show password" is still secret', () => {
  const f = field({ type: 'password' });
  secret(f); f.type = 'text';
  assert.equal(secret(f), true);
});

test('the page read takes no field value around the rule', () => {
  const uses = state.replace(/typeof e\.value/g, '').split('\n').filter(l => /\be\.value\b/.test(l));
  assert.ok(uses.length > 0);
  for (const l of uses) assert.ok(/amuxSecret\(e\)|^\s*else out\.value|out\.filled/.test(l), l.trim());
});
