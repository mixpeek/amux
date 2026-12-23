// node --test skills/chrome-cdp/scripts/profile-sync.test.mjs
//
// A rotating refresh-token login (Supabase, Auth0, MSAL, Okta) must never be
// copied from the owner's Chrome into an amux profile: two holders of one token
// sign each other out (sample-footage.ts.app, 2026-10-20). These tests run the
// shipped capture() and syncSite() against a fake CDP connection.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, readFileSync } from 'fs';
import { tmpdir } from 'os';
import { join } from 'path';

// profile-sync writes its log under $HOME; keep the real one clean.
const home = mkdtempSync(join(tmpdir(), 'ps-test-'));
process.env.HOME = home;
const ps = await import('./profile-sync.mjs');

function fakeCdp({ href, ls, cookies, pw = false }) {
  return {
    async send(method) {
      if (method === 'Runtime.evaluate') return { result: { value: JSON.stringify({ href, ls, pw }) } };
      if (method === 'Storage.getCookies') return { cookies };
      throw new Error(`unexpected CDP call ${method}`);
    },
  };
}

const SB = ['sb-abcdefghijklmnop-auth-token', JSON.stringify({ access_token: 'a'.repeat(40), refresh_token: 'r'.repeat(20), expires_at: 1 })];
const posthog = { name: 'ph_phc_x_posthog', value: '1', domain: '.ts.app', path: '/', secure: false, httpOnly: false };

test('rotating session keys are recognised by name and by value', () => {
  assert.equal(ps.isRotatingSessionEntry(...SB), true);
  assert.equal(ps.isRotatingSessionEntry('@@auth0spajs@@::client::aud::scope', '{}'), true);
  assert.equal(ps.isRotatingSessionEntry('okta-token-storage', '{}'), true);
  assert.equal(ps.isRotatingSessionEntry('my-app-session', '{"refresh_token":"abcdefghijk"}'), true);
  assert.equal(ps.isRotatingSessionEntry('theme', 'dark'), false);
  assert.equal(ps.isRotatingSessionEntry('ph_phc_x_posthog', '{"distinct_id":"x"}'), false);
});

test('capture leaves the rotating token out and keeps the rest of localStorage', async () => {
  const cap = await ps.capture(fakeCdp({ href: 'https://sample-footage.ts.app/x', ls: [SB, ['theme', 'dark']], cookies: [posthog] }));
  assert.deepEqual(cap.rotatingSessionKeys, [SB[0]]);
  assert.deepEqual(cap.localStorage, [['theme', 'dark']]);
});

test('a login that is only a rotating token is refused, with the sign-in instruction', async () => {
  const out = await ps.syncSite(null, fakeCdp({ href: 'https://sample-footage.ts.app/x', ls: [SB], cookies: [posthog] }), 's',
    { profile: 'owner-tailspin', reason: 'explicit save-profile', list: [] });
  assert.equal(out.verdict, 'cdp_sync_rotating_session_not_copied');
  assert.deepEqual(out.rotating_session_not_copied, [SB[0]]);
  assert.match(out.sign_in_instead, /amux browser start owner-tailspin https:\/\/sample-footage\.ts\.app --headed/);
  assert.equal(out.profile, undefined, 'nothing was imported into a profile');
  const logged = readFileSync(join(home, '.cache', 'cdp', 'profile-sync.log'), 'utf8');
  assert.match(logged, /cdp_sync_rotating_session_not_copied/);
});

test('a page with no rotating token reports none', async () => {
  const cap = await ps.capture(fakeCdp({ href: 'https://example.com/', ls: [['theme', 'dark']], cookies: [] }));
  assert.deepEqual(cap.rotatingSessionKeys, []);
  assert.deepEqual(cap.localStorage, [['theme', 'dark']]);
});

// 2026-11-03: a Chrome profile signed in to X as @amux_dev saved its x.com
// login over amux profile 'owner' (@owner-handle). An automatic sync must
// refresh the same account and never switch to another.
const twid = (v) => ({ name: 'twid', value: v, domain: '.x.com', path: '/', secure: true, httpOnly: false });

test('identityOf reads the account cookie only for sites that have one', () => {
  assert.equal(ps.identityOf([twid('u%3D1')], 'x.com'), 'twid=u%3D1');
  assert.equal(ps.identityOf([], 'x.com'), null);
  assert.equal(ps.identityOf([twid('u%3D1')], 'example.com'), null);
});

test('a save that would switch the signed-in account is a switch; the same account is not', () => {
  assert.equal(ps.switchesIdentity([twid('u%3D111')], [twid('u%3D222')], 'x.com'), true);
  assert.equal(ps.switchesIdentity([twid('u%3D111')], [twid('u%3D111')], 'x.com'), false);
  assert.equal(ps.switchesIdentity([], [twid('u%3D222')], 'x.com'), false, 'a signed-out profile may be signed in');
});

// AF-1947: CDP auto-saved an "appiancloud" profile from Appian's signed-out
// /suite/ page (a Username/Password form at an address with no "login" in it),
// and the next worker was told the site was signed in.
const appian = (pw) => fakeCdp({
  href: 'https://cdao.appiancloud.us/suite/', ls: [], pw,
  cookies: [
    { name: 'JSESSIONID', value: 'x', domain: 'cdao.appiancloud.us', path: '/suite', secure: true, httpOnly: true, session: true },
    { name: '__appianCsrfToken', value: 'y', domain: 'cdao.appiancloud.us', path: '/suite', secure: true, httpOnly: false, session: true },
  ],
});

test('an automatic save refuses a page that shows a password box, whatever its address', async () => {
  const out = await ps.syncSite(class {}, appian(true), 's', { reason: 'no amux profile covered this site', list: [] });
  assert.match(out.skipped || '', /sign-in page/);
  assert.equal(out.profile, undefined, 'no profile is created from a sign-in form');
});

test('a CSRF token is not login evidence', () => {
  assert.equal(ps.isAuthCookie('__appianCsrfToken'), false);
  assert.equal(ps.isAuthCookie('XSRF-TOKEN'), false);
  assert.equal(ps.isAuthCookie('JSESSIONID'), true, 'a session id stays evidence; the page decides');
});
