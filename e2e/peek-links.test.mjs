// Links in worker output render clickable, including across syntax colours.
// Asked by tubescience-parity for the owner, 2026-09-24.
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';
const source = fs.readFileSync(new URL('../crates/amux-dashboard/static/app.js', import.meta.url), 'utf8');
const slice = (a, b) => source.slice(source.indexOf(a), source.indexOf(b, source.indexOf(a)));
const ctx = vm.createContext({ location: { origin: 'https://h', port: '8824' }, _osc8Resolve: (h) => h });
vm.runInContext("var peekSessionDir = '/Users/owner/Dev/mixpeek/customers/tubescience/';", ctx);
vm.runInContext(slice('function rewriteLocalhostUrls(', '// ═══════ PEEK MODE'), ctx);
{ const a = source.indexOf('const _LINK_TLDS'); const f = source.indexOf('function ansiToHtml(', a);
  vm.runInContext(source.slice(a, source.indexOf('\n}\n', f) + 3), ctx); }
const html = t => ctx.ansiToHtml(t);
const hrefs = h => [...h.matchAll(/href="([^"]+)"/g)].map(m => m[1]);
const paths = h => [...h.matchAll(/data-path="([^"]+)"/g)].map(m => m[1]);
const C = n => `\x1b[38;2;${n};1;1m`;

test('a URL split across colour codes is still one link target', () => {
  const h = html(`see ${C(1)}https://flawless-${C(2)}footage.ts.app/${C(3)}flow?x=1\x1b[0m now`);
  const hs = hrefs(h);
  assert.ok(hs.length >= 1 && hs.every(x => x === 'https://flawless-footage.ts.app/flow?x=1'), JSON.stringify(hs));
  assert.equal(h.replace(/<[^>]+>/g, ''), 'see https://flawless-footage.ts.app/flow?x=1 now');
});
test('a bare domain on a real TLD links; an email does not', () => {
  const h = html('Captured on production `flawless-footage.ts.app` as `owner.mixpeek@tubescience.com`');
  assert.deepEqual(hrefs(h), ['https://flawless-footage.ts.app']);
});
test('repo-relative paths and file:line refs link', () => {
  const h = html('wrote customers/tubescience/parity/ff-capture/2026-09-24-FLAWLESS-FOOTAGE-FLOW-MAP.md and crates/amux-server/src/api/vault.rs:212 plus ./e2e/x.mjs');
  assert.deepEqual(paths(h), ['customers/tubescience/parity/ff-capture/2026-09-24-FLAWLESS-FOOTAGE-FLOW-MAP.md',
    'crates/amux-server/src/api/vault.rs:212', './e2e/x.mjs']);
});
test('a path coloured in pieces still links whole', () => {
  const h = html(`${C(1)}customers/${C(2)}tubescience/parity/${C(3)}MAP.md\x1b[0m`);
  const ps = paths(h);
  assert.ok(ps.length >= 1 && ps.every(p => p === 'customers/tubescience/parity/MAP.md'), JSON.stringify(ps));
});
test('an @-mention links the path without the @', () => {
  assert.deepEqual(paths(html('look at @/Users/owner/.amux/uploads/e88f-image.png please')), ['/Users/owner/.amux/uploads/e88f-image.png']);
});
test('the tail of a hard-wrapped path is not a link of its own', () => {
  assert.deepEqual(paths(html('saved to /private/tmp/claude-5\n01/scratch/out.txt')), []);
});
test('with no known worker directory, a relative path stays plain', () => {
  vm.runInContext("peekSessionDir = '';", ctx);
  assert.deepEqual(paths(html('see a/b/c.md')), []);
  vm.runInContext("peekSessionDir = '/Users/owner/Dev/mixpeek/customers/tubescience/';", ctx);
});
test('absolute paths keep working', () => {
  assert.deepEqual(paths(html('open /Users/owner/Dev/amux/README.md:3 please')), ['/Users/owner/Dev/amux/README.md:3']);
});
test('no false links', () => {
  const h = html('app.js and items.json, and/or e.g. v1.2.3 then 3.14 or x/y without ext');
  assert.deepEqual(hrefs(h), []);
  assert.deepEqual(paths(h), []);
});
test('no false links from real tubescience-parity output (click test 2026-09-24)', () => {
  const h = html('UA Mozilla/5.0 Chrome/153.0.8010.54 via /usr/local/Cellar/git/2.39.0 and /Users/owner/.nvm/versions/node/v22.22.0 took 70s/json.loads(raw) in Google Chrome.app/Contents asyncio.run(main()) and http://127.0.0.1:$PORT\\');
  assert.deepEqual(paths(h), [], JSON.stringify(paths(h)));
  assert.deepEqual(hrefs(h), [], JSON.stringify(hrefs(h)));
});
test('elided and home paths still link', () => {
  assert.deepEqual(paths(html('see ff-capture/...FLOW-MAP.md and .../2026-09-24-FLAWLESS-FOOTAGE-FLOW-MAP.md and ~/.amux/github-app/get-token.sh')),
    ['ff-capture/...FLOW-MAP.md', '.../2026-09-24-FLAWLESS-FOOTAGE-FLOW-MAP.md', '~/.amux/github-app/get-token.sh']);
});
test('a wrapped URL tail is not a separate domain', () => {
  assert.deepEqual(hrefs(html('https://api.flawles\ns.tech/rest/v1/x')), ['https://api.flawles']);
});
test('text and escaping are preserved', () => {
  const h = html('a <b> & https://x.com/?q=<1>');
  assert.equal(h.replace(/<[^>]+>/g, ''), 'a &lt;b&gt; &amp; https://x.com/?q=&lt;1&gt;'.replace('&lt;1&gt;', '&lt;1&gt;'));
});
// A folder in worker output links too (owner, 2026-12-05): the answer named
// ".../screenshots/" and it was plain text.
const dirs = h => [...h.matchAll(/data-path="([^"]+)"[^>]*data-dir="1"/g)].map(m => m[1]);
test('a folder path in output is a folder link', () => {
  const h = html('Screenshots are in "/Users/javan/Repos/marketplace/designs/2026-12-05-app-v2/screenshots/" now');
  assert.deepEqual(dirs(h), ['/Users/javan/Repos/marketplace/designs/2026-12-05-app-v2/screenshots/']);
  // Under a home root the slash is optional; elsewhere it is needed.
  assert.deepEqual(dirs(html('cd /Users/javan/Dev/amux, then ~/Downloads/shots and /var/log/')), ['/Users/javan/Dev/amux', '~/Downloads/shots', '/var/log/']);
  assert.deepEqual(paths(html('GET /api/fs/resolve and /dev/null and /Users/')), []);
  // A file is still a file, not a folder.
  const f = html('see /Users/javan/x/shot.png');
  assert.deepEqual(paths(f), ['/Users/javan/x/shot.png']);
  assert.deepEqual(dirs(f), []);
});

// Owner, 2026-12-18: the answer should be a link to the local notebook file, and
// that file's folder has a space in its name.
test('a path with spaces is one link when its ends are certain', () => {
  const N = '/Users/owner/Learn/Audio/Stoic philosophy/notebook.md';
  for (const t of [N, '  ' + N, '- ' + N, '⏺ ' + N, 'saved in `' + N + '`, next to', 'a\n' + N + '\nb']) assert.deepEqual(paths(html(t)), [N], t);
  assert.deepEqual(paths(html('/Users/owner/Audio/Heraclitus on Flux Strife and Fate.mp3')), ['/Users/owner/Audio/Heraclitus on Flux Strife and Fate.mp3']);
  // Commands and prose on a line of their own are not one path.
  assert.deepEqual(paths(html('/Users/owner/a/x.sh --out b/c.md')).filter(p => p.includes(' ')), []);
  assert.deepEqual(paths(html('/Users/owner/a/x.md and /Users/owner/b/y.md')), ['/Users/owner/a/x.md', '/Users/owner/b/y.md']);
  assert.deepEqual(paths(html('/Users/owner/bin/tool notes.txt')).filter(p => p.includes(' ')), []);
});
