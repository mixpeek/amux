// Is this action about to submit a form that a person outside reads?
//
// Evaluated in the page as `(<this file>)(TARGET)` before a click, an Enter or
// a script, by the amux browser (api/browser.rs), the browser route driver and
// the chrome-cdp skill. The server owns the text and hands it to the other two
// (POST /api/outbound/check answers with `probe`), so there is one definition.
//
// TARGET is {selector}, {index}, {x, y}, {focused: true} or {any: true} (a script),
// or {all: [TARGET, ...]} when an action names more than one: any form counts.
// Answers {form: false}, {missing: true}, or
// {form: true, hosted, scripted, submit, fields: [{label, value, typed, message}]}.
(function probe(t) {
  if (t.all) {
    var each = t.all.map(probe);
    return each.filter(function (a) { return a.form; })[0] || each.filter(function (a) { return a.missing; })[0] || {form: false};
  }
  var HOSTED = /^https?:\/\/(docs\.google\.com\/forms\/.*(viewform|formResponse)|([\w-]+\.)?typeform\.com\/to\/|tally\.so\/(r|embed)\/|([\w-]+\.)?jotform\.com\/(form\/)?\d+|([\w-]+\.)*hsforms\.(com|net)\/|airtable\.com\/(embed\/)?(app\w+\/)?(shr|pag)\w+|forms\.(office|cloud\.microsoft)(\.com)?\/|([\w-]+\.)?surveymonkey\.com\/r\/)/i;
  var SENDS = /\b(submit|send|contact|enquir|inquir|request|book|apply|get in touch|talk to)/i;
  var CONTACT = /e-?mail|phone|mobile|\btel\b/i;
  var doc = document, el = null, x = t.x, y = t.y;

  function same(f) { try { return f.contentDocument || null; } catch (_) { return null; } }
  function at(root, px, py) {
    var e = root.elementFromPoint(px, py), deeper;
    while (e && e.shadowRoot && (deeper = e.shadowRoot.elementFromPoint(px, py)) && deeper !== e) e = deeper;
    var inner = e && /^I?FRAME$/.test(e.tagName) && same(e);
    if (!inner) return e;
    var r = e.getBoundingClientRect();
    return at(inner, px - r.left, py - r.top) || e;
  }
  function shown(e) { return !!(e.getClientRects && e.getClientRects().length); }
  function text(e) { return String((e && (e.value && e.tagName === 'INPUT' ? e.value : e.innerText)) || (e && e.getAttribute && e.getAttribute('aria-label')) || '').trim(); }
  function label(e) {
    var l = e.labels && e.labels[0];
    return String(e.getAttribute('aria-label') || (l && l.innerText) || e.getAttribute('placeholder') || e.name || e.id || e.tagName.toLowerCase()).trim().slice(0, 120);
  }
  function controls(root) {
    return Array.prototype.filter.call(root.querySelectorAll('input, textarea, select, [contenteditable=""], [contenteditable="true"]'), function (e) {
      return shown(e) && !/^(hidden|submit|button|image|reset|file)$/.test(e.type || '');
    });
  }
  function message(e) { return e.tagName === 'TEXTAREA' || e.isContentEditable; }
  // A message box beside a way to answer it, and no password: a contact form,
  // not a sign-in, a search or a settings page.
  function reaches(root) {
    var c = controls(root);
    if (c.some(function (e) { return e.type === 'password'; })) return false;
    return c.some(message) && c.some(function (e) {
      return /^(email|tel)$/.test(e.type || '') || (!message(e) && CONTACT.test([e.name, e.id, e.autocomplete, label(e)].join(' ')));
    });
  }
  function answer(root, hosted, button) {
    return {form: true, hosted: !!hosted, submit: text(button).slice(0, 120), fields: controls(root).slice(0, 60).map(function (e) {
      var v = /^(checkbox|radio)$/.test(e.type || '') ? (e.checked ? 'yes' : '') : e.isContentEditable ? e.innerText : e.value;
      return {label: label(e), value: String(v || '').slice(0, 20000), message: message(e),
        typed: message(e) || !/^(checkbox|radio|select-one|select-multiple|range|color)$/.test(e.type || '')};
    }).filter(function (f) { return f.value; })};
  }

  try {
    if (t.any) {
      var roots = Array.prototype.slice.call(doc.querySelectorAll('form'));
      if (doc.body) roots.push(doc.body);
      // Filled or not: the same script can fill the form and send it.
      var service = HOSTED.test(location.href), hit = service ? roots[0] : roots.filter(reaches)[0];
      if (!hit) return {form: false};
      var a = answer(hit, service, null);
      a.scripted = true;
      return a;
    }
    if (t.selector) el = doc.querySelector(t.selector);
    else if (t.index != null) {
      var o = window.__amuxRouteObservation, r = o && o.elements && o.elements[t.index];
      el = (r && r.node) || (window.__amux_els || [])[t.index];
      if (!el) return {missing: true};
    } else if (t.focused) {
      el = doc.activeElement;
      while (el && ((el.shadowRoot && el.shadowRoot.activeElement) || (/^I?FRAME$/.test(el.tagName) && same(el) && same(el).activeElement))) {
        el = (el.shadowRoot && el.shadowRoot.activeElement) || same(el).activeElement;
      }
    } else el = at(doc, x, y);
    if (!el || !el.closest) return {form: false};
    // Someone else's form in a frame this page cannot read: its fields are not
    // visible here, so only the kind of page it is can be told.
    if (/^I?FRAME$/.test(el.tagName) && !same(el)) {
      return HOSTED.test(el.src || '') ? {form: true, hosted: true, submit: '', fields: []} : {form: false};
    }
    var button = el.closest('button, input, a, [role="button"]'), form;
    if (t.focused && (!button || (button.tagName === 'INPUT' && !/^(submit|image|button)$/.test(button.type)))) {
      // Enter in a one-line field submits its form; in a message box it is a new line.
      if (message(el)) return {form: false};
      form = el.form || el.closest('form');
      return form && reaches(form) ? answer(form, false, null) : {form: false};
    }
    button = button || el;
    var name = text(button);
    form = button.form || button.closest('form');
    var submits = (form && /^(submit|image)$/.test(button.type || '')) || (name.length < 60 && SENDS.test(name));
    if (!submits || (button.tagName === 'INPUT' && !/^(submit|image|button)$/.test(button.type))) return {form: false};
    if (form && reaches(form)) return answer(form, false, button);
    if (HOSTED.test((button.ownerDocument.defaultView || window).location.href)) return answer(form || button.ownerDocument.body, true, button);
    // A form built without <form>: the nearest box around the button that is one.
    for (var up = button.parentElement, i = 0; !form && up && up !== button.ownerDocument.body && i < 10; up = up.parentElement, i++) {
      if (reaches(up)) return answer(up, false, button);
    }
    return {form: false};
  } catch (e) { return {form: false, error: String(e && e.message || e).slice(0, 200)}; }
})
