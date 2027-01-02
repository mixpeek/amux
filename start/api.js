// Which server the sign-up, billing, restore and delete pages talk to: production, always, for a visitor.
// ?api= points a test run at the test-mode function (cloud/start), and only in a browser that was set up
// for it: localStorage amux_test_api = 1, which a link cannot do. Without that check a link to the real
// amux.io could send an email address, a restore link or a new password's hash to any server.
const API = (() => {
  const live = 'https://cloud.amux.io', asked = new URLSearchParams(location.search).get('api');
  if (!asked) return live;
  let test = false;
  try { test = localStorage.getItem('amux_test_api') === '1'; } catch (e) { console.warn('[start] storage unreadable', e.message); }
  if (!test) { console.warn('[start] verdict=api_override_ignored: this browser is not set up for a test run'); return live; }
  return asked.replace(/\/+$/, '');
})();
// An address from an answer, for a link or a redirect: https or nothing.
const httpsOnly = u => { try { return new URL(u).protocol === 'https:' ? u : ''; } catch (e) { return ''; } };
