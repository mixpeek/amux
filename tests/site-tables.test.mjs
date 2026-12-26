// The self-hosted and Cloud table reads the same on the homepage, /cloud/, /start/ and in the README.
import test from 'node:test';
import assert from 'node:assert/strict';
import { parse, html, markdown, stale } from '../scripts/site-tables.mjs';

test('every copy of the table matches the sheet', () => {
  assert.deepEqual(stale(), [], 'run: node scripts/site-tables.mjs --fix');
});
test('quoted cells, commas and markup survive', () => {
  const rows = parse('A,B,C\n"x, y","say ""hi""",<b>|\n');
  assert.deepEqual(rows, [['A', 'B', 'C'], ['x, y', 'say "hi"', '<b>|']]);
  assert.ok(html(rows).includes('<td>&lt;b&gt;|</td>'));
  assert.ok(markdown(rows).includes('| **x, y** | say "hi" | <b>\\| |'));
  for (const head of [['A', 'B'], ['A', 'B', 'C', 'D']]) assert.ok(markdown([head]).includes(`\n|${head.map(() => '---|').join('')}\n`));
});

// scratch
