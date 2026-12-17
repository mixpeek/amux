// The New worker form has one groups field, and it reaches the create.
import { readFileSync } from 'node:fs';
import assert from 'node:assert/strict';
import { test } from 'node:test';
const app = readFileSync(new URL('../crates/amux-dashboard/static/app.js', import.meta.url), 'utf8');
const html = readFileSync(new URL('../crates/amux-dashboard/static/index.html', import.meta.url), 'utf8');
const slice = (name) => { const i = app.indexOf('function ' + name + '('); let d = 0;
  for (let k = app.indexOf('{', i); k < app.length; k++) { if (app[k] === '{') d++; else if (app[k] === '}' && --d === 0) return app.slice(i, k + 1); } };
test('the modal has exactly one groups field', () => {
  const modal = html.slice(html.indexOf('<div id="create-overlay"'), html.indexOf('<div id="wfw-overlay"'));
  assert.equal((modal.match(/<label[^>]*>Groups?\b/g) || []).length, 1);
  assert.equal((modal.match(/id="create-tag-input"/g) || []).length, 1);
  assert.doesNotMatch(html + app, /create-group['"]|create-groups['"]|create-group-list/);
});
test('typed groups become tags: trimmed, lowercased, deduplicated', () => {
  const f = new Function(slice('_createGroupsFrom') + '\nreturn _createGroupsFrom;')();
  assert.deepEqual(f(' Backend, api,backend ,, '), ['backend', 'api']);
  assert.deepEqual(f(''), []);
});
test('submitCreate sends them as tags, once', () => {
  assert.equal((slice('submitCreate').match(/createBody\.tags =/g) || []).length, 1);
});
