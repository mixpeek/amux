// The small working amux in the homepage hero (site/home/mini.js): what it understands, and that its edits and
// checks are real. The page part is checked in a browser; these are the pure parts.
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';

const SITE = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', 'site');
const M = createRequire(import.meta.url)(path.join(SITE, 'home/mini.js'));
const run = (text, site = M.shop()) => { const p = M.plan(text, site); assert.ok(p && p.change, `not understood: ${text}`); return M.build(p, site); };

test('requests change the shop the way they say', () => {
  const is = (text, get, want) => assert.deepEqual(get(run(text).site), want, text);
  is('Make the button orange', s => s.button.color, '#E8590C');
  is('please make the button #0af', s => s.button.color, '#00AAFF');
  is('Change the headline to Wake up slowly', s => s.headline, 'Wake up slowly');
  is('headline: "Coffee by the park"', s => s.headline, 'Coffee by the park');
  is('make the button say Get yours', s => s.button.text, 'Get yours');
  is('Add a flat white for $4.50', s => s.menu.at(-1), { n: 'Flat white', p: 4.5 });
  is('add oat milk latte to the menu for 5', s => s.menu.at(-1), { n: 'Oat milk latte', p: 5 });
  is('add a scone to the menu', s => s.menu.at(-1), { n: 'Scone', p: 4 });
  is('espresso is $3.25', s => s.menu[0].p, 3.25);
  is('change the price of the cappuccino to 5', s => s.menu[1].p, 5);
  is('remove the cinnamon bun', s => s.menu.map(m => m.n), ['Espresso', 'Cappuccino']);
  is('Add opening hours, 7 to 3', s => s.hours, 'Open every day, 7 am to 3 pm');
  is('open from 6:30am to 9pm', s => s.hours, 'Open every day, 6:30 am to 9 pm');
  is('Add a banner saying Free refills today', s => s.banner, 'Free refills today');
  is('Dark mode', s => s.bg, '#14201F');
  is('make the background mint', s => s.bg, '#CDEBDD');
  is('rename the shop to Park Coffee', s => s.name, 'Park Coffee');
  assert.equal(M.plan('Undo', M.shop()).undo, true);
  assert.equal(M.plan('Run the tests', M.shop()).test, true);
});

test('what it does not know, it says so', () => {
  for (const t of ['write me a compiler', 'what is the weather', 'deploy to production', 'fix the login bug', 'add tests for the parser']) assert.equal(M.plan(t, M.shop()), null, t);
});

test('the checks are real: they fail an unreadable button, and the worker fixes it', () => {
  const s = M.shop(); assert.ok(M.checks(s).every(c => c.ok));
  assert.ok(Math.abs(M.contrast('#000000', '#FFFFFF') - 21) < .01);
  const b = run('Make the button yellow');
  assert.deepEqual(M.checks(b.first).filter(c => !c.ok).map(c => c.name), ['button text can be read']);
  assert.ok(M.checks(b.site).every(c => c.ok)); assert.equal(b.site.button.ink, '#17191A'); assert.equal(b.notes.length, 1);
  assert.ok(M.checks(run('add an espresso for $9').site).every(c => c.ok), 'a second espresso updates the first');
  assert.ok(M.checks(run('headline to ' + 'very long words '.repeat(6)).site).every(c => c.ok));
});

test('the diff shows only what changed', () => {
  const a = M.shop(), b = run('Make the button blue', a).site, d = M.diff(M.files(a), M.files(b));
  assert.deepEqual(d.map(f => f.file), ['style.css']);
  assert.deepEqual(d[0].lines, ['- button { background: #0D7377; color: #FFFFFF; }', `+ button { background: #1C7ED6; color: ${b.button.ink}; }`]);
  assert.deepEqual(M.diff(M.files(a), M.files(a)), []);
});

test('schedules read as said, and the next run is right', () => {
  assert.deepEqual(M.when('Every 5 minutes, run the tests'), { what: 'run the tests', every: '5m' });
  assert.deepEqual(M.when('run the tests every night'), { what: 'run the tests', every: '21:00' });
  assert.deepEqual(M.when('every 2 hours dark mode'), { what: 'dark mode', every: '120m' });
  assert.equal(M.when('run the tests'), null);
  const noon = new Date(2026, 11, 26, 12).getTime();
  assert.equal(M.nextRun('5m', noon), noon + 300000);
  assert.equal(M.nextRun('21:00', noon), new Date(2026, 11, 26, 21).getTime());
  assert.equal(M.nextRun('07:00', noon), new Date(2026, 11, 27, 7).getTime());
  assert.equal(M.everyText('120m'), 'Every 2 hours');
});

test('what a visitor types cannot become markup, and nothing is sent anywhere', () => {
  const s = run('headline to <img src=x onerror=alert(1)>').site;
  assert.ok(!M.page(s).includes('<img') && !M.files(s)['index.html'].includes('<img'));
  const js = fs.readFileSync(path.join(SITE, 'home/mini.js'), 'utf8');
  for (const bad of ['fetch(', 'XMLHttpRequest', 'WebSocket', 'sendBeacon', '.innerHTML', 'eval(']) assert.ok(!js.includes(bad), bad);
  assert.match(js, /setAttribute\('sandbox', ''\)/);
  assert.match(js, /capture\('mini_amux_used', \{ action: action \}\)/, 'analytics carries the kind of action, never the words');
});

test('the homepage has it, in place of the desktop clip', () => {
  const home = fs.readFileSync(path.join(SITE, 'index.html'), 'utf8');
  assert.ok(home.includes('data-mini-amux') && home.includes('/home/mini.js') && home.includes('/home/mini.css'));
  assert.ok(!home.includes('demo-desktop.mp4'));
});
