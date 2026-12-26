// node --test skills/chrome-cdp/scripts/cdp-worker.test.mjs
//
// The owner, 2026-12-26: "Amux is still defaulting to cdp when it should be using
// browser or computer use", with a worker filling in a form by `amux cdp eval`.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { ownersChromeRefusal as no } from './cdp.mjs';

const w = { AMUX_SESSION: 'seller' };

test('a worker is refused every verb that reads or drives a page, and told what to run', () => {
  for (const cmd of ['snap', 'eval', 'shot', 'html', 'nav', 'net', 'click', 'clickxy', 'type', 'loadall', 'evalraw']) {
    const said = no(cmd, ['AB12'], w);
    assert.match(said || '', /amux browser route start/, cmd);
    assert.match(said, /amux browser route advance/, cmd);
  }
});

test('copying a sign-in, and cleaning up, still work', () => {
  for (const cmd of ['list', 'open', 'close', 'close-mine', 'relay', 'stop', 'save-profile']) assert.equal(no(cmd, [], w), null, cmd);
  assert.equal(no('evalraw', ['AB12', 'Network.getAllCookies', '{}'], w), null);
  assert.ok(no('evalraw', ['AB12', 'Input.insertText', '{}'], w));
});

test('the owner is not a worker, their message opens it, and a bare reason does not', () => {
  assert.equal(no('eval', [], {}), null);
  assert.equal(no('eval', [], { ...w, AMUX_CDP_REASON: 'MSG-168500: use my Chrome' }), null);
  assert.ok(no('eval', [], { ...w, AMUX_CDP_REASON: 'the site is slow' }));
  assert.equal(no('eval', [], { ...w, CDP_PORT: '9000' }), null);
  assert.equal(no('eval', [], { ...w, AMUX_PROFILE: 'shop' }), null);
});

test('the command itself stops before it touches Chrome, and leaves a record', () => {
  const home = mkdtempSync(join(tmpdir(), 'cdp-worker-'));
  const env = { PATH: process.env.PATH, HOME: home, AMUX_SESSION: 'seller', CDP_NO_RELAY: '1' };
  const r = spawnSync(process.execPath, [new URL('./cdp.mjs', import.meta.url).pathname, 'eval', 'AB12', '1+1'], { env, encoding: 'utf8', timeout: 20000 });
  assert.equal(r.status, 4, r.stderr);
  assert.match(r.stderr, /cdp eval: not run/);
  const kept = JSON.parse(readFileSync(join(home, '.amux/logs/cdp-helper.log'), 'utf8').trim());
  assert.deepEqual([kept.verdict, kept.cmd, kept.session], ['cdp_worker_refused', 'eval', 'seller']);
});
