// node --test skills/chrome-cdp/scripts/cdp-signin.test.mjs
//
// AF-1947. The owner said he signed in to two portals; a worker's `cdp open`
// printed signed_in=true over a Username/Password form, and `close-mine`
// left the sign-in windows its tabs had opened, which then looked like the
// owner's own sign-in.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { targetsToClose, signinReport } from './cdp.mjs';

test('close-mine closes the tabs a worker opened, the popups they opened, and the rest of its windows', () => {
  const pages = [
    { targetId: 'mine' },
    { targetId: 'popup', openerId: 'mine' },          // the SSO "Login" window
    { targetId: 'popup2', openerId: 'popup' },        // opened by the popup
    { targetId: 'sibling' },                          // a tab in the worker's window
    { targetId: 'owner' },                            // the owner's own tab
    { targetId: 'owner-child', openerId: 'owner' },
  ];
  const got = targetsToClose(pages, ['mine', 'gone'], [7], { mine: 7, sibling: 7, owner: 1, popup: 9 }).sort();
  assert.deepEqual(got, ['mine', 'popup', 'popup2', 'sibling']);
});

test('with no recorded window, only the opener chain is followed', () => {
  const pages = [{ targetId: 'a' }, { targetId: 'b', openerId: 'a' }, { targetId: 'c' }];
  assert.deepEqual(targetsToClose(pages, ['a']).sort(), ['a', 'b']);
});

test('a sign-in page is signed_in=false even when a saved profile has cookies', () => {
  const r = signinReport('https://cdao.appiancloud.us/suite/', { status: 0, stdout: 'cdao.appiancloud.us: login_in_amux_profile\n  amux appiancloud login cookies: JSESSIONID' });
  assert.match(r, /verdict=cdp_signin_page signed_in=false/);
  assert.doesNotMatch(r, /signed_in=true/);
  assert.match(r, /amux browser sync/);
  const none = signinReport('https://nsfgov.my.site.com/s/', { status: 3, stdout: 'nsfgov.my.site.com: no_login_anywhere' });
  assert.match(none, /signed_in=false/);
  assert.match(none, /No profile proves a login/);
});
