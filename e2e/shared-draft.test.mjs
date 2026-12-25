// The shared draft's own rules, on the shipped code: the one change between two
// texts, and what happens when two devices meet after both were edited.
import {test} from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';

const source = fs.readFileSync('crates/amux-dashboard/static/app.js', 'utf8');
const code = source.slice(source.indexOf('function _textSplice('), source.indexOf('function _draftRoomDrop('));
const {splice, merge} = vm.runInNewContext(code + '\n({splice:_textSplice, merge:_draftMerge})');
const put = (a, c) => c ? a.slice(0, c.at) + c.ins + a.slice(c.at + c.del) : a;

test('a splice always rebuilds the new text and never cuts a character in half', () => {
  const parts = ['a', 'b', ' ', '😀', '😁', '🚀', 'é'];
  let seed = 7;
  const rnd = n => (seed = (seed * 1103515245 + 12345) % 2147483648) % n;
  for (let i = 0; i < 20000; i++) {
    const make = () => Array.from({length: rnd(7)}, () => parts[rnd(parts.length)]).join('');
    const a = make(), b = make(), c = splice(a, b);
    assert.equal(put(a, c), b);
    if (c) for (const s of [c.ins, a.slice(c.at, c.at + c.del)]) assert.ok(s.isWellFormed(), JSON.stringify([a, b, c]));
  }
});

test('the side that changed wins, and two edits are both kept', () => {
  assert.equal(merge('', 'typed offline', ''), 'typed offline');
  assert.equal(merge('hello', 'hello', ''), '', 'sent from another device');
  assert.equal(merge('hello', '', 'hello'), '', 'cleared here');
  assert.equal(merge('', '', 'from the laptop'), 'from the laptop');
  assert.equal(merge('fix the login page', 'please fix the login page', 'fix the login page today'), 'please fix the login page today');
  assert.equal(merge('', 'phone', 'laptop'), 'laptop\nphone');
  assert.equal(merge('a', 'a longer', 'a longer one'), 'a longer one', 'one already holds the other');
});
