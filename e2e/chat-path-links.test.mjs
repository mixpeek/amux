// File paths in a chat reply open like peek's (owner, 2026-10-07, AMUX-5670):
// the same linkifier, including `~/` paths inside inline code.
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';
const source = fs.readFileSync(new URL('../crates/amux-dashboard/static/app.js', import.meta.url), 'utf8');
const fn = name => {
  const i = source.indexOf('function ' + name + '('); let d = 0;
  for (let k = source.indexOf('{', i); k < source.length; k++) { if (source[k] === '{') d++; else if (source[k] === '}' && --d === 0) return source.slice(i, k + 1); }
};
const ctx = vm.createContext({ location: { origin: 'https://h', pathname: '/' } });
vm.runInContext("var peekSessionDir = '/Users/owner/Dev/amux';"
  + "function esc(s){return String(s).replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;').replace(/\"/g,'&quot;');}"
  + "function escJs(s){return String(s).replace(/\\\\/g,'\\\\\\\\').replace(/'/g,\"\\\\'\");}", ctx);
vm.runInContext('var _outputHrefCache = new Map();', ctx);
for (const n of ['_isOutputFolderPath', '_resolveOutputPath', '_encodeHashPath', '_outputFileHref', '_outputFileLink', '_linkifyPaths', '_wkNameRegex', '_linkifyWorkerNames', '_linkifyCardIds', '_chatLinkify']) vm.runInContext(fn(n), ctx);
// A linked path is an <a> that opens through _openLinkedPath (2026-11-21: a
// real link, so a middle click opens a tab). The path it opens is data-path.
const links = h => [...h.matchAll(/<a class="(?:file|md)-link"([^>]*)onclick="_openLinkedPath\(this,event\)">/g)].map(m => m[1]);
const opens = h => links(h).map(a => (a.match(/data-path="([^"]+)"/) || [])[1]);
const hrefOf = h => links(h).map(a => (a.match(/href="([^"]+)"/) || [])[1]);

test('a ~/ path in inline code is a link, and is not joined onto the cwd', () => {
  const h = ctx._chatLinkify('found <code>~/.amux/server.env</code> with 51 lines');
  assert.deepEqual(opens(h), ['~/.amux/server.env']);
  assert.equal(ctx._resolveOutputPath('~/.amux/server.env'), '~/.amux/server.env');
  assert.deepEqual(hrefOf(h), ['https://h/#path=~/.amux/server.env']);
});
test('a board card id in a chat reply is a link, and one inside a path is left to the path', () => {
  vm.runInContext("var boardItems = [{ id: 'AMUX-12' }];", ctx);
  try {
    assert.match(ctx._chatLinkify('see AMUX-99 for it'), /<a href="#issue=AMUX-99" class="card-id-link"/);
    const h = ctx._chatLinkify('<code>/Users/owner/Dev/amux/AMUX-12/notes.md</code>');
    assert.equal(links(h).length, 1);
    assert.doesNotMatch(h, /card-id-link/);
  } finally { vm.runInContext('boardItems = [];', ctx); }
});
test('an absolute path in inline code is a link', () => {
  assert.deepEqual(opens(ctx._chatLinkify('<code>/Users/owner/.amux/server.env</code>')), ['/Users/owner/.amux/server.env']);
});
test('the four chat render sites go through the linkifier', () => {
  const chat = source.slice(source.indexOf('function _chatBubble('), source.indexOf('function _chatRender('))
    // Through the end of _chatPaintLive, not a fixed character count: a fixed
    // window failed when code above the last site pushed it 33 characters out.
    + source.slice(source.indexOf('function _chatRender('), source.indexOf('\nfunction ', source.indexOf('function _chatPaintLive(') + 10));
  assert.equal((chat.match(/_chatMarkdown\(/g) || []).length, 4);
  assert.equal((chat.match(/[^(]renderMarkdown\(/g) || []).length, 0, 'no chat site renders markdown without it');
});


test('Chat uses the worker cwd for Markdown files and binds delegated viewer clicks', () => {
  const markdown = fn('_chatMarkdown');
  assert.match(markdown, /peekSessionDir/);
  assert.match(markdown, /renderMarkdown\(text, base\)/);
  const render = source.slice(source.indexOf('function _chatRender('), source.indexOf('function _chatRender(') + 400);
  assert.match(render, /_bindMdFileLinks\(body\)/);
});

// A folder in a chat reply links too, to the Files view (owner, 2026-12-05).
test('a folder path in a chat reply is a folder link; a slashless one outside a home root is not', () => {
  const h = ctx._chatLinkify('<p>Saved to <code>/Users/javan/Repos/marketplace/designs/2026-12-05-app-v2/screenshots/</code>.</p>');
  assert.deepEqual(opens(h), ['/Users/javan/Repos/marketplace/designs/2026-12-05-app-v2/screenshots/']);
  assert.match(h, /data-dir="1"/);
  // The link's address is the folder, without the trailing slash.
  assert.deepEqual(hrefOf(h), ['https://h/#path=/Users/javan/Repos/marketplace/designs/2026-12-05-app-v2/screenshots']);
  assert.deepEqual(opens(ctx._chatLinkify('<p>see ~/Downloads/shots and /api/sessions here</p>')), ['~/Downloads/shots']);
});
