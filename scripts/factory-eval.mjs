#!/usr/bin/env node
// The knowledge-factory UX eval (docs/design/knowledge-factory-ux.md,
// "How we will know it worked"; owner, 2026-12-16: "use the top use cases on
// sandbox.amux.io as the eval ... each UX change should be checked by running
// those use cases end to end and showing they got simpler").
//
// For each job in a PRIVATE config (default ~/.amux/factory-evals.json: the
// server, and per job its factory name, what the person came to do, the
// worker and the folder path to the result; customer names stay there, never
// here), it walks today's route from the home screen to the result, the way a
// newcomer does: find the worker, open it, open its files, walk the folders,
// open the result. On every screen it measures what the person faces:
//
//   clicks       navigations from home to the result
//   screens      distinct screens passed through
//   controls     visible buttons, inputs and links, summed over the route
//   jargon       developer terms visible on the route (YOLO, branch, path ...)
//   one_place    is there one screen that shows the result and what needs
//                the person for this job (the factory page the doc proposes)
//
// Read-only: it opens screens and reads them; it never types into a worker,
// approves, sends or changes anything. Usage:
//
//   node scripts/factory-eval.mjs [--config <file>] [--cookies <netscape jar>] [--out <json>]
//
// A run prints one row per job and a total; --out saves the JSON so a later
// run can be compared against it (--baseline <json> prints the deltas).
import { chromium } from 'playwright';
import { readFileSync, writeFileSync, existsSync } from 'fs';
import { homedir } from 'os';

const arg = (k, d) => { const i = process.argv.indexOf(k); return i > 0 ? process.argv[i + 1] : d; };
const cfg = JSON.parse(readFileSync(arg('--config', homedir() + '/.amux/factory-evals.json'), 'utf8'));
const jarPath = arg('--cookies', homedir() + '/.amux/tmp/amux-app/sb.jar');
const base = cfg.server.replace(/\/$/, '');

// Words a non-technical person should not have to read to get a result.
const JARGON = ['YOLO', 'INFERRED', 'CARDLESS', 'ISOLATED', 'BACKGROUND JOB', 'CLAUDE-', 'GPT-', '⎇', 'main', '/home/',
  'asks open', 'sched', 'doing', 'worktree', 'Terminal', 'Steering', 'Transcript', 'Commits', 'Shell', 'Logs', 'CLAUDE.md',
  '.py', '.sh', '.json', '__pycache__', 'token', 'env'];

function cookiesFromJar(path, host) {
  if (!existsSync(path)) return [];
  return readFileSync(path, 'utf8').split('\n').filter(l => l && (!l.startsWith('#') || l.startsWith('#HttpOnly_'))).map(l => {
    const f = l.replace(/^#HttpOnly_/, '').split('\t');
    if (f.length < 7) return null;
    return { name: f[5], value: f[6], domain: f[0].replace(/^\./, ''), path: f[2], secure: f[3] === 'TRUE', httpOnly: l.startsWith('#HttpOnly_') };
  }).filter(c => c && host.endsWith(c.domain));
}

async function measure(page) {
  return page.evaluate((jargon) => {
    const vis = el => { const r = el.getBoundingClientRect(); const s = getComputedStyle(el); return r.width > 0 && r.height > 0 && r.bottom > 0 && r.top < innerHeight && s.visibility !== 'hidden' && s.display !== 'none'; };
    const controls = [...document.querySelectorAll('button, a[href], input, select, textarea, [role=button], [onclick]')].filter(vis).length;
    const text = document.body.innerText || '';
    const hits = jargon.reduce((n, w) => n + (text.split(w).length - 1), 0);
    return { controls, jargon: hits };
  }, JARGON);
}

const browser = await chromium.launch();
const ctx = await browser.newContext({ ignoreHTTPSErrors: true, viewport: { width: 1440, height: 900 } });
await ctx.addCookies(cookiesFromJar(jarPath, new URL(base).hostname).map(c => ({ ...c, url: undefined })));
const page = await ctx.newPage();
const results = [];
for (const job of cfg.jobs) {
  const route = [];
  const step = async (label) => { await page.waitForTimeout(2500); route.push({ label, ...(await measure(page)) }); };
  await page.goto(base + '/#view=workers');
  await page.waitForFunction(() => typeof window.openPeek === 'function', null, { timeout: 30000 });
  await step('home');
  // Finding the worker: a newcomer scrolls the cards (or searches); count the
  // cards ahead of it as the cost of finding it.
  const ahead = await page.evaluate(n => { const cards = [...document.querySelectorAll('[data-session]')].map(e => e.dataset.session); const i = cards.indexOf(n); return i < 0 ? cards.length : i; }, job.worker);
  await page.evaluate(n => window.openPeek(n), job.worker);
  await step('worker');
  await page.evaluate(n => window._browseWorkerFiles(n, 'eval'), job.worker);
  await step('files');
  let clicks = 3; // open the worker, open Files, then each folder below
  let dir = job.path[0];
  for (const seg of job.path.slice(1)) {
    dir = dir.replace(/\/$/, '') + '/' + seg;
    await page.evaluate(d => window.loadFiles(d), dir);
    clicks += 1;
    await step('folder ' + seg);
  }
  const one_place = false; // no factory page exists yet: the result and its Needs you live apart
  const row = {
    factory: job.factory, job: job.job, clicks, cards_to_scan: ahead, screens: route.length,
    controls: route.reduce((n, r) => n + r.controls, 0), jargon: route.reduce((n, r) => n + r.jargon, 0), one_place, route,
  };
  results.push(row);
  console.log(`${job.factory.padEnd(28)} clicks ${String(clicks).padStart(2)}  scan ${String(ahead).padStart(2)} cards  screens ${row.screens}  controls ${String(row.controls).padStart(5)}  jargon ${String(row.jargon).padStart(4)}  one place ${one_place ? 'yes' : 'no'}`);
}
await browser.close();
const total = k => results.reduce((n, r) => n + r[k], 0);
console.log(`${'TOTAL'.padEnd(28)} clicks ${total('clicks')}  scan ${total('cards_to_scan')} cards  controls ${total('controls')}  jargon ${total('jargon')}`);
const base_ = arg('--baseline');
if (base_ && existsSync(base_)) {
  const b = JSON.parse(readFileSync(base_, 'utf8'));
  for (const k of ['clicks', 'cards_to_scan', 'controls', 'jargon']) {
    const was = b.results.reduce((n, r) => n + r[k], 0), now = total(k);
    console.log(`  ${k}: ${was} -> ${now} (${now <= was ? '' : '+'}${now - was})`);
  }
}
const out = arg('--out');
if (out) writeFileSync(out, JSON.stringify({ at: new Date().toISOString(), server: base, results }, null, 1));
