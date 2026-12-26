// Signatures (docs/design/signatures.md), from the sender's first click to the
// sealed PDF, through real emails: the test runs its own small mail server and the
// server under test sends to it over SMTP, as it would on a host with no Gmail.
import { test, expect, Page, Browser } from './fixtures';
import net from 'node:net';
import { appDialog } from './app-dialogs';

type Mail = { to: string; subject: string; text: string; attachments: { name: string; data: Buffer }[] };

/** A mail server that accepts everything and keeps it. */
function mailServer(): Promise<{ port: number; mails: Mail[]; close: () => void }> {
  const mails: Mail[] = [];
  const server = net.createServer((s) => {
    let buf = '', data: string | null = null, to = '';
    s.on('error', () => {});
    s.write('220 test ESMTP\r\n');
    s.on('data', (c) => {
      buf += c.toString('latin1');
      for (;;) {
        if (data !== null) {
          const end = buf.indexOf('\r\n.\r\n');
          if (end < 0) return;
          mails.push(parse(to, buf.slice(0, end)));
          buf = buf.slice(end + 5); data = null;
          s.write('250 kept\r\n');
          continue;
        }
        const nl = buf.indexOf('\r\n');
        if (nl < 0) return;
        const line = buf.slice(0, nl);
        buf = buf.slice(nl + 2);
        const verb = line.slice(0, 4).toUpperCase();
        if (verb === 'RCPT') to = /<([^>]*)>/.exec(line)![1];
        if (verb === 'DATA') { data = ''; s.write('354 go\r\n'); } else if (verb === 'QUIT') { s.end('221 bye\r\n'); return; } else s.write('250 ok\r\n');
      }
    });
  });
  return new Promise((ok) => server.listen(0, '127.0.0.1', () => ok({ port: (server.address() as net.AddressInfo).port, mails, close: () => server.close() })));
}
function parse(to: string, raw: string): Mail {
  const b64 = (t: string) => Buffer.from(t.replace(/\s+/g, ''), 'base64');
  const subject = /^Subject: (.*(?:\r\n[ \t].*)*)/m.exec(raw)![1].replace(/\r\n[ \t]+/g, '').replace(/=\?UTF-8\?B\?([^?]+)\?=/gi, (_, x) => b64(x).toString('utf8'));
  const part = (type: string) => { const m = new RegExp(`Content-Type: ${type}[^]*?\\r\\n\\r\\n([^]*?)\\r\\n--`).exec(raw); return m ? b64(m[1]) : Buffer.alloc(0); };
  const attachments = [...raw.matchAll(/Content-Disposition: attachment;[^]*?filename="([^"]+)"[^]*?\r\n\r\n([^]*?)\r\n--/g)].map((m) => ({ name: m[1], data: b64(m[2]) }));
  return { to, subject, text: part('text/plain').toString('utf8'), attachments };
}

/** A two page contract. */
function contract(): Buffer {
  const objs = ['<</Type/Catalog/Pages 2 0 R>>', '<</Type/Pages/Kids[3 0 R 4 0 R]/Count 2/Resources<</Font<</F 5 0 R>>>>>>'];
  const page = (n: number) => `<</Type/Page/Parent 2 0 R/MediaBox[0 0 612 792]/Contents ${n} 0 R>>`;
  const body = (t: string) => { const s = `BT /F 20 Tf 72 700 Td (${t}) Tj ET`; return `<</Length ${s.length}>>stream\n${s}\nendstream`; };
  objs.push(page(6), page(7), '<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>', body('Services agreement'), body('Page two'));
  let out = '%PDF-1.5\n'; const at: number[] = [];
  objs.forEach((o, i) => { at.push(out.length); out += `${i + 1} 0 obj\n${o}\nendobj\n`; });
  const x = out.length;
  return Buffer.from(out + `xref\n0 ${objs.length + 1}\n0000000000 65535 f \n${at.map((a) => String(a).padStart(10, '0') + ' 00000 n \n').join('')}trailer\n<</Size ${objs.length + 1}/Root 1 0 R>>\nstartxref\n${x}\n%%EOF`, 'latin1');
}

let smtp: Awaited<ReturnType<typeof mailServer>>;
test.describe.configure({ mode: 'serial' });
test.beforeAll(async () => { smtp = await mailServer(); });
test.afterAll(() => smtp.close());
test.setTimeout(150_000);

const FROM = 'contracts@contoso.test';
const api = (page: Page, path: string, opts?: { method?: string; json?: unknown }) => page.evaluate(async ([p, o]) => {
  const r = await fetch('/api/signatures' + p, { method: o?.method || 'GET', headers: (window as any)._authHeaders({ 'Content-Type': 'application/json' }), body: o?.json ? JSON.stringify(o.json) : undefined });
  return { status: r.status, body: await r.json() };
}, [path, opts] as const);

async function openSignatures(page: Page, baseURL: string, mail = true) {
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).switchView === 'function' && !!(window as any)._AMUX_AUTH_TOKEN);
  const s = { org: 'Contoso', sender: 'Ada Lovelace', url: baseURL, timestamp: 'off', smtp_host: mail ? '127.0.0.1' : '', smtp_port: String(smtp.port), smtp_from: mail ? FROM : '' };
  expect((await api(page, '/config', { method: 'PUT', json: s })).status).toBe(200);
  await page.evaluate(() => (window as any).switchView('craft'));
  await page.locator('#craft-body .craft-kind', { hasText: 'Signatures' }).click();
  await expect(page.locator('#craft-body h1')).toHaveText('Signatures');
}
const mailTo = async (to: string, subject: RegExp) => {
  await expect.poll(() => smtp.mails.filter((m) => m.to === to && subject.test(m.subject)).length, { timeout: 30_000 }).toBeGreaterThan(0);
  return smtp.mails.filter((m) => m.to === to && subject.test(m.subject)).pop()!;
};
async function newDocument(page: Page, name: string) {
  await page.locator('#craft-bar .craft-new').click();
  const chooser = page.waitForEvent('filechooser');
  await page.locator('.modal-overlay > .sig-sheet').getByRole('button', { name: 'Choose a PDF' }).click();
  await (await chooser).setFiles({ name: name + '.pdf', mimeType: 'application/pdf', buffer: contract() });
  await expect(page.getByLabel('Document title')).toHaveValue(name);
}
const signer = (page: Page, i: number) => page.locator('.sig-card').nth(i);
async function place(page: Page, kind: string, n: number, x: number, y: number) {
  await page.locator('.sig-kind', { hasText: kind }).click();
  const p = page.locator(`.sig-page[data-n="${n}"]`);
  const b = (await p.boundingBox())!;
  await p.click({ position: { x: b.width * x, y: b.height * y } });
}
/** Nothing sticks out sideways. */
const fits = async (page: Page) => expect(await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)).toBeLessThanOrEqual(1);

/** A signer's own browser: no amux sign-in. */
async function signerPage(browser: Browser, url: string, viewport: { width: number; height: number } | null) {
  const c = await browser.newContext({ ignoreHTTPSErrors: true, serviceWorkers: 'block', viewport: viewport || undefined });
  const p = await c.newPage();
  const wrong: string[] = [];
  p.on('console', (m) => { // Playwright's WebKit screenshot adds a stylesheet to the page, and the page's policy refuses it.
    if (m.type() === 'error' && !/^Refused to apply a stylesheet because its hash/.test(m.text())) wrong.push(m.text()); });
  p.on('pageerror', (e) => wrong.push(String(e)));
  await p.goto(url);
  return { p, wrong, close: () => c.close() };
}

test('two people sign by email, in order, and everyone gets the sealed PDF', async ({ page, browser, baseURL }, info) => {
  const tag = info.project.name + Date.now().toString(36), zoe = `zoe-${tag}@fabrikam.test`, sam = `sam-${tag}@contoso.test`, title = 'Services agreement ' + tag;
  await openSignatures(page, baseURL!);
  await newDocument(page, title);
  await signer(page, 0).getByLabel('Name', { exact: true }).fill('Zoë Müller');
  await signer(page, 0).getByLabel('Email', { exact: true }).fill(zoe);
  await page.getByRole('button', { name: 'Add signer' }).click();
  await signer(page, 1).getByLabel('Name', { exact: true }).fill('Sam Lee');
  await signer(page, 1).getByLabel('Email', { exact: true }).fill(sam);
  await fits(page);
  await page.screenshot({ path: info.outputPath('1-people.png') });

  await page.locator('.sig-steps button', { hasText: 'Fields' }).click();
  await expect(page.locator('.sig-page')).toHaveCount(2);
  await place(page, 'Signature', 1, 0.35, 0.3);
  await expect(page.locator('.sig-field')).toHaveCount(1);
  await page.locator('.sig-tools').getByRole('button', { name: 'Done' }).click();
  await place(page, 'Date signed', 1, 0.75, 0.3);
  await page.locator('.sig-tools').getByRole('button', { name: 'Done' }).click();
  await place(page, 'Job title', 1, 0.35, 0.4);
  await page.locator('.sig-tools').getByRole('button', { name: 'Done' }).click();
  await page.locator('.sig-tools').getByLabel('Fields for').selectOption({ label: 'Sam Lee' });
  await place(page, 'Signature', 1, 0.35, 0.5);
  await fits(page);
  await page.screenshot({ path: info.outputPath('2-fields.png') });
  // The keyboard moves it, a point at a time.
  const f = page.locator('.sig-field.sig-on'), before = await f.evaluate((n) => parseFloat(n.style.left));
  await f.press('Shift+ArrowRight');
  expect(await f.evaluate((n) => parseFloat(n.style.left))).toBeGreaterThan(before);

  await page.locator('.sig-steps button', { hasText: 'Send' }).click();
  await page.getByLabel('Message (optional)').fill('Please sign <b>this week</b>.');
  await expect(page.locator('.sig-todo')).toHaveCount(0);
  await fits(page);
  await page.screenshot({ path: info.outputPath('3-send.png') });
  await page.getByRole('button', { name: 'Send to 2 people' }).click();
  const ask = appDialog(page);   // the test server is only on this machine, and the sender is told so
  await expect(ask).toContainText('Only people on your own network');
  await ask.getByRole('button', { name: 'Send anyway' }).click();
  await expect(page.locator('#craft-body h1')).toHaveText(title);
  await expect(page.locator('.sig-person').nth(1)).toContainText('Waiting for their turn');

  const invite = await mailTo(zoe, /^Please sign/);
  expect(invite.text).toContain('Please sign <b>this week</b>.');
  expect(smtp.mails.some((m) => m.to === sam), 'Sam is not asked before it is his turn').toBe(false);

  // Zoë, on her own browser.
  const url = /https?:\/\/\S+\/pub\/sign\/#\S+/.exec(invite.text)![0];
  const z = await signerPage(browser, url, page.viewportSize());
  await expect(z.p.locator('h1')).toHaveText('Ada Lovelace sent you a document to sign');
  expect(z.p.url(), 'the secret is out of the address bar').not.toContain('#');
  await fits(z.p);
  await z.p.screenshot({ path: info.outputPath('4-signer-open.png') });
  await z.p.getByRole('button', { name: 'Email me a code' }).click();
  const code = (await mailTo(zoe, /is your code/)).subject.slice(0, 6);
  await z.p.getByLabel(/Enter the code/).fill(code);
  await expect(z.p.locator('.page')).toHaveCount(2);
  await expect(z.p.locator('.field')).toHaveCount(3);
  await z.p.getByRole('button', { name: 'Start' }).click();
  const pad = z.p.locator('dialog .pad canvas');
  const b = (await pad.boundingBox())!;
  await z.p.mouse.move(b.x + 40, b.y + 120);
  await z.p.mouse.down();
  for (let i = 1; i <= 30; i++) await z.p.mouse.move(b.x + 40 + i * 6, b.y + 100 + Math.sin(i / 2) * 40);
  await z.p.mouse.up();
  await z.p.screenshot({ path: info.outputPath('5-signature.png') });
  await z.p.getByRole('button', { name: 'Use this signature' }).click();
  await z.p.getByRole('button', { name: 'Next' }).click();
  await z.p.locator('dialog input').fill('Chief Executive Officer');
  await z.p.locator('dialog').getByRole('button', { name: 'Done' }).click();
  await fits(z.p);
  await z.p.screenshot({ path: info.outputPath('6-filled.png') });
  await z.p.getByRole('button', { name: 'Finish' }).click();
  await expect(z.p.getByLabel('Your full name')).toHaveValue('Zoë Müller');
  await z.p.locator('dialog .agree input').check();
  await z.p.screenshot({ path: info.outputPath('7-finish.png') });
  await z.p.getByRole('button', { name: 'Sign and finish' }).click();
  await expect(z.p.locator('h1')).toHaveText('You’re done');
  expect(z.wrong, 'no error in the signer\'s browser').toEqual([]);
  await z.close();

  // Sam types his.
  const s = await signerPage(browser, /https?:\/\/\S+\/pub\/sign\/#\S+/.exec((await mailTo(sam, /^Please sign/)).text)![0], page.viewportSize());
  await s.p.getByRole('button', { name: 'Email me a code' }).click();
  await s.p.getByLabel(/Enter the code/).fill((await mailTo(sam, /is your code/)).subject.slice(0, 6));
  await s.p.getByRole('button', { name: 'Start' }).click();
  await s.p.getByRole('tab', { name: 'Type' }).click();
  await s.p.locator('dialog .styles button').nth(1).click();
  await s.p.screenshot({ path: info.outputPath('8-typed.png') });
  await s.p.getByRole('button', { name: 'Use this signature' }).click();
  await s.p.getByRole('button', { name: 'Finish' }).click();
  await s.p.locator('dialog .agree input').check();
  await s.p.getByRole('button', { name: 'Sign and finish' }).click();
  await expect(s.p.locator('h1')).toHaveText('You’re done');
  await s.close();

  // The sender's page follows without a reload.
  await expect(page.locator('.sig-doc-head .sig-tag')).toHaveText('Completed', { timeout: 30_000 });
  await expect(page.locator('.sig-history')).toContainText('Zoë Müller signed');
  await expect(page.locator('.sig-page')).toHaveCount(3);
  await expect(page.locator('#craft-view')).not.toContainText(/null|undefined|NaN/);
  await fits(page);
  await page.screenshot({ path: info.outputPath('9-completed.png'), fullPage: true });
  const down = page.waitForEvent('download');
  await page.locator('#craft-bar').getByRole('button', { name: 'Signed PDF' }).click();
  expect((await down).suggestedFilename()).toBe(`${title} (signed).pdf`);

  const copies = await Promise.all([zoe, sam, FROM].map((to) => mailTo(to, new RegExp('^Signed by everyone.*' + tag))));
  for (const m of copies) expect(m.attachments[0].name).toBe(`${title} (signed).pdf`);
  const id = (await api(page, '')).body.documents.find((d: any) => d.title === title).id;
  const record = (await api(page, `/${id}/audit`)).body;
  expect(record).toMatchObject({ history_whole: true, finished_file: { unchanged: true, seal: { sealed: true, intact: true } } });

  // Anyone holding a copy can check it, and a changed copy fails.
  const c = await signerPage(browser, baseURL + '/pub/sign/#check', page.viewportSize());
  await c.p.getByLabel('Signed PDF').setInputFiles({ name: 'a.pdf', mimeType: 'application/pdf', buffer: copies[0].attachments[0].data });
  await expect(c.p.locator('main')).toContainText('This is the signed document, unchanged.');
  const bad = Buffer.from(copies[0].attachments[0].data); bad[bad.length - 60] ^= 1;
  await c.p.getByLabel('Signed PDF').setInputFiles({ name: 'b.pdf', mimeType: 'application/pdf', buffer: bad });
  await expect(c.p.locator('main')).toContainText('does not match any document');
  await c.close();
});

test('with no email account: a passcode, a copied link, and declining with a reason', async ({ page, browser, baseURL }, info) => {
  const title = 'Passcode ' + info.project.name + Date.now().toString(36);
  await openSignatures(page, baseURL!, false);
  await newDocument(page, title);
  await expect(signer(page, 0).getByLabel('Passcode', { exact: true }), 'no email means a passcode').toBeVisible();
  await signer(page, 0).getByLabel('Name', { exact: true }).fill('Kai Ode');
  await signer(page, 0).getByLabel('Email', { exact: true }).fill('kai@fabrikam.test');
  await signer(page, 0).getByLabel('Passcode', { exact: true }).fill('blue otter 9');
  await page.locator('.sig-steps button', { hasText: 'Fields' }).click();
  await expect(page.locator('.sig-page')).toHaveCount(2);
  await place(page, 'Signature', 1, 0.4, 0.4);
  await page.locator('.sig-steps button', { hasText: 'Send' }).click();
  await page.getByRole('button', { name: 'Send to Kai Ode' }).click();
  await appDialog(page).getByRole('button', { name: 'Send anyway' }).click();
  await expect(page.locator('.sig-doc-head .sig-tag')).toHaveText('Waiting');
  const id = (await api(page, '')).body.documents.find((d: any) => d.title === title).id;
  const link = (await api(page, `/${id}/signers/1/link`, { method: 'POST' })).body.url;
  const k = await signerPage(browser, link, page.viewportSize());
  await k.p.getByLabel('Passcode').fill('wrong one');
  await k.p.getByRole('button', { name: 'Open document' }).click();
  await expect(k.p.locator('.err')).toHaveText('That passcode isn\'t right.');
  await k.p.getByLabel('Passcode').fill('blue otter 9');
  await k.p.getByRole('button', { name: 'Open document' }).click();
  await k.p.getByRole('button', { name: 'Decline' }).click();
  await k.p.getByLabel(/Why/).fill('The price is wrong');
  await k.p.getByRole('button', { name: 'Decline to sign' }).click();
  await expect(k.p.locator('h1')).toHaveText('You declined to sign');
  await k.close();
  await expect(page.locator('.sig-doc-head .sig-tag')).toHaveText('Declined', { timeout: 20_000 });
  await expect(page.locator('#craft-body')).toContainText('The price is wrong');
});

test('every control is big enough for a thumb on a phone', async ({ page, baseURL }, info) => {
  test.skip(page.viewportSize()!.width > 700, 'phones');
  await openSignatures(page, baseURL!);
  await newDocument(page, 'Touch ' + info.project.name + Date.now().toString(36));
  for (const step of ['People', 'Fields', 'Send']) {
    await page.locator('.sig-steps button', { hasText: step }).click();
    const small = await page.locator('#craft-view').evaluate((v) => [...v.querySelectorAll('button, select, input:not([type=checkbox])')].filter((b) => (b as HTMLElement).offsetParent && getComputedStyle(b).visibility !== 'hidden')
      .map((b) => ({ t: (b.getAttribute('aria-label') || b.textContent || '').trim().slice(0, 30), h: Math.round(b.getBoundingClientRect().height) })).filter((b) => b.h < 44));
    expect(small, step).toEqual([]);
    await fits(page);
  }
});
