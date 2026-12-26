// The owner, 2026-12-26: every page's figure is an animated vector a visitor can play with (site/CLAUDE.md).
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';
import { pages, problems, fix, isRedirect } from '../scripts/site-header.mjs';
import { SCENES, sceneFor, sceneProblem, noScene, figure, placeScene } from '../scripts/site-scenes.mjs';

const SITE = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', 'site');
const read = p => fs.readFileSync(path.join(SITE, p), 'utf8');
const shown = pages().filter(rel => !isRedirect(read(rel)));

test('every page has a figure to play with, and only listed pages go without', () => {
  const withFigure = shown.filter(rel => /<figure class="vx[^>]*data-scene=/.test(read(rel)));
  assert.ok(withFigure.length > 450, `only ${withFigure.length} pages have a figure`);
  assert.deepEqual(shown.filter(rel => !withFigure.includes(rel) && !noScene(rel)), []);
  for (const rel of ['index.html', 'concierge/index.html', 'solutions/law-firms/index.html', 'guides/index.html', 'compare/index.html']) assert.ok(withFigure.includes(rel), rel);
});

test('no page has the old HTML figures, and each automatic figure appears once', () => {
  for (const rel of shown) {
    const html = read(rel);
    assert.ok(!/<figure class="ix|data-ix=/.test(html), `${rel}: a figure built from HTML`);
    assert.ok((html.match(/data-auto>/g) || []).length <= 1, `${rel}: placed twice`);
  }
});

test('the checker catches a page without a figure and --fix places one', () => {
  const rel = 'guides/claude-code-rate-limits/index.html', html = read(rel).replace(/[ \t]*<figure class="vx"[\s\S]*?<\/figure>\n?/, '');
  assert.ok(problems(rel, html).some(p => p.includes('no interactive figure')), problems(rel, html).join());
  const fixed = fix(rel, html);
  assert.deepEqual(problems(rel, fixed), []);
  assert.ok(fixed.indexOf('data-scene="limit"') > fixed.indexOf('<h1') && fixed.indexOf('data-scene="limit"') < fixed.indexOf('<h2'), 'after the opening, before the first section');
  assert.equal(placeScene(rel, fixed), fixed, 'placing twice changes nothing');
});

// The first version cut a <ul in half on four index pages (land review, 2026-12-26).
test('a figure sits between tags and never inside one, whatever follows the opening paragraph', () => {
  for (const rel of shown) {
    const html = read(rel);
    for (const m of html.matchAll(/<figure class="vx[\s\S]*?<\/figure>/g)) {
      assert.equal(html.slice(0, m.index).trimEnd().slice(-1), '>', `${rel}: text or half a tag before the figure`);
      assert.equal(html.slice(m.index + m[0].length).trimStart()[0], '<', `${rel}: text or half a tag after the figure`);
    }
  }
  const page = gap => `<head>\n</head><main class="idx"><h1>Blog</h1><p class="subtitle">x</p>${gap}<ul style="a"><li>one</li></ul></main><footer></footer>`;
  for (const gap of ['', '\n']) {
    const out = placeScene('blog/index.html', page(gap));
    assert.ok(out.includes('<ul style="a"><li>one</li></ul>') && out.includes('<p class="subtitle">x</p>\n'), `after ${JSON.stringify(gap)}`);
    assert.equal(placeScene('blog/index.html', out), out, 'placing twice changes nothing');
  }
});

test('a figure placed by hand is left alone, and an unknown scene is refused', () => {
  const rel = 'guides/claude-code-rate-limits/index.html', own = read(rel).replace(/<figure class="vx"[\s\S]*?<\/figure>/, figure('relay', 'ops'));
  assert.equal(sceneProblem(rel, own), '');
  assert.equal(placeScene(rel, own), own);
  assert.match(sceneProblem(rel, own.replace('data-scene="relay"', 'data-scene="nope"')), /unknown scene "nope"/);
});

test('comparison pages never show one agent beside a team', () => {
  for (const rel of shown.filter(r => r.startsWith('compare/'))) { assert.notEqual(sceneFor(rel).scene, 'versus', rel); assert.ok(!read(rel).includes('data-scene="versus"'), rel); }
});

// drawn only where there is room for them
const WIDE_ONLY = new Set(['slot-log']);

test('every scene has a player and both drawings, with the parts the player looks up', () => {
  const js = read('ix/scenes.js');
  for (const name of Object.keys(SCENES)) {
    const start = js.indexOf(`SCENES.${name} = function`); assert.ok(start > 0, `${name}: no player`);
    const body = js.slice(start, js.indexOf('\n  };', start));
    for (const board of ['wide', 'tall']) {
      const svg = read(`ix/art/${name}-${board}.svg`), parts = new Set([...svg.matchAll(/data-n="([^"]+)"/g)].map(m => m[1]));
      assert.ok(svg.includes(board === 'wide' ? 'viewBox="0 0 1000 560"' : 'viewBox="0 0 400 420"'), `${name}-${board}: artboard size`);
      const need = [...body.matchAll(/s\.(?:q|box|bar|pill)\('([a-z0-9-]+)'/g)].map(m => m[1]).filter(n => !/-$|^text-/.test(n));
      assert.ok(need.length, `${name}: found no parts to check`);
      for (const n of need) if (board === 'wide' || !WIDE_ONLY.has(n)) assert.ok(parts.has(n), `${name}-${board}.svg has no part "${n}"`);
    }
  }
});

test('every topic a page names exists, and has words for a whole scene', () => {
  const box = { window: {} }; vm.runInNewContext(read('ix/topics.js'), box); const topics = box.window.IX_TOPICS;
  for (const rel of shown) for (const m of read(rel).matchAll(/data-topic="([^"]*)"/g)) assert.ok(topics[m[1]], `${rel}: no topic "${m[1]}"`);
  for (const [k, t] of Object.entries(topics)) {
    if (t.workers) assert.equal(t.workers.length, 6, k);
    if (t.jobs) assert.equal(t.jobs.length, 12, k);
    for (const a of t.asks || []) assert.ok(a.who && a.q && a.yes && a.no && a.done, `${k}: ${a.q}`);
  }
});
