// The page script `amux order` runs to type a card into the current checkout
// (api/vault.rs `fill_script` puts the values in, as JSON, at the one
// placeholder in the first line of code below). Values travel only to the page. It returns WHICH fields it
// filled, and for a field that did not take, its key and lengths, never a value.
//
// GE-1121 (2026-10-17), three ways this used to report success on a form it
// had not filled:
// - fields named only by id (`card-number`, `expiration-month`, `add-city`)
//   matched nothing, because every selector looked at `name` or autocomplete;
// - a month select whose options read "1 - January" got selectedIndex -1, since
//   setting `value` to "01" selects nothing when no option has that value;
// - a masked card input kept 5 characters, and nothing read the field back.
// Every write is now read back; a field whose value did not take is reported in
// `mismatched`, and the caller treats it as not filled.
(async () => {
  const v = __AMUX_FILL_VALUES__;
  const visible = (el) => el && !el.disabled && !el.readOnly && (el.offsetParent !== null || el.getClientRects().length > 0);
  // A selector string, or a function returning candidates (a field named only
  // by its <label>, below).
  const pick = (sels) => {
    for (const s of sels) {
      for (const el of (typeof s === 'function' ? s() : document.querySelectorAll(s))) if (visible(el)) return el;
    }
    return null;
  };
  // A field named only by its <label for> or aria-labelledby text (AWS's
  // sign-up card form, 2026-12-26: ids like "formField:ri:", autocomplete "on",
  // labels "Card number", "Expiration date", "Security code", "Name on card").
  // Tried last, after every attribute and placeholder selector.
  // One entry per label: a field can carry the same text twice (a <label for>
  // and an aria-labelledby pointing at it), and AWS's card number field has a
  // second <label for> belonging to the postal code.
  const labelTexts = (el) => [...(el.labels || [])].map(l => l.innerText || '')
    .concat((el.getAttribute('aria-labelledby') || '').split(/\s+/).filter(Boolean)
      .map(id => (document.getElementById(id) || {}).innerText || ''))
    .map(t => t.trim());
  const lab = (re) => () => [...document.querySelectorAll('input:not([type="hidden"]):not([type="checkbox"]):not([type="radio"])')]
    .filter(el => labelTexts(el).some(t => re.test(t)));
  // Each key lists attribute fragments; each fragment is tried against
  // autocomplete first, then name, then id.
  const by = (tags, frags) => {
    const out = [];
    for (const f of frags) for (const t of tags) out.push(t + '[name*="' + f + '" i]', t + '[id*="' + f + '" i]');
    return out;
  };
  const INP = ['input'], SEL = ['select'], ANY = ['input', 'select'];
  // A field named only by its placeholder (PIPO's cashier, 2026-12-12: "MM/YY",
  // "Full name", "Enter ZIP code"). Tried after every name, id and autocomplete
  // selector, so a field those find never loses to one only a placeholder names.
  const ph = (frags) => frags.map(f => 'input[placeholder*="' + f + '" i]');
  const F = {
    number: ['[autocomplete="cc-number"]'].concat(by(INP, ['cardnumber', 'card_number', 'card-number', 'ccnumber', 'cc-number', 'cc_number']), ph(['card number']), [lab(/^card number$/i)]),
    exp: ['[autocomplete="cc-exp"]', 'input[name*="expiry" i]:not([name*="month" i]):not([name*="year" i])', 'input[id*="expiry" i]:not([id*="month" i]):not([id*="year" i])', 'input[name="exp" i]', 'input[id="exp" i]'].concat(ph(['MM/YY', 'MM / YY', 'MM/YYYY']), [lab(/^(expiration|expiry) date$/i)]),
    exp_month: ['[autocomplete="cc-exp-month"]'].concat(by(ANY, ['exp_month', 'exp-month', 'expiration-month', 'expiration_month', 'expmonth', 'cc-month', 'card-month']), by(SEL, ['month'])),
    exp_year: ['[autocomplete="cc-exp-year"]'].concat(by(ANY, ['exp_year', 'exp-year', 'expiration-year', 'expiration_year', 'expyear', 'cc-year', 'card-year']), by(SEL, ['year'])),
    cvc: ['[autocomplete="cc-csc"]'].concat(by(INP, ['cvc', 'cvv', 'csc', 'security-code', 'securitycode', 'security_code']), ph(['CVV', 'CVC']), [lab(/^(security code|cvv|cvc)$/i)]),
    name: ['[autocomplete="cc-name"]'].concat(by(INP, ['cardholder', 'nameoncard', 'name-on-card', 'name_on_card', 'card_name', 'card-name', 'name-card', 'name_card', 'cc-name']), ph(['name on card', 'cardholder', 'full name']), [lab(/^(name on card|cardholder name)$/i)]),
    // `~=` matches one token of the attribute, so Stripe's "billing
    // address-line1" counts as well as a plain "address-line1" (AF-1617).
    address: ['[autocomplete~="address-line1"]', '[autocomplete~="street-address"]'].concat(by(INP, ['address1', 'address-1', 'address_1', 'address-one', 'address_one', 'line1', 'street'])),
    city: ['[autocomplete~="address-level2"]'].concat(by(INP, ['city', 'locality']), by(SEL, ['city', 'locality']), ph(['city'])),
    state: ['[autocomplete~="address-level1"]'].concat(by(SEL, ['state', 'region', 'province', 'administrativearea']), by(INP, ['state', 'region', 'province', 'administrativearea'])),
    // A card frame's postal field can be named only by its aria-label
    // ("ZIP", "Postal code"); 12-23, Eventbrite's card frame.
    zip: ['[autocomplete~="postal-code"]'].concat(by(INP, ['zip', 'postal', 'postcode']), ph(['zip', 'postal code', 'postcode']),
      ['input[aria-label*="zip" i]', 'input[aria-label*="postal" i]', 'input[aria-label*="postcode" i]']),
    country: ['[autocomplete~="country"]', '[autocomplete~="country-name"]'].concat(by(SEL, ['country'])),
    // Stripe's hosted checkout asks in a text box with other autocomplete tokens
    // beside "email" (SM-400, 2026-12-21). Never a tick box such as "email me offers".
    email: ['input[autocomplete="email"]', 'input[type="email"]', 'input[autocomplete~="email"]', 'input[inputmode="email"]']
      .concat(by(INP, ['email']), ph(['email', 'you@example'])).map(q => q + ':not([type="checkbox"]):not([type="radio"])'),
  };
  const MONTHS = ['january', 'february', 'march', 'april', 'may', 'june', 'july', 'august', 'september', 'october', 'november', 'december'];
  const norm = (x) => String(x == null ? '' : x).trim().toLowerCase();
  const digits = (x) => String(x == null ? '' : x).replace(/\D/g, '');
  // The option a select should take for `val`: an exact value or label, else
  // the same number however it is written ("1", "01", "1 - January"), else a
  // month or state named in the label.
  const optionFor = (el, key, val) => {
    const opts = [...el.options].filter(o => !o.disabled);
    const want = norm(val);
    let o = opts.find(o => norm(o.value) === want) || opts.find(o => norm(o.text) === want);
    if (o) return o;
    const n = parseInt(digits(val), 10);
    if (!isNaN(n)) {
      const lead = (t) => { const m = norm(t).match(/^(\d+)/); return m ? parseInt(m[1], 10) : NaN; };
      const yearish = key === 'exp_year';
      const same = (x) => x === n || (yearish && (x % 100) === (n % 100) && (x > 99 || n > 99 || x === n));
      o = opts.find(o => same(lead(o.value))) || opts.find(o => same(lead(o.text)));
      if (o) return o;
      if (key === 'exp_month' && n >= 1 && n <= 12) {
        o = opts.find(o => norm(o.text).includes(MONTHS[n - 1]) || norm(o.text).includes(MONTHS[n - 1].slice(0, 3)));
        if (o) return o;
      }
    }
    if (want.length > 1) o = opts.find(o => norm(o.text).startsWith(want) || norm(o.value).startsWith(want));
    return o || null;
  };
  const fire = (el, type) => el.dispatchEvent(new Event(type, { bubbles: true }));
  const setNative = (el, val) => {
    const proto = el.tagName === 'SELECT' ? HTMLSelectElement.prototype : (el.tagName === 'TEXTAREA' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype);
    Object.getOwnPropertyDescriptor(proto, 'value').set.call(el, val);
  };
  // Types one character at a time, the way a person does, for inputs whose
  // own script reformats or truncates a value written in one go.
  const typeIn = async (el, val) => {
    el.focus();
    setNative(el, '');
    fire(el, 'input');
    for (const ch of String(val)) {
      el.dispatchEvent(new KeyboardEvent('keydown', { key: ch, bubbles: true }));
      el.dispatchEvent(new KeyboardEvent('keypress', { key: ch, bubbles: true }));
      const cur = el.value;
      setNative(el, cur + ch);
      el.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'insertText', data: ch }));
      el.dispatchEvent(new KeyboardEvent('keyup', { key: ch, bubbles: true }));
      await new Promise(r => setTimeout(r, 0));
    }
    fire(el, 'change');
    el.blur();
  };
  // Did the field take the value? Card-like keys compare digits, so a mask
  // that adds spaces or slashes still counts; text compares case-insensitively.
  const DIGIT_KEYS = { number: 1, cvc: 1, zip: 1, exp: 1 };
  const took = (el, key, val) => {
    if (el.tagName === 'SELECT') return el.selectedIndex >= 0 && !!el.options[el.selectedIndex] && el.options[el.selectedIndex].value !== '';
    if (DIGIT_KEYS[key]) return digits(el.value) === digits(val) && digits(val) !== '';
    return norm(el.value) === norm(val);
  };
  // Two single-field modes for real typing (api/vault.rs, payment iframes): a
  // field that rejects script-set values (Stripe, Braintree) is focused and
  // cleared here, typed into by Chrome itself (Input.insertText), then read back.
  if (v.__focus) {
    const el = pick(F[v.__focus] || []);
    if (!el) return { focused: false };
    el.focus(); setNative(el, ''); fire(el, 'input');
    return { focused: document.activeElement === el };
  }
  if (v.__check) {
    const el = pick(F[v.__check.key] || []);
    return { took: !!el && took(el, v.__check.key, String(v.__check.val)) };
  }
  // AF-1617 (2026-12-05): Stripe Checkout on a merchant's own domain shows its
  // Payment Element as a list of payment methods (Card, Bank, ...) and mounts no
  // card field until one is chosen, so every field read not_found. When a card
  // is wanted and none is on show, choose the card method the way a person
  // does, then wait for its fields. Only a payment-method control is clicked:
  // a radio, tab or button-role element whose value is "card", or a radio, tab,
  // label or expandable button whose whole text is "Card" ("Credit card",
  // "Debit card"). Stripe's hosted checkout (2026-12-07) renders the method as
  // <div role="button" data-value="card" aria-expanded="false"> whose text also
  // lists the card brands, so it matches only by its value.
  let revealed = null;
  if (v.number != null && v.number !== '' && !pick(F.number)) {
    const CARD_TEXT = /^\s*((credit|debit)(\s*(or|\/|&|and)\s*(credit|debit))? )?card\s*$/i;
    const opener = [...document.querySelectorAll('input[type="radio"][value="card" i], [role="tab"][data-value="card" i], [role="radio"][data-value="card" i], [role="button"][data-value="card" i]')].find(el => !el.disabled)
      || [...document.querySelectorAll('[role="tab"], [role="radio"], label, button[aria-expanded="false"], button[aria-controls]')]
        .find(el => visible(el) && CARD_TEXT.test(el.innerText || el.textContent || ''));
    if (opener) {
      opener.click();
      for (let i = 0; i < 50 && !pick(F.number); i++) await new Promise(r => setTimeout(r, 100));
      revealed = pick(F.number) ? 'card' : 'card_clicked_no_fields';
    }
  }
  const filled = [], not_found = [], mismatched = [], used = new Set();
  const wantsSplit = !pick(F.exp);
  const fillOne = async (k, sels) => {
    const el = pick(sels.map(s => s));
    if (!el || used.has(el)) return false;
    used.add(el);
    const val = String(v[k]);
    if (el.tagName === 'SELECT') {
      const o = optionFor(el, k, val);
      if (o) { el.focus(); el.selectedIndex = o.index; fire(el, 'input'); fire(el, 'change'); el.blur(); }
    } else {
      el.focus(); setNative(el, val); fire(el, 'input'); fire(el, 'change'); el.blur();
      if (!took(el, k, val)) await typeIn(el, val);
    }
    if (took(el, k, val)) filled.push(k);
    else mismatched.push({ key: k, field: el.id || el.name || el.tagName.toLowerCase(),
      tag: el.tagName.toLowerCase(), expected_len: val.length, actual_len: el.tagName === 'SELECT' ? null : String(el.value).length,
      selected_index: el.tagName === 'SELECT' ? el.selectedIndex : undefined });
    return true;
  };
  const missing = [];
  for (const [k, sels] of Object.entries(F)) {
    if (v[k] == null || v[k] === '') continue;
    if (k === 'exp' && wantsSplit) continue;
    if ((k === 'exp_month' || k === 'exp_year') && !wantsSplit) continue;
    if (!(await fillOne(k, sels))) missing.push(k);
  }
  // A field some forms show only after the card number is typed (a postal
  // code under the number, 12-23): one more look, at most 1.5 s.
  if (missing.length && filled.length) {
    for (let i = 0; i < 5 && !missing.some(k => pick(F[k])); i++) await new Promise(r => setTimeout(r, 300));
  }
  for (const k of missing) if (!(filled.length && await fillOne(k, F[k]))) not_found.push(k);
  const iframes = [...document.querySelectorAll('iframe')].filter(f => /stripe|braintree|adyen|checkout|payment|card/i.test(f.src || f.name || '')).length;
  return { filled, not_found, mismatched, payment_iframes: iframes, revealed, url: location.href };
})()
