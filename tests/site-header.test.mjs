// Every amux.io page carries the one standard header (scripts/site-header.html),
// loads /nav.css, and runs /site.js in <head> so the theme is set before paint.
// A page rebuilt from an old copy of the header fails here, with the fix command.
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { pages, problems, fix, expectedHeader, CANONICAL, BOOK_A_CALL } from '../scripts/site-header.mjs';
import './site-scenes.test.mjs'; // the interactive figure on every page; CI runs this file
import './site-mini.test.mjs'; // the small working amux in the homepage hero
import './site-tables.test.mjs'; // one table on the homepage, /cloud/, /start/ and in the README

const SITE = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', 'site');

test('every page has the standard header, nav.css and site.js in <head>', () => {
  const all = pages();
  assert.ok(all.length > 300, `expected the whole site, found ${all.length} pages`);
  const bad = all.map(rel => [rel, problems(rel, fs.readFileSync(path.join(SITE, rel), 'utf8'))]).filter(([, p]) => p.length);
  assert.deepEqual(bad.map(([rel, p]) => `${rel}: ${p.join('; ')}`), [], 'run: node scripts/site-header.mjs --fix');
});

test('the header has the theme picker and GitHub, and no Get started', () => {
  for (const s of ['class="theme-btn"', 'data-theme-set="system"', 'data-theme-set="light"', 'data-theme-set="dark"', 'github.com/mixpeek/amux'])
    assert.ok(CANONICAL.includes(s), s);
  // The owner, 2026-12-13 (MSG-149204): no page's header has Get started, as on the homepage.
  const withGet = pages().filter(rel => (fs.readFileSync(path.join(SITE, rel), 'utf8').match(/<header class="site-header">[\s\S]*?<\/header>/) || [''])[0].includes('>Get started</a>'));
  assert.deepEqual(withGet, [], 'pages whose header still has Get started');
});

test('the checker catches an old header and --fix repairs it', () => {
  const old = `<!DOCTYPE html><html lang="en" data-theme="dark"><head><link rel="stylesheet" href="/style.css"></head><body>
<header class="site-header"><a class="logo" href="/">amux</a><nav><a href="/docs/">docs</a><a href="https://apps.apple.com/x" class="nav-cta">iOS app</a></nav></header><main></main><script src="/site.js"></script></body></html>`;
  const p = problems('walkthrough/index.html', old);
  assert.ok(p.some(x => x.includes('header differs')), p.join());
  assert.ok(p.some(x => x.includes('nav.css')), p.join());
  assert.ok(p.some(x => x.includes('site.js')), p.join());
  assert.ok(p.some(x => x.includes('data-theme')), p.join());
  const fixed = fix('walkthrough/index.html', old);
  assert.deepEqual(problems('walkthrough/index.html', fixed), []);
  assert.ok(fixed.includes(expectedHeader('walkthrough/index.html')));
});

test('a redirect-only page needs no header, and a page that merely mentions refresh still does', () => {
  const stub = `<!DOCTYPE html><html><head><meta http-equiv="refresh" content="0; url=/demos/messages/"></head><body><p>moved</p></body></html>`;
  assert.deepEqual(problems('demos/old/index.html', stub), []);
  const page = `<!DOCTYPE html><html><head></head><body><p>http-equiv="refresh" is how a stub redirects</p></body></html>`;
  assert.ok(problems('demos/old/index.html', page).length > 0);
});

test('the baked star count is one number: the header generator and site.js agree', async () => {
  const { STARS } = await import('../scripts/site-header.mjs');
  const js = fs.readFileSync(path.join(SITE, 'site.js'), 'utf8');
  const fallback = (js.match(/var STARS_FALLBACK = (\d+);/) || [])[1];
  assert.equal(fallback, STARS, 'scripts/site-header.mjs STARS and site.js STARS_FALLBACK');
  const home = fs.readFileSync(path.join(SITE, 'index.html'), 'utf8');
  for (const n of home.match(/class="(?:count )?gh-stars">(\d+)</g) || []) assert.ok(n.includes(`>${STARS}<`), n);
});

// Doron, 2026-12-06: a property manager clicking the nav landed on the install
// steps, and both page buttons went to /concierge/ (five of six to its top, not
// the booking). Each industry page now books the call itself and offers email.
test('industry pages book a call from the nav and both page buttons, and offer email', () => {
  const industries = [...BOOK_A_CALL].filter(rel => rel.startsWith('solutions/'));
  assert.equal(industries.length, 8);
  for (const rel of [...BOOK_A_CALL]) {
    const html = fs.readFileSync(path.join(SITE, rel), 'utf8');
    const head = html.match(/<header class="site-header">[\s\S]*?<\/header>/)[0];
    assert.ok(!head.includes('href="/#get"'), `${rel}: nav still sends a buyer to the install steps`);
    assert.ok(head.includes('>Book a call</a>'), `${rel}: nav has no Book a call`);
  }
  for (const rel of industries) {
    const html = fs.readFileSync(path.join(SITE, rel), 'utf8');
    const slug = rel.split('/')[1];
    const btns = [...html.matchAll(/<a class="sol-btn" href="([^"]+)"/g)].map(m => m[1]);
    assert.equal(btns.length, 2, `${rel}: expected the top and end buttons`);
    for (const b of btns) assert.ok(b.startsWith('https://calendly.com/mixpeek/brief-chat?') && b.includes(`utm_campaign=${slug}`), `${rel}: ${b}`);
    assert.equal((html.match(/class="sol-alt">Or email <a href="mailto:hello@amux\.io/g) || []).length, 2, `${rel}: email option missing`);
  }
  const concierge = fs.readFileSync(path.join(SITE, 'concierge/index.html'), 'utf8');
  assert.ok(/Prefer email\? <a href="mailto:hello@amux\.io/.test(concierge), 'concierge: "Prefer email?" must be an email link');
});

// Doron, 2026-12-07: a visitor clicked from property management to skilled
// nursing inside a chat app's browser and its share kept the first link. Each
// industry page has its own Share this page button (site/solutions/share.js).
test('industry pages share the page on screen, by its canonical address', () => {
  const js = fs.readFileSync(path.join(SITE, 'solutions/share.js'), 'utf8');
  assert.ok(/rel="canonical"/.test(js) && /navigator\.share\(\{[^}]*url: url/.test(js), 'share.js must share the canonical url');
  for (const rel of [...BOOK_A_CALL].filter(r => r.startsWith('solutions/'))) {
    const html = fs.readFileSync(path.join(SITE, rel), 'utf8');
    assert.ok(html.includes('data-share>Share this page</button>'), `${rel}: no Share this page button`);
    assert.ok(html.includes('<script src="/solutions/share.js'), `${rel}: share.js not loaded`);
    assert.ok(html.includes(`<link rel="canonical" href="https://amux.io/${rel.replace('index.html', '')}">`), `${rel}: canonical is not this page`);
  }
});

// The owner, 2026-12-07: "fix all preview images across every page". Every
// indexable page has its own card (scripts/og-cards.py --check), and business
// pages are tagged with their software, not the coding agents or the old
// shared concierge card ("Dental, Skilled nursing, HIPAA-compliant").
test('every page has its own preview card, and business cards name their software', async () => {
  const { execFileSync } = await import('node:child_process');
  const ROOT = path.resolve(SITE, '..');
  const out = execFileSync('python3', ['scripts/og-cards.py', '--check'], { cwd: ROOT, encoding: 'utf8' });
  assert.match(out, /^0 page\(s\) without their own card$/m, out);
  const tags = rel => JSON.parse(execFileSync('python3', ['-c',
    `import json,runpy,sys; m=runpy.run_path('scripts/og-cards.py', run_name='t'); print(json.dumps(m['tags_for'](sys.argv[1], open('site'+sys.argv[1]+'index.html').read())))`, rel],
    { cwd: ROOT, encoding: 'utf8' }));
  assert.deepEqual(tags('/solutions/property-management/'), ['Yardi', 'AppFolio', 'Rent Manager']);
  assert.deepEqual(tags('/concierge/'), ['Done for you', 'Your own logins', 'You approve']);
  assert.deepEqual(tags('/guides/'), ['Claude Code', 'Codex', 'Gemini CLI']);
  const shared = pages().filter(rel => fs.readFileSync(path.join(SITE, rel), 'utf8').includes('/concierge/og-concierge.png'));
  assert.deepEqual(shared, [], 'pages still sharing the old concierge card');
});
