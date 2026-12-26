#!/usr/bin/env node
// One header and one footer for every amux.io page. scripts/site-header.html
// and scripts/site-footer.html are the sources; /nav.css styles both; /site.js
// runs the theme picker and must load in <head> so the theme is set before
// first paint. (The footer joined 2026-11-08: "Make sure the header and footer
// is the same for every page"; 426 pages carried 89 different footers.)
//
//   node scripts/site-header.mjs          report pages that drift (exit 1 if any)
//   node scripts/site-header.mjs --fix    rewrite them from the source
//
// /nav.css and /site.js are referenced with ?v=<scripts/site-asset-version.txt>.
// The CDN in front of amux.io keeps those two files for hours, so a header that
// needs new CSS or JS would otherwise reach visitors before its styles do. Bump
// the version whenever nav.css or site.js changes, then run --fix.
//
// The brand layer (since 2026-12-24): every page loads /stage.css last, so it wins
// over the page's own styles, and serves its fonts from amux.io. Content pages
// carry a print from /art/prints/ in a side rail (.rail; site.js adds the table of
// contents). --fix adds all of it, so
// a page copied from an old one comes out on brand. The art, the colors and the
// reasons are in amux-GTM brand/THESIS.md; stage.css is generated there.
//
// Interactive figures (since 2026-12-26): every page carries one animated vector scene
// a visitor can play with. scripts/site-scenes.mjs picks it from the page's subject
// and --fix places it; the check fails a page without one.
//
// The homepage is the one allowed variant: it renders the star count inside
// .nav-stars. Pages in BOOK_A_CALL add a Book a call button before GitHub.
// No page has a Get started button: the owner removed it from every header
// on 2026-12-13 (MSG-149204), matching the homepage.
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { sceneProblem, placeScene } from './site-scenes.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const SITE = path.join(ROOT, 'site');
export const CANONICAL = fs.readFileSync(path.join(ROOT, 'scripts/site-header.html'), 'utf8').trim();
export const FOOTER = fs.readFileSync(path.join(ROOT, 'scripts/site-footer.html'), 'utf8').trim();
// Each page has exactly one <footer>, the site's own.
const FOOTER_RE = /<footer[\s>][\s\S]*?<\/footer>/;
const HEADER_RE = /<header class="site-header">[\s\S]*?<\/header>|<header class="site">[\s\S]*?<\/header>/;
export const ASSET_V = fs.readFileSync(path.join(ROOT, 'scripts/site-asset-version.txt'), 'utf8').trim();
// A page that alone depends on a newer nav.css or site.js moves first, so the
// rest of the site is not rewritten for it. The higher version wins.
export const PAGE_ASSET_V = new Map();
const assetV = rel => { const v = PAGE_ASSET_V.get(rel); return v && v > ASSET_V ? v : ASSET_V; };
const navCss = rel => `<link rel="stylesheet" href="/nav.css?v=${assetV(rel)}">`;
const siteJs = rel => `<script src="/site.js?v=${assetV(rel)}"></script>`;
// Loads after everything else in <head>: see the note on the brand layer above.
export const BRAND_CSS = `<link rel="stylesheet" href="/stage.css?v=${ASSET_V}">`;
const FONT = '<link rel="preload" href="/fonts/ibm-plex-sans.woff2" as="font" type="font/woff2" crossorigin>';
const HOSTED_FONT_RE = /[ \t]*<link[^>]*(?:fonts\.googleapis\.com|fonts\.gstatic\.com)[^>]*>\n?/g;
const BRAND_CSS_RE = /[ \t]*<link rel="stylesheet" href="\/stage\.css[^"]*">\n?/g;

// Which print a section's pages carry. Each family says something about its
// section: comparisons show one lane beside a team, lists show bars in order.
const PRINTS = {
  guides: ['handoff', 'lanes', 'converge', 'hours'], compare: ['versus'], blog: ['lanes', 'sunrise', 'hours', 'converge'],
  glossary: ['dial'], 'use-cases': ['converge', 'handoff'], for: ['hours', 'sunrise'], lists: ['rank'],
  solutions: ['lanes'], features: ['sunrise', 'handoff'],
};
// Single pages with a plain <main>, by name.
const SINGLE_PRINTS = { docs: 'handoff-2', cloud: 'sunrise-1', faq: 'dial-2', security: 'converge-4', 'own-your-data': 'converge-2', press: 'lanes-4', privacy: 'dial-3', terms: 'dial-4' };
const hash = s => [...s].reduce((h, c) => (h * 31 + c.charCodeAt(0)) >>> 0, 7);

/** The print markup a page should carry: a rail, an index banner, or ''. */
export function expectedPrint(rel, html) {
  const [section, slug, file] = rel.split('/');
  const img = (name, w, h, cls) => `<img class="${cls}" src="/art/prints/${name}.svg" width="${w}" height="${h}" alt="">`;
  if (slug === 'index.html' && SINGLE_PRINTS[section] && /<main(?: class="has-rail")?>/.test(html)) return `<aside class="rail"><div class="rail-in">${img(SINGLE_PRINTS[section], 1200, 900, 'rail-print')}</div></aside>`;
  // A page with a product figure, its own <main> class or its own body class has its own layout.
  if (file !== 'index.html' || !PRINTS[section] || !/<main(?: class="has-rail")?>/.test(html) || /<body[^>]+class=/.test(html) || html.includes('<figure class="fig"') || html.includes('<figure class="ix')) return '';
  const fam = PRINTS[section], h = hash(slug);
  return `<aside class="rail"><div class="rail-in">${img(`${fam[h % fam.length]}-${1 + (h >>> 4) % 4}`, 1200, 900, 'rail-print')}</div></aside>`;
}
const PRINT_RE = /[ \t]*(?:<aside class="rail">[\s\S]*?<\/aside>|<img class="idx-print"[^>]*>)\n?/g;

// Pages written for a business buyer, not a developer: their header books a
// call, the one primary button any header carries.
export const BOOK_A_CALL = new Set([
  'concierge/index.html',
  ...['accounting-firms', 'skilled-nursing-facilities', 'healthcare-recruiting', 'dental-practices',
    'merchant-cash-advance', 'property-management', 'home-services', 'law-firms'].map(s => `solutions/${s}/index.html`),
]);
const bookACall = rel => {
  const campaign = rel === 'concierge/index.html' ? 'concierge' : rel.split('/')[1];
  return `<a href="https://calendly.com/mixpeek/brief-chat?utm_source=amux.io&amp;utm_medium=nav&amp;utm_campaign=${campaign}" class="nav-cta nav-cta-primary" target="_blank" rel="noopener">Book a call</a>`;
};

// The homepage header's star count as baked into the page, before site.js
// replaces it with GitHub's live count. Keep equal to site.js STARS_FALLBACK.
export const STARS = '555';

const GH_BUTTON = /\n\s*<a href="https:\/\/github\.com\/mixpeek\/amux"[^>]*class="nav-cta nav-gh"/;

export function expectedHeader(rel) {
  const base = BOOK_A_CALL.has(rel) ? CANONICAL.replace(GH_BUTTON, m => m.replace(/<a /, `${bookACall(rel)}\n      <a `))
    : CANONICAL;
  if (rel !== 'index.html') return base;
  return base
    .replace('<span class="gh-stars" id="gh-stars">★</span>', `<span class="nav-stars">★ <span class="gh-stars">${STARS}</span></span>`);
}

export function pages(dir = SITE) {
  const out = [];
  for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, e.name);
    if (e.isDirectory()) out.push(...pages(p));
    else if (e.name === 'index.html') out.push(path.relative(SITE, p));
  }
  return out.sort();
}

const norm = s => s.replace(/\s+/g, ' ').trim();
const starsOf = s => (s.match(/<span class="gh-stars">(\d+)<\/span>/) || [])[1];

// A page that only redirects (a retired demo pointing at its replacement) is
// never shown, so it carries no header.
export const isRedirect = html => /<meta\s+http-equiv="refresh"/i.test(html);

export function problems(rel, html) {
  const out = [];
  if (isRedirect(html)) return out;
  const m = html.match(HEADER_RE);
  const want = expectedHeader(rel);
  if (!m) out.push('no site header');
  else {
    // the homepage's static star count is a fallback the page script updates
    const got = rel === 'index.html' && starsOf(m[0]) ? m[0].replace(starsOf(m[0]), STARS) : m[0];
    if (norm(got) !== norm(want)) out.push('header differs from scripts/site-header.html');
  }
  const foot = html.match(FOOTER_RE);
  if (!foot) out.push('no site footer');
  else if (norm(foot[0]) !== norm(FOOTER)) out.push('footer differs from scripts/site-footer.html');
  const head = html.split('</head>')[0];
  if (!head.includes('href="/nav.css')) out.push('missing /nav.css in <head>');
  else if (!head.includes(navCss(rel))) out.push(`/nav.css not at ?v=${assetV(rel)}`);
  if (!head.includes('src="/site.js')) out.push('/site.js not loaded in <head>');
  else if ((html.match(/<script[^>]*src="\/site\.js/g) || []).length > 1) out.push('/site.js loaded more than once');
  else if (!head.includes(siteJs(rel))) out.push(`/site.js not at ?v=${assetV(rel)}`);
  if (HOSTED_FONT_RE.test(head)) out.push('loads fonts from Google (they are in /fonts/)');
  HOSTED_FONT_RE.lastIndex = 0;
  const sheets = head.match(/<link rel="stylesheet"[^>]*>|<\/style>/g) || [];
  if (sheets[sheets.length - 1] !== BRAND_CSS) out.push(`/stage.css?v=${ASSET_V} is not the last stylesheet in <head>`);
  const print = expectedPrint(rel, html);
  if (((html.match(PRINT_RE) || [''])[0]).trim() !== print) out.push('print differs from expectedPrint()');
  const scene = sceneProblem(rel, html);
  if (scene) out.push(scene);
  if (/<html[^>]*\sdata-theme=/.test(html)) out.push('<html> hardcodes data-theme (site.js decides)');
  return out;
}

export function fix(rel, html) {
  const m = html.match(HEADER_RE);
  if (m) html = html.replace(m[0], expectedHeader(rel));
  else html = html.replace(/<body([^>]*)>/, `<body$1>\n  ${expectedHeader(rel)}`);
  const foot = html.match(FOOTER_RE);
  if (foot) html = html.replace(foot[0], FOOTER);
  else html = html.replace('</body>', `${FOOTER}\n</body>`);
  html = html.replace(/(<html[^>]*?)\sdata-theme="[^"]*"/, '$1');
  html = html.replace(/[ \t]*<script(?: defer| async)? src="\/site\.js(\?v=[^"]*)?"(?: defer| async)?><\/script>\n?/g, '');
  html = html.replace(/<link rel="stylesheet" href="\/nav\.css(\?v=[^"]*)?">/g, navCss(rel));
  html = html.replace(HOSTED_FONT_RE, '').replace(BRAND_CSS_RE, '').replace(PRINT_RE, '');
  const print = expectedPrint(rel, html);
  if (print) html = html.replace(/<main(?: class="(?:has-rail|idx)")?>/, `<main class="${print.startsWith('<aside') ? 'has-rail' : 'idx'}">\n    ${print}`);
  const add = [];
  if (!html.split('</head>')[0].includes(FONT)) add.push(FONT);
  add.push(siteJs(rel));
  if (!html.split('</head>')[0].includes('href="/nav.css')) add.push(navCss(rel));
  add.push(BRAND_CSS);
  return placeScene(rel, html.replace('</head>', add.map(l => '  ' + l).join('\n') + '\n</head>'));
}

if (import.meta.url === `file://${process.argv[1]}`) {
  const doFix = process.argv.includes('--fix');
  let bad = 0;
  for (const rel of pages()) {
    const file = path.join(SITE, rel);
    let html = fs.readFileSync(file, 'utf8');
    const p = problems(rel, html);
    if (!p.length) continue;
    bad++;
    if (doFix) {
      html = fix(rel, html);
      fs.writeFileSync(file, html);
      const left = problems(rel, html);
      console.log(`${left.length ? 'STILL BAD' : 'fixed'}  ${rel}  (${p.join('; ')})${left.length ? ' -> ' + left.join('; ') : ''}`);
    } else console.log(`${rel}: ${p.join('; ')}`);
  }
  const total = pages().length;
  console.log(`${bad} of ${total} pages ${doFix ? 'rewritten' : 'drift from the standard header or footer'}`);
  if (!doFix && bad) { console.log('fix: node scripts/site-header.mjs --fix'); process.exit(1); }
}
