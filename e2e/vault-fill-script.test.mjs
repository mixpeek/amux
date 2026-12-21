// GE-1121: the page script `amux order` runs (crates/amux-server/src/api/
// vault_fill.js, the exact bytes the server sends) driven in a real Chromium
// against FIXTURE checkout forms. Test values only; no vault, no server.
//
// The fixture copies the shape gtm-engine hit on 2026-10-17: fields named only
// by id (name-card, card-number, expiration-month, expiration-year, cvv-number,
// address-one, add-city, add-state, add-zip), a month select whose labels read
// "1 - January", and a card input whose own script keeps only 5 characters of a
// value written in one go.
//
// Run: node --test e2e/vault-fill-script.test.mjs
import {test} from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import {launchChromium} from './launch-chromium.mjs';

const js = fs.readFileSync('crates/amux-server/src/api/vault_fill.js', 'utf8');
const VALUES = {
  number: '4242424242424242', exp: '03/29', exp_month: '03', exp_year: '2029', cvc: '123',
  name: 'Test Buyer', address: '1 Test St', city: 'Testville', state: 'NY', zip: '10001',
  country: 'US', email: 'buyer@example.test',
};
const script = (values) => js.replace('__AMUX_FILL_VALUES__', JSON.stringify(values));

const MONTHS = ['January','February','March','April','May','June','July','August','September','October','November','December'];
const ID_ONLY_FORM = `<form>
  <input id="name-card">
  <input id="card-number">
  <select id="expiration-month"><option value="">Month</option>${MONTHS.map((m, i) => `<option value="${i + 1}">${i + 1} - ${m}</option>`).join('')}</select>
  <select id="expiration-year"><option value="">Year</option>${[2026,2027,2028,2029,2030].map(y => `<option>${y}</option>`).join('')}</select>
  <input id="cvv-number">
  <input id="address-one"><input id="add-city">
  <select id="add-state"><option value="">State</option><option value="CA">California</option><option value="NY">New York</option></select>
  <input id="add-zip">
</form>
<script>
  // A card mask like the one that kept 5 characters: a whole value written at
  // once is cut to 5, typed characters are kept and grouped in fours.
  const cn = document.getElementById('card-number');
  cn.addEventListener('input', (e) => {
    const d = cn.value.replace(/\\D/g, '');
    cn.value = (e.inputType === 'insertText' ? d : d.slice(0, 5)).replace(/(\\d{4})(?=\\d)/g, '$1 ');
  });
</script>`;

async function run(html, values) {
  const browser = await launchChromium();
  try {
    const page = await browser.newPage();
    await page.setContent(html);
    const r = await page.evaluate(script(values));
    const fields = await page.evaluate(() => Object.fromEntries([...document.querySelectorAll('input,select')].map(el =>
      [el.id || el.name, el.tagName === 'SELECT' ? { index: el.selectedIndex, text: el.options[el.selectedIndex]?.text } : el.value])));
    return { r, fields };
  } finally { await browser.close(); }
}

test('id-only fields, a "1 - January" month select and a masked card number all take their values', async () => {
  const { r, fields } = await run(ID_ONLY_FORM, VALUES);
  assert.deepEqual(r.mismatched, [], JSON.stringify(r.mismatched));
  for (const k of ['number', 'exp_month', 'exp_year', 'cvc', 'name', 'address', 'city', 'state', 'zip']) {
    assert.ok(r.filled.includes(k), `${k} not filled: ${JSON.stringify(r)}`);
  }
  assert.equal(fields['card-number'].replace(/\D/g, ''), VALUES.number, 'the full card number survives the mask');
  assert.equal(fields['expiration-month'].text, '3 - March');
  assert.equal(fields['expiration-year'].text, '2029');
  assert.equal(fields['add-state'].text, 'New York');
  assert.equal(fields['name-card'], 'Test Buyer');
  assert.equal(fields['add-zip'], '10001');
});

// SM-400, 2026-12-21: a hosted checkout's email box is a text input, and the
// order went out with it empty ("Your email address is incomplete").
test('an email box that is not type=email is filled, and an offers tick box is left alone', async () => {
  for (const box of ['<input id="contact" type="text" autocomplete="email webauthn">', '<input id="contact" type="text" inputmode="email">',
    '<input id="email" type="text">', '<input id="contact" type="text" name="customer_email">', '<input id="contact" type="text" placeholder="you@example.com">']) {
    const { r, fields } = await run(`<form><input type="checkbox" name="emailOffers" id="offers">${box}<input autocomplete="cc-number" id="n"></form>`, VALUES);
    assert.ok(r.filled.includes('email'), `${box}: ${JSON.stringify(r)}`);
    assert.equal(fields.contact ?? fields.email, VALUES.email, box);
    assert.equal(fields.offers, 'on', 'the tick box keeps its own value');
  }
});

test('a page with no payment fields fills nothing, and says so', async () => {
  const { r } = await run('<form><input id="search"><button>Go</button></form>', VALUES);
  assert.deepEqual(r.filled, []);
  assert.ok(r.not_found.includes('number'), JSON.stringify(r));
});

test('a field that does not keep its value is reported with lengths, never the value', async () => {
  // An input that throws away everything, however it is written.
  const html = `<input id="card-number"><script>
    const el = document.getElementById('card-number');
    el.addEventListener('input', () => { el.value = el.value.slice(0, 2); });
  </script><select id="expiration-month"><option value="">Month</option><option value="x">Soon</option></select>`;
  const { r } = await run(html, { number: VALUES.number, exp_month: '03', exp_year: '' });
  const keys = r.mismatched.map(m => m.key).sort();
  assert.deepEqual(keys, ['exp_month', 'number'], JSON.stringify(r));
  const num = r.mismatched.find(m => m.key === 'number');
  assert.equal(num.expected_len, 16);
  assert.equal(num.actual_len, 2);
  assert.equal(r.mismatched.find(m => m.key === 'exp_month').selected_index, 0);
  assert.ok(!JSON.stringify(r).includes(VALUES.number), 'the card number never comes back');
  assert.ok(!r.filled.includes('number'));
});

// AF-1617: Stripe Checkout on a merchant's own domain (the Payment Element, in
// its js.stripe.com frame) lists payment methods and mounts no card field until
// "Card" is chosen. The fixture copies that shape: two radios, and the card
// fields appear 300 ms after Card is picked.
const accordion = (opener) => `<div id="methods">${opener}
  <label><input type="radio" name="pm" value="us_bank_account"> Bank</label></div>
<div id="slot"></div>
<script>
  const mount = () => setTimeout(() => {
    document.getElementById('slot').innerHTML =
      '<input name="number" autocomplete="cc-number"><input name="expiry" autocomplete="cc-exp">' +
      '<input name="cvc" autocomplete="cc-csc"><input name="name" autocomplete="cc-name">';
  }, 300);
  document.querySelectorAll('[data-card]').forEach(el => el.addEventListener('click', mount));
</script>`;
const CARD_ONLY = { number: VALUES.number, exp: VALUES.exp, cvc: VALUES.cvc, name: VALUES.name };

test('a payment-method list with no card field shown: Card is chosen, then its fields fill', async () => {
  for (const opener of [
    '<label><input type="radio" name="pm" value="card" data-card> Card</label>',
    '<button type="button" aria-expanded="false" data-card>Card</button>',
    // Stripe hosted checkout, 2026-12-07 (AF-1617): the brands are in its text.
    '<div role="button" tabindex="0" aria-expanded="false" data-value="card" data-card>Card Visa Mastercard American Express Discover</div>',
  ]) {
    const { r, fields } = await run(accordion(opener), CARD_ONLY);
    assert.equal(r.revealed, 'card', opener + ' ' + JSON.stringify(r));
    assert.deepEqual(r.filled.sort(), ['cvc', 'exp', 'name', 'number'], opener + ' ' + JSON.stringify(r));
    assert.equal(fields.number.replace(/\D/g, ''), VALUES.number);
  }
});

test('nothing is clicked when no card is wanted, a card field already shows, or no control says card', async () => {
  const opener = '<label><input type="radio" name="pm" value="card" data-card> Card</label>';
  let { r } = await run(accordion(opener), { email: VALUES.email });
  assert.equal(r.revealed, null, JSON.stringify(r));
  ({ r } = await run('<input autocomplete="cc-number">' + accordion(opener), CARD_ONLY));
  assert.equal(r.revealed, null, JSON.stringify(r));
  ({ r } = await run(accordion('<button type="button" aria-expanded="false" data-card>Gift card balance</button>'), CARD_ONLY));
  assert.equal(r.revealed, null, JSON.stringify(r));
  assert.deepEqual(r.filled, []);
});

// AF-1617: Stripe's hosted checkout keeps Subscribe inside its payment frame.
// The server runs FRAME_SUBMIT_JS (copied here from vault.rs, the shipped bytes)
// in that frame: it must press Subscribe and never the "Pay with" Link button.
const rs = fs.readFileSync('crates/amux-server/src/api/vault.rs', 'utf8');
// As shipped the script cannot click; the server flips LIVE for a real order.
const FRAME_DRY_JS = rs.match(/pub\(crate\) const FRAME_SUBMIT_JS: &str = r#"([\s\S]*?)"#;/)[1];
const PAGE_DRY_JS = rs.match(/pub\(crate\) const PAGE_SUBMIT_JS: &str = r#"([\s\S]*?)"#;/)[1];
const live = js => js.replace('const LIVE = false;', 'const LIVE = true;');
const FRAME_SUBMIT_JS = live(FRAME_DRY_JS);
const STRIPE_FRAME = `<form onsubmit="event.preventDefault(); document.body.dataset.sub='form'">
  <button type="button" class="LinkButton" onclick="document.body.dataset.sub='link'">Pay with</button>
  <button type="submit" data-testid="payment-form-submit-button" class="p-Button">Subscribe</button>
</form>`;

test('the payment-frame submit presses Subscribe, never Pay with', async () => {
  const browser = await launchChromium();
  try {
    const page = await browser.newPage();
    await page.setContent(STRIPE_FRAME);
    const r = await page.evaluate(FRAME_SUBMIT_JS);
    assert.equal(r.submitted, true, JSON.stringify(r));
    assert.equal(await page.evaluate(() => document.body.dataset.sub), 'form');
    // Only the test id names a localized button; only the verb names a plain one.
    await page.setContent('<form onsubmit="event.preventDefault(); document.body.dataset.sub=\'form\'"><button type="submit" data-testid="payment-form-submit-button">Abonnieren</button></form>');
    assert.equal((await page.evaluate(FRAME_SUBMIT_JS)).submitted, true, 'test id, localized label');
    await page.setContent('<form onsubmit="event.preventDefault(); document.body.dataset.sub=\'form\'"><button type="submit">Pay $25.00</button></form>');
    assert.equal((await page.evaluate(FRAME_SUBMIT_JS)).submitted, true, 'pay verb, no test id');
    await page.setContent('<button type="button">Pay with</button>');
    const none = await page.evaluate(FRAME_SUBMIT_JS);
    assert.equal(none.submitted, false, JSON.stringify(none));
  } finally {
    await browser.close();
  }
});

// GitHub #525: a dry run names the button and the form's state, and never clicks.
test('a dry run finds the submit button, unticks Link, reports errors, and clicks nothing', async () => {
  const browser = await launchChromium();
  try {
    const page = await browser.newPage();
    await page.setContent(`<form onsubmit="event.preventDefault(); document.body.dataset.sub='form'">
      <label><input type="checkbox" id="link" checked> Save my information for faster checkout</label>
      <input name="postalCode" aria-label="ZIP"><p role="alert">Your ZIP is incomplete.</p>
      <button type="submit" data-testid="payment-form-submit-button">Subscribe</button></form>`);
    const r = await page.evaluate(FRAME_DRY_JS);
    assert.deepEqual([r.submitted, r.located, r.button, r.link_unticked], [false, true, 'Subscribe', true], JSON.stringify(r));
    assert.deepEqual(r.errors, ['Your ZIP is incomplete.']);
    assert.ok(r.fields.some(f => f.name === 'postalCode' && f.empty), JSON.stringify(r.fields));
    assert.equal(await page.evaluate(() => document.body.dataset.sub), undefined, 'the form was submitted');
    await page.setContent('<form onsubmit="event.preventDefault(); document.body.dataset.sub=\'form\'"><button type="submit" id="place_order">Place order</button></form>');
    const top = await page.evaluate(PAGE_DRY_JS);
    assert.deepEqual([top.submitted, top.located, top.button], [false, true, 'Place order'], JSON.stringify(top));
    assert.equal(await page.evaluate(() => document.body.dataset.sub), undefined, 'the page form was submitted');
    assert.equal((await page.evaluate(live(PAGE_DRY_JS))).submitted, true);
    assert.equal(await page.evaluate(() => document.body.dataset.sub), 'form', 'a live run still clicks');
  } finally {
    await browser.close();
  }
});

// AF-1617 run 29: Stripe's card frame also holds the billing address, named by
// autocomplete tokens like "billing address-line1" and an id "payment-localityInput".
test("Stripe's billing address fields fill by their autocomplete tokens", async () => {
  const browser = await launchChromium();
  try {
    const page = await browser.newPage();
    await page.setContent(`<form>
      <input id="payment-addressLine1Input" name="addressLine1" autocomplete="billing address-line1">
      <input id="payment-localityInput" name="locality" autocomplete="billing address-level2">
      <input id="payment-postalCodeInput" name="postalCode" autocomplete="billing postal-code">
    </form>`);
    const r = await page.evaluate(script({ address: VALUES.address, city: VALUES.city, zip: VALUES.zip }));
    assert.deepEqual(r.filled.sort(), ['address', 'city', 'zip'], JSON.stringify(r));
  } finally {
    await browser.close();
  }
});

test('the payment-frame submit reports what the form shows after the click', async () => {
  const browser = await launchChromium();
  try {
    const page = await browser.newPage();
    await page.setContent(`<form onsubmit="event.preventDefault(); setTimeout(() => document.getElementById('e').innerHTML = '<p class=p-FieldError>Your address is incomplete.</p>', 300)">
      <div id="e"></div><button type="submit" data-testid="payment-form-submit-button">Subscribe</button></form>`);
    const r = await page.evaluate(FRAME_SUBMIT_JS);
    assert.equal(r.submitted, true);
    assert.deepEqual(r.errors, ['Your address is incomplete.'], JSON.stringify(r));
  } finally {
    await browser.close();
  }
});

// PIPO's cashier (Dreamina/CapCut, 2026-12-12): the card fields mount only after
// the "Credit / debit card" radio is chosen, the expiry is one "MM/YY" input and
// the name and ZIP inputs are named only by their placeholders; the city is a
// select. `amux order` filled number and cvc and left the rest empty.
const PIPO_FORM = `<form>
  <label><input type="radio" name="method" value="pipo_card"> Credit / debit card</label>
  <label><input type="radio" name="method" value="wallet"> Wallet</label>
  <div id="fields"></div>
</form>
<script>
  document.querySelector('input[value="pipo_card"]').closest('label').addEventListener('click', () => setTimeout(() => {
    document.getElementById('fields').innerHTML =
      '<input name="cardNo" autocomplete="cc-number">' +
      '<input class="exp" placeholder="MM/YY">' +
      '<input name="cvv">' +
      '<input class="holder" placeholder="Full name">' +
      '<input class="zip" placeholder="Enter ZIP code">' +
      '<select class="city" id="city"><option value="">Select city</option><option>Albany</option><option>Testville</option></select>';
  }, 50));
</script>`;

test('a PIPO-style checkout: the slash card label opens the fields, and MM/YY, placeholder-only name and ZIP, and a city select fill', async () => {
  const browser = await launchChromium();
  try {
    const page = await browser.newPage();
    await page.setContent(PIPO_FORM);
    const r = await page.evaluate(script(VALUES));
    assert.equal(r.revealed, 'card');
    for (const k of ['number', 'exp', 'cvc', 'name', 'zip', 'city']) assert.ok(r.filled.includes(k), `${k} not filled: ${JSON.stringify(r)}`);
    const got = await page.evaluate(() => ({
      exp: document.querySelector('.exp').value, name: document.querySelector('.holder').value,
      zip: document.querySelector('.zip').value, city: document.querySelector('.city').selectedOptions[0].text }));
    assert.deepEqual(got, { exp: '03/29', name: 'Test Buyer', zip: '10001', city: 'Testville' });
  } finally { await browser.close(); }
});

// MF-5243: a submit that neither confirms nor refuses says what is holding it.
const ORDER_OUTCOME_JS = rs.match(/pub\(crate\) const ORDER_OUTCOME_JS: &str = r#"([\s\S]*?)"#;/)[1];
test('the outcome read names a visible challenge, a busy button and an open dialog, never a hidden frame', async () => {
  const browser = await launchChromium();
  try {
    const page = await browser.newPage();
    await page.setContent(`<h1>Subscribe to Mixpeek</h1>
      <iframe name="hcaptcha-invisible" src="about:blank#captcha" style="display:none"></iframe>
      <iframe title="challenge" src="https://acs.bank.test/3ds/challenge" style="width:400px;height:400px"></iframe>
      <div role="dialog" style="width:300px;height:200px"><p>Enter the code sent to your phone</p><p>Resend</p></div>
      <form><input name="phoneNumber" aria-label="Phone"><button type="submit" disabled aria-busy="true">Processing</button></form>`);
    const r = await page.evaluate(ORDER_OUTCOME_JS);
    assert.deepEqual(r.challenges, ['acs.bank.test/3ds/challenge'], JSON.stringify(r));
    assert.deepEqual(r.submit_buttons, [{ label: 'Processing', disabled: true, busy: true }], JSON.stringify(r));
    assert.deepEqual(r.dialogs, ['Enter the code sent to your phone'], JSON.stringify(r));
    assert.deepEqual(r.fields.map(f => [f.name, f.empty]), [['phoneNumber', true]], JSON.stringify(r));
    assert.equal(JSON.stringify(r).includes('4242'), false, 'never a value');
  } finally {
    await browser.close();
  }
});
