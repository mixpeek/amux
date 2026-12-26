#!/usr/bin/env node
// The self-hosted and Cloud table, written into the homepage, /cloud/, /start/ and the README from one sheet.
//
// Edit assets/tables/self-hosted-and-cloud.xlsx in GridCraft, save it as .csv beside it too, then run
// `node scripts/site-tables.mjs --fix`. tests/site-tables.test.mjs fails while a copy differs from the sheet.
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const CSV = 'assets/tables/self-hosted-and-cloud.csv';
export const TARGETS = ['README.md', 'site/index.html', 'site/cloud/index.html', 'site/start/index.html'];
const START = '<!-- table:self-hosted-and-cloud -->', END = '<!-- /table -->';
const read = rel => fs.readFileSync(path.join(ROOT, rel), 'utf8');

export function parse(csv) {
  return csv.replace(/^\uFEFF/, '').trim().split(/\r?\n/).map(line =>
    [...line.matchAll(/(?:^|,)(?:"((?:[^"]|"")*)"|([^,]*))/g)].map(m => (m[1] ?? m[2]).replace(/""/g, '"')));
}
const esc = s => s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');

export function html([head, ...rows]) {
  return `<table class="cmp">
<thead><tr>${head.map(h => `<th scope="col">${esc(h)}</th>`).join('')}</tr></thead>
<tbody>
${rows.map(([k, ...v]) => `<tr><th scope="row">${esc(k)}</th>${v.map(c => `<td>${esc(c)}</td>`).join('')}</tr>`).join('\n')}
</tbody>
</table>`;
}
export function markdown([head, ...rows]) {
  const row = cells => `| ${cells.map(c => c.replace(/\|/g, '\\|')).join(' | ')} |`;
  return ['', row(head), `|${'---|'.repeat(head.length)}`, ...rows.map(([k, ...v]) => row([`**${k}**`, ...v])), ''].join('\n');
}
export function expected(rel, text = read(rel)) {
  const a = text.indexOf(START), b = text.indexOf(END, a);
  if (a < 0 || b < 0) throw new Error(`${rel}: no ${START} ... ${END}`);
  const rows = parse(read(CSV));
  return text.slice(0, a + START.length) + '\n' + (rel.endsWith('.md') ? markdown(rows) : html(rows)) + '\n' + text.slice(b);
}
export const stale = () => TARGETS.filter(rel => expected(rel) !== read(rel));

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const out = stale();
  if (process.argv.includes('--fix')) for (const rel of out) fs.writeFileSync(path.join(ROOT, rel), expected(rel));
  else if (out.length) process.exitCode = 1;
  console.log(`${out.length} of ${TARGETS.length} copies ${process.argv.includes('--fix') ? 'updated' : 'differ from the sheet'}${out.length ? ': ' + out.join(', ') : ''}`);
}

// scratch
