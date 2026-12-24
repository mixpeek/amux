// api/outbound_form_probe.js: which actions submit a form a person reads.
// A held submit is only as good as this answer, so it runs in a real page.
import { test, expect } from './fixtures';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';

const PROBE = readFileSync(join(__dirname, '../crates/amux-server/src/api/outbound_form_probe.js'), 'utf8').trim();
const ask = (page, target: object) => page.evaluate(`(${PROBE})(${JSON.stringify(target)})`) as Promise<any>;

const CONTACT = `<form id="c"><label>Work email <input name="email" value="me@x.io"></label>
  <label>Message <textarea name="m">Can we talk?</textarea></label><button id="go">Go</button></form>`;

test('a contact form is a submission, and its words come with it', async ({ page }) => {
  await page.setContent(CONTACT);
  const a = await ask(page, { selector: '#go' });
  expect(a).toMatchObject({ form: true, hosted: false, submit: 'Go' });
  expect(a.fields).toEqual([{ label: 'Work email', value: 'me@x.io', typed: true, message: false }, { label: 'Message', value: 'Can we talk?', typed: true, message: true }]);
  const box = (await page.locator('#go').boundingBox())!;
  expect((await ask(page, { x: box.x + 3, y: box.y + 3 })).form, 'by coordinates').toBe(true);
  await page.focus('[name=email]');
  expect((await ask(page, { focused: true })).form, 'Enter in a field').toBe(true);
  await page.focus('textarea');
  expect((await ask(page, { focused: true })).form, 'Enter in the message is a new line').toBe(false);
  expect(await ask(page, { any: true }), 'a script').toMatchObject({ form: true, scripted: true });
  await page.fill('textarea', '');
  expect((await ask(page, { any: true })).form, 'a script may fill it and send it').toBe(true);
  expect((await ask(page, { all: [{ selector: '[name=email]' }, { selector: '#go' }] })).form, 'every element an action names').toBe(true);
  expect(await ask(page, { index: 3 }), 'nothing has numbered the page').toEqual({ missing: true });
  expect((await ask(page, { selector: '[name=email]' })).form, 'a click into a field').toBe(false);
});

test('a form built without a form element, and one in a shadow root', async ({ page }) => {
  await page.setContent(`<div><div><input placeholder="Your e-mail" value="a@b.c"><div contenteditable="true">Hello</div></div>
    <div><button id="send">Send message</button><button id="no">Cancel</button></div></div><host-el></host-el>`);
  expect((await ask(page, { selector: '#send' })).fields.map(f => f.value)).toEqual(['a@b.c', 'Hello']);
  expect((await ask(page, { selector: '#no' })).form).toBe(false);
  await page.evaluate(html => { document.querySelector('host-el')!.attachShadow({ mode: 'open' }).innerHTML = html; }, CONTACT);
  const at = await page.evaluate(() => { const r = document.querySelector('host-el')!.shadowRoot!.querySelector('#go')!.getBoundingClientRect(); return { x: r.x + 3, y: r.y + 3 }; });
  expect((await ask(page, at)).form).toBe(true);
});

test('sign-in, search and settings pages are not held', async ({ page }) => {
  for (const [why, html] of Object.entries({
    'sign in': '<form><input type=email value=a@b.c><input type=password value=x><button id=go>Submit</button></form>',
    'sign up with a bio': '<form><input type=email value=a@b.c><input type=password value=x><textarea>bio</textarea><button id=go>Submit</button></form>',
    search: '<form><input name=q value=cats><button id=go>Search</button></form>',
    settings: '<form><input name=title value=App><textarea name=description>An app</textarea><button id=go>Submit</button></form>',
    'a link': '<p>Contact</p><a id=go href="#c">Contact us</a>',
  })) {
    await page.setContent(html);
    expect((await ask(page, { selector: '#go' })).form, why).toBe(false);
  }
});

test('a form service is held on its own page and in a frame', async ({ page }) => {
  await page.route('**/*', r => r.fulfill({ contentType: 'text/html', body: r.request().url().includes('acme')
    ? '<iframe src="https://acme-x.typeform.com/to/abc" width=300 height=200></iframe>' : '<input value="Jo"><button id=go>Submit</button>' }));
  await page.goto('https://docs.google.com/forms/d/e/x/viewform');
  expect(await ask(page, { selector: '#go' })).toMatchObject({ form: true, hosted: true });
  await page.goto('https://docs.google.com/forms/d/x/edit');
  expect((await ask(page, { selector: '#go' })).form, 'editing your own form').toBe(false);
  await page.goto('https://acme.test/contact');
  expect(await ask(page, { selector: 'iframe' })).toMatchObject({ form: true, hosted: true, fields: [] });
});
