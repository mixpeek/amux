import test from 'node:test';
import assert from 'node:assert/strict';
import {gapFor, linkOf, createPacer, MAX_GAP} from '../crates/amux-dashboard/static/state/pace.mjs';
const gap = o => gapFor({base: 10000, random: () => 0, ...o});

test('nobody looking, or no network: it does not ask', () => {
  assert.equal(linkOf({hidden: true}), 'off'); assert.equal(linkOf({online: false}), 'off');
  assert.equal(gap({link: 'off'}), Infinity);
});
test('a slow or metered connection is asked less', () => {
  assert.equal(linkOf({connection: {saveData: true, effectiveType: '4g'}}), 'save');
  assert.equal(linkOf({connection: {effectiveType: '3g'}}), 'slow');
  assert.equal(linkOf({rttMs: 1500}), 'slow', 'Safari reports no connection, so its answers say it');
  assert.equal(linkOf({}), 'full');
  assert.equal(gap({}), 10000); assert.equal(gap({link: 'slow'}), 20000); assert.equal(gap({link: 'save'}), 40000);
});
test('a big answer waits until its share of the connection has passed', () => {
  assert.equal(gap({bytes: 100 * 1024}), 10000);
  assert.equal(gap({bytes: 100 * 1024, link: 'save'}), 50000);
  assert.ok(gap({bytes: 38 * 1024 * 1024}) >= 300000);
});
test('a report that is slow to make gives the server time to rest', () => {
  assert.equal(gap({tookMs: 4000}), 80000); assert.equal(gap({tookMs: 10}), 10000);
});
test('it widens while nothing changes and backs off while it fails, within limits', () => {
  assert.equal(gap({unchanged: 5}), 20000); assert.equal(gap({unchanged: 500}), 40000);
  assert.equal(gap({failures: 1}), 20000); assert.equal(gap({failures: 50}), MAX_GAP);
});
test('only news is news: the first look, the same tag and a failure are not', async () => {
  let tag = 'a', ok = true; const asked = [];
  const p = createPacer({probe: async u => { asked.push(u); return {ok, tag, bytes: 10, tookMs: 5}; }, now: () => 1});
  assert.equal(await p.changed('v', ['/x']), false);
  assert.equal(await p.changed('v', ['/x']), false); assert.equal(p.state('v').unchanged, 2);
  ok = false; assert.equal(await p.changed('v', ['/x']), false); assert.equal(p.state('v').failures, 1);
  ok = true; tag = 'b'; assert.equal(await p.changed('v', ['/x']), true);
  assert.equal(p.state('v').unchanged, 0); assert.equal(p.state('v').failures, 0);
  assert.equal(await p.changed('v', ['/y']), false, 'another folder is a first look, not a change');
  assert.equal(p.state('v').tags.size, 1);
});
test('one part that fails does not hide news in the other', async () => {
  let tag = 'a';
  const p = createPacer({probe: async u => u === '/bad' ? {ok: false} : {ok: true, tag}, now: () => 1});
  await p.changed('v', ['/x', '/bad']); tag = 'b';
  assert.equal(await p.changed('v', ['/x', '/bad']), true);
});
test('a change between the screen opening and the first look is news', async () => {
  const p = createPacer({probe: async () => ({ok: true, tag: 'b'}), shown: () => 'a', now: () => 1});
  assert.equal(await p.changed('v', ['/x']), true);
});
