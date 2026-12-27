// The CRM tab, as the owner uses it (docs/design/crm.md; owner 2026-11-23:
// "build the CRM tab ... globally accessible in the amux worker list page ...
// clean on mobile ... all the capabilities needed to continue all our gtm
// shit, it should automatically sync", with contact info, ICP grade and
// lookalikes). Real server, real API, driven through the page.
import { test, expect, Page } from './fixtures';
import { cleanup } from './teardown';

const api = (page: Page, method: string, path: string, body?: any) => page.evaluate(async ([m, p, b]) => {
  const r = await fetch('/api/crm' + p, { method: m, headers: (window as any)._authHeaders(b ? { 'Content-Type': 'application/json' } : {}), body: b ? JSON.stringify(b) : undefined });
  return { status: r.status, body: await r.json().catch(() => ({})) };
}, [method, path, body] as const);

// A section: the rail on a desktop, the first chips of the one row on a phone.
async function crmView(page: Page, label: string) {
  if (!(await page.locator('#crm-view').isVisible())) await page.locator('#tab-crm').click();
  const item = page.locator('#crm-nav .crm-nav-item:visible, #crm-chips .crm-vchip:visible').filter({ hasText: label }).first();
  await item.click();
  await expect(item).toHaveClass(/\bon\b/);
}

// The CRM's Outbound entry opens the Outbound tab's one list, filtered to CRM
// touches (owner, MSG-131209: "make sure crm and outbound are in sync").
async function crmOutbound(page: Page, q = '') {
  if (!(await page.locator('#crm-view').isVisible())) await page.locator('#tab-crm').click();
  await page.locator('#crm-nav .crm-nav-item:visible, #crm-chips .crm-vchip:visible').filter({ hasText: 'Outbound' }).first().click();
  await expect(page.locator('#outbound-view')).toBeVisible();
  await expect(page.locator('#ob-kind .ob-kind-chip')).toHaveText(/From CRM/);
  await page.evaluate('_obLoad(true)');   // touches seeded a moment ago: the tab polls every 30 s
  await page.locator('.ob-search').fill(q);
}
const obRow = (page: Page, touchId: string) => page.locator(`#ob-list .ob-row[data-ref="crm:${touchId}"]`);
// Back from the CRM record of a touch: the phone's back button, else the CRM entry.
async function backToOutbound(page: Page, q = '') {
  const back = page.locator('#crm-drawer .crm-back');
  if (await back.isVisible()) { await back.click(); await expect(page.locator('#outbound-view')).toBeVisible(); await page.evaluate('_obLoad(true)'); }
  else await crmOutbound(page, q);
  // A phone comes back to the draft it left; its own back button shows the list.
  if (await page.locator('.ob-back').isVisible()) await page.locator('.ob-back').click();
}

async function openCrm(page: Page, view = 'People') {
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).switchView === 'function');
  await page.locator('#tab-crm').click();
  await expect(page.locator('#crm-view')).toBeVisible();
  await crmView(page, view);
}

test('a person is added, graded, linked to a company with lookalikes, a deal and a follow-up', async ({ page }, info) => {
  test.setTimeout(120_000);
  const R = info.project.name + '-' + Math.random().toString(36).slice(2, 6);
  const person = 'Ada Crm ' + R, company = 'Acme ' + R, email = `ada.${R}@acme-${R}.io`;
  await openCrm(page);

  // + New, as a person: contact info in, and the drawer opens on them.
  await page.locator('.crm-new').click();
  await page.locator('#crm-new-name').fill(person);
  await page.locator('#crm-new-email').fill(email);
  await page.locator('#crm-new-phone').fill('+1 (212) 555-0100');
  await page.locator('#crm-new-company').fill(company);
  await page.locator('#crm-new-linkedin').fill('linkedin.com/in/ada-' + R);
  await page.locator('#crm-drawer .btn.primary', { hasText: 'Add' }).click();
  const drawer = page.locator('#crm-drawer .cx-drawer');
  await expect(drawer.locator('.cx-dhead .crm-name')).toHaveText(person);
  await expect(drawer.locator('a[href^="mailto:"]')).toHaveAttribute('href', 'mailto:' + email);
  await expect(drawer.locator('a[href^="tel:"]')).toHaveAttribute('href', 'tel:+12125550100');
  await expect(drawer.locator('a', { hasText: 'LinkedIn' })).toHaveAttribute('href', 'https://linkedin.com/in/ada-' + R);
  await expect(drawer.locator('.crm-link', { hasText: company })).toBeVisible();   // the company was made and linked

  // ICP grade B, with why: the list says B.
  await drawer.locator('.crm-grades .cx-filter', { hasText: /^B$/ }).click();
  await expect(drawer.locator('.crm-grades .cx-filter.on')).toHaveText('B');
  await drawer.locator('textarea[aria-label="Why this grade"]').fill('Media team, 200 people, video search pain');
  await drawer.locator('textarea[aria-label="Why this grade"]').blur();
  await expect(page.locator('#crm-list .crm-row', { hasText: person }).locator('.crm-grade')).toHaveText('B');

  // Its company: add a lookalike, which reads back from the other side too.
  await drawer.locator('.crm-link', { hasText: company }).click();
  await expect(drawer.locator('.cx-dhead .crm-name')).toHaveText(company);
  await expect(drawer.locator('.crm-row', { hasText: person })).toBeVisible();
  await drawer.locator('#crm-look-name').fill('Beta ' + R);
  await drawer.locator('#crm-look-domain').fill(`beta-${R}.dev`);
  await drawer.locator('button', { hasText: 'Add lookalike' }).click();
  await expect(drawer.locator('.crm-row', { hasText: 'Beta ' + R })).toBeVisible();
  await drawer.locator('.crm-row', { hasText: 'Beta ' + R }).click();
  await expect(drawer.locator('.cx-dhead .crm-name')).toHaveText('Beta ' + R);
  await expect(drawer.locator('.crm-row', { hasText: company })).toBeVisible();
  await page.locator('#crm-drawer .cx-x').click();

  // A deal on the company, moved to demo.
  await crmView(page, 'Deals');
  await page.locator('.crm-new').click();
  await page.locator('#crm-new-title').fill('Pilot ' + R);
  await page.locator('#crm-new-account').fill(company);
  await page.locator('#crm-new-amount').fill('12000');
  await page.locator('#crm-drawer .btn.primary', { hasText: 'Add' }).click();
  await expect(drawer.locator('.cx-dhead .crm-name')).toHaveText('Pilot ' + R);
  await drawer.locator('#crmf-stage').selectOption('demo');
  await page.locator('#crm-drawer .cx-x').click();
  await expect(page.locator('#crm-list .crm-stage-h', { hasText: 'demo' })).toBeVisible();
  await expect(page.locator('#crm-list .crm-row', { hasText: 'Pilot ' + R })).toContainText('USD 12,000');
  // The save is still in flight here, and the heading above can be another test's deal.
  const pilot = async () => (await api(page, 'GET', '/deals')).body.find((d: any) => d.title === 'Pilot ' + R);
  await expect.poll(async () => (await pilot()).stage).toBe('demo');
  const deal = await pilot();
  expect(deal.account_name).toBe(company);

  // A follow-up due today shows under Follow-ups.
  await crmView(page, 'People');
  await page.locator('#as-crm').fill(person);
  await page.locator('#crm-list .crm-row', { hasText: person }).click();
  const today = await page.evaluate(() => (window as any)._crmToday());
  await drawer.locator('#crm-ix-type').selectOption('call');
  await drawer.locator('#crm-ix-notes').fill('Intro call, wants a demo');
  await drawer.locator('#crm-ix-fu').fill(today);
  await drawer.locator('button', { hasText: 'Log it' }).click();
  await expect(drawer.locator('.crm-ix', { hasText: 'Intro call, wants a demo' })).toBeVisible();
  await page.locator('#crm-drawer .cx-x').click();
  await page.locator('#as-crm').fill('');
  await crmView(page, 'Follow-ups');
  await expect(page.locator('#crm-list .crm-row', { hasText: person })).toBeVisible();

  // The same email again opens the existing person instead of a duplicate.
  await crmView(page, 'People');
  await page.locator('.crm-new').click();
  await page.locator('#crm-new-name').fill('Ada Again');
  await page.locator('#crm-new-email').fill(email.toUpperCase());
  await page.locator('#crm-drawer .btn.primary', { hasText: 'Add' }).click();
  await expect(drawer.locator('.cx-dhead .crm-name')).toHaveText(person);
  const people = await api(page, 'GET', '/contacts?q=' + encodeURIComponent('Ada'));
  expect(people.body.filter((p: any) => (p.email || '').toLowerCase() === email.toLowerCase()).length).toBe(1);
  await page.screenshot({ path: test.info().outputPath('crm-person.png') });
});

test('a change made elsewhere shows on an open CRM page without a reload', async ({ page, browser, baseURL }, info) => {
  test.skip(info.project.name !== 'desktop', 'the realtime path is the same on every width');
  const R = Math.random().toString(36).slice(2, 7);
  await openCrm(page);
  // A second device, or a worker: writes through the API.
  const ctx = await browser.newContext({ baseURL, ignoreHTTPSErrors: true,
    storageState: { cookies: [], origins: [{ origin: baseURL!, localStorage: [{ name: 'amux_walkthrough_done', value: '1' }, { name: 'amux_cloud_offer', value: '{"dismissed":1}' }] }] } });
  try {
    const other = await ctx.newPage();
    await other.goto('/');
    await other.waitForFunction(() => typeof (window as any)._authHeaders === 'function');
    const made = await api(other, 'POST', '/contacts', { name: 'Remote Person ' + R, email: `remote.${R}@example.com` });
    expect(made.status).toBe(201);
    await expect(page.locator('#crm-list .crm-row', { hasText: 'Remote Person ' + R })).toBeVisible({ timeout: 10_000 });
  } finally {
    await cleanup('close the second browser context', () => ctx.close());
  }
});

// gtm-engine imported 4,292 LinkedIn connections: the list comes a page at a time.
test('a long list comes 200 at a time, and Show more brings the next page', async ({ page }, info) => {
  test.skip(info.project.name !== 'desktop', 'paging is the same on every width');
  test.setTimeout(120_000);
  await openCrm(page);
  const R = Math.random().toString(36).slice(2, 7);
  await page.evaluate(async (r) => {
    const h = (window as any)._authHeaders({ 'Content-Type': 'application/json' });
    for (let i = 0; i < 205; i++) await fetch('/api/crm/contacts', { method: 'POST', headers: h, body: JSON.stringify({ name: 'Page ' + r + ' ' + i }) });
  }, R);
  await page.locator('#as-crm').fill('Page ' + R);
  await expect(page.locator('#crm-list .crm-row')).toHaveCount(200);
  await page.locator('.crm-more').click();
  await expect(page.locator('#crm-list .crm-row')).toHaveCount(205);
  await expect(page.locator('.crm-more')).toHaveCount(0);
});

// A worker updating the CRM while the owner types does not wipe the field.
test('a refresh from elsewhere does not rebuild a field being typed in', async ({ page }) => {
  const R = Math.random().toString(36).slice(2, 7);
  await openCrm(page);
  await page.locator('#as-crm').fill(R);   // this test's own rows, whatever else is in the CRM
  const made = await api(page, 'POST', '/contacts', { name: 'Typing ' + R, email: `typing.${R}@example.com` });
  await page.evaluate(id => (window as any)._crmOpen('person', id), made.body.id);
  const notes = page.locator('#crm-drawer textarea[aria-label="Why this grade"]');
  await notes.click();
  await notes.pressSequentially('half typed');
  await page.waitForTimeout(1500);   // the refresh for this test's own person is over
  await api(page, 'POST', '/contacts', { name: 'Elsewhere ' + R, email: `elsewhere.${R}@example.com` });   // a write elsewhere
  await expect(page.locator('#crm-list .crm-row', { hasText: 'Elsewhere ' + R })).toBeVisible({ timeout: 10_000 });
  await expect(notes).toHaveValue('half typed');
  await expect(notes).toBeFocused();

  // A refresh whose fetch is still in flight when the owner starts typing
  // must not land over the field either (CI 45299042749, mobile).
  await notes.blur();
  let release!: () => void;
  const held = new Promise<void>(r => { release = r; });
  await page.route('**/api/crm/contacts/' + made.body.id, async route => { await held; await route.continue(); });
  await api(page, 'POST', '/contacts', { name: 'Later ' + R, email: `later.${R}@example.com` });
  await expect(page.locator('#crm-list .crm-row', { hasText: 'Later ' + R })).toBeVisible({ timeout: 10_000 });
  await notes.click();
  await notes.fill('typed mid-fetch');
  release();
  await page.waitForTimeout(500);
  await expect(notes).toHaveValue('typed mid-fetch');
  await page.unroute('**/api/crm/contacts/' + made.body.id);
});

// Owner, 2026-11-23: "a very agentic-oriented CRM": channels an agent reaches
// and watches, touches it plans and does, and the owner approves what goes out.
test('a worker plans a touch, the owner approves it, the worker records it done, and a watched channel reports into the timeline', async ({ page }, info) => {
  test.setTimeout(90_000);
  const R = info.project.name + '-' + Math.random().toString(36).slice(2, 6);
  await openCrm(page);
  const made = await api(page, 'POST', '/contacts', { name: 'Agent Target ' + R, email: `target.${R}@example.com`, linkedin: 'linkedin.com/in/target-' + R });
  const id = made.body.id;
  // A worker: plans a LinkedIn DM with a draft (its own session header).
  const asWorker = (m: string, p: string, b?: any) => page.evaluate(async ([mm, pp, bb]) => {
    const r = await fetch('/api/crm' + pp, { method: mm, headers: (window as any)._authHeaders({ 'Content-Type': 'application/json', 'X-Amux-Session': 'gtm-engine' }), body: bb ? JSON.stringify(bb) : undefined });
    return { status: r.status, body: await r.json().catch(() => ({})) };
  }, [m, p, b] as const);
  const t = await asWorker('POST', '/touches', { contact_id: id, channel: 'linkedin', action: 'dm', body: 'Hi, saw your post on video search ' + R });
  expect(t.status).toBe(201);
  expect((await asWorker('POST', '/touches/' + t.body.id + '/done', { result: 'sent' })).body.code).toBe('not_approved');
  // The owner's queue shows it; Approve hands it to the worker.
  await crmOutbound(page, 'video search ' + R);
  const card = obRow(page, t.body.id);
  await expect(card).toContainText('Agent Target ' + R);
  await card.click();
  const detail = page.locator('#ob-detail');
  await expect(detail.locator('.ob-body')).toContainText('video search ' + R);
  await detail.locator('.ob-approve').click();
  await expect(card).toHaveCount(0);
  await page.locator('.ob-search').fill('');
  const ev = await page.evaluate(async () => (await fetch('/api/subscriptions/events?type=crm.touch.approved', { headers: (window as any)._authHeaders() })).json().catch(() => ({})));
  void ev;
  expect((await asWorker('POST', '/touches/' + t.body.id + '/done', { result: 'sent', result_url: 'https://www.linkedin.com/messaging/' })).status).toBe(200);
  // A watched careers page: the first check records, the second reports what is new.
  await crmView(page, 'People');
  await page.locator('#as-crm').fill('Agent Target ' + R);
  await page.locator('#crm-list .crm-row', { hasText: 'Agent Target ' + R }).click();
  const drawer = page.locator('#crm-drawer .cx-drawer');
  await drawer.locator('#crm-ch-kind').selectOption('careers');
  await drawer.locator('#crm-ch-where').fill('https://example.com/careers-' + R);
  await drawer.locator('#crm-ch-w').check();
  await drawer.locator('.crm-form button', { hasText: 'Add' }).first().click();
  await expect(drawer.locator('.crm-ch', { hasText: 'careers' })).toContainText('watched');
  const chans = await api(page, 'GET', '/channels?owner_kind=contact&owner_id=' + id);
  const ch = chans.body[0].id;
  await asWorker('POST', '/channels/' + ch + '/observed', { items: [{ title: 'Video Engineer' }] });
  const second = await asWorker('POST', '/channels/' + ch + '/observed', { items: [{ title: 'Video Engineer' }, { title: 'Head of Search ' + R }] });
  expect(second.body.changed).toBe(true);
  // The timeline has the done DM and the new posting, without a reload.
  await expect(drawer.locator('.crm-ix', { hasText: 'Head of Search ' + R })).toBeVisible({ timeout: 10_000 });
  await expect(drawer.locator('.crm-touch', { hasText: 'video search ' + R })).toContainText('done');
  await expect(drawer.locator('.crm-ix', { hasText: 'linkedin dm' })).toBeVisible();
  await page.screenshot({ path: test.info().outputPath('crm-agent.png') });
});

// The voice (owner 2026-11-24: "a voice that we're able to capture and adhere
// to throughout each of these engagements and touchpoints"): a worker's draft
// that breaks it is refused with what broke; sent anyway with a reason, the
// owner's card says what broke and why, before Approve.
test('a draft that breaks the voice is refused, and one sent anyway shows why on the card', async ({ page }, info) => {
  const R = info.project.name + '-' + Math.random().toString(36).slice(2, 6);
  await openCrm(page);
  const asWorker = (m: string, p: string, b?: any) => page.evaluate(async ([mm, pp, bb]) => {
    const r = await fetch('/api/crm' + pp, { method: mm, headers: (window as any)._authHeaders({ 'Content-Type': 'application/json', 'X-Amux-Session': 'gtm-engine' }), body: bb ? JSON.stringify(bb) : undefined });
    return { status: r.status, body: await r.json().catch(() => ({})) };
  }, [m, p, b] as const);
  const v = await api(page, 'POST', '/voices', { sender: 'e2e-' + R, name: 'e2e', rules: { channels: { 'slack/dm': { max_chars: 30 } } } });
  expect(v.status).toBe(201);
  const made = await api(page, 'POST', '/contacts', { name: 'Voice Target ' + R, email: `voice.${R}@example.com` });
  const text = 'A slack answer that runs well past thirty characters ' + R;
  const draft = { contact_id: made.body.id, channel: 'slack', action: 'dm', voice: v.body.id, body: text };
  const refused = await asWorker('POST', '/touches', draft);
  expect(refused.status).toBe(422);
  expect(refused.body.code).toBe('crm_touch_voice');
  expect(refused.body.error).toContain('slack/dm is at most 30');
  const kept = await asWorker('POST', '/touches', { ...draft, voice_override: 'their thread asked for detail' });
  expect(kept.status).toBe(201);
  await crmOutbound(page, R);
  // Kept past the voice with a reason: it can be approved (not blocked), and the full review says what broke and why.
  const row = obRow(page, kept.body.id);
  await expect(row.locator('.ob-blocked-pill')).toHaveCount(0);
  await row.click();
  await expect(page.locator('#ob-detail .ob-approve')).toBeEnabled();
  await page.locator('#ob-detail .ob-crm-review').click();
  const review = page.locator('#crm-drawer .crm-touch-detail');
  await expect(review.locator('.crm-check.bad', { hasText: 'Voice' })).toContainText('slack/dm is at most 30');
  await expect(review).toContainText('Sent as written because: their thread asked for detail');
  await expect(review.locator('.crm-approve')).toBeEnabled();
});

// Outbound (owner 2026-11-24: "use every crm feature for amux outbound ...
// effective personal timely", "multiple touch points too offline and online").
test('a sequence mixes online and offline steps: step 1 drafted from a template, approved, the next planned, a letter recorded done', async ({ page }, info) => {
  test.setTimeout(90_000);
  const R = info.project.name + '-' + Math.random().toString(36).slice(2, 6);
  await openCrm(page);
  const made = await api(page, 'POST', '/contacts', { name: 'Seq Target ' + R, email: `seq.${R}@example.com`, company: 'Acme ' + R, role: 'CTO' });
  const id = made.body.id;
  const asWorker = (m: string, p: string, b?: any) => page.evaluate(async ([mm, pp, bb]) => {
    const r = await fetch('/api/crm' + pp, { method: mm, headers: (window as any)._authHeaders({ 'Content-Type': 'application/json', 'X-Amux-Session': 'amux-gtm' }), body: bb ? JSON.stringify(bb) : undefined });
    return { status: r.status, body: await r.json().catch(() => ({})) };
  }, [m, p, b] as const);
  const seq = await asWorker('POST', '/sequences', { name: 'Outbound ' + R, goal: 'book a demo', steps: [
    { day: 0, channel: 'email', action: 'email', template: 'Hi {first_name}, a note for the {role} of {company} ' + R },
    { day: 0, channel: 'post', action: 'letter' }] });
  expect(seq.status).toBe(201);
  const en = await asWorker('POST', '/sequences/' + seq.body.id + '/enroll', { contact_ids: [id] });
  expect(en.body.enrolled.length).toBe(1);
  // A second open email to the same person is refused, with the open one named.
  const dup = await asWorker('POST', '/touches', { contact_id: id, channel: 'email', action: 'email', body: 'again' });
  expect([dup.status, dup.body.code]).toEqual([409, 'crm_touch_duplicate']);
  // The owner sees the filled draft, with its sequence and step, and approves it.
  const t1 = en.body.enrolled[0].touch_id;
  // The sequence's item is named for the sequence, not the person.
  await crmOutbound(page, 'Outbound ' + R);
  // A sequence is one Outbound item, approved once for every step (186005a81).
  await expect(obRow(page, t1), 'its drafts are not listed one by one').toHaveCount(0);
  await obRow(page, seq.body.id).click();
  const ap = page.locator('#ob-detail .seq-ap');
  await expect(ap.locator('.seq-ap-step')).toHaveCount(2);
  await expect(ap.locator('.seq-ap-step').first()).toContainText('Email email · day +0');
  await expect(page.locator('#ob-detail')).toContainText(t1);
  expect((await api(page, 'GET', '/touches?contact_id=' + id)).body.find((x: any) => x.id === t1).body).toBe('Hi Seq, a note for the CTO of Acme ' + R + ' ' + R);
  await ap.locator('.seq-approve').click();
  await expect.poll(async () => (await api(page, 'GET', '/touches?contact_id=' + id)).body.find((x: any) => x.id === t1)?.status).toBe('approved');
  expect((await asWorker('POST', '/touches/' + en.body.enrolled[0].touch_id + '/done', { result: 'sent' })).body.touch.next_touch).toBeTruthy();
  // Step 2, a letter by post, is planned; drafted, approved, then recorded done from the tab.
  const touches = await api(page, 'GET', '/touches?contact_id=' + id);
  const letter = touches.body.find((t: any) => t.step === 2);
  expect([letter.channel, letter.action, letter.status]).toEqual(['post', 'letter', 'planned']);
  await asWorker('PATCH', '/touches/' + letter.id, { body: 'Handwritten card with the amux sticker ' + R });
  await api(page, 'POST', '/touches/' + letter.id + '/approve');
  await crmView(page, 'People');
  await page.locator('#as-crm').fill('Seq Target ' + R);
  await page.locator('#crm-list .crm-row', { hasText: 'Seq Target ' + R }).click();
  const drawer = page.locator('#crm-drawer .cx-drawer');
  const lc = drawer.locator('.crm-touch', { hasText: 'amux sticker ' + R });
  await lc.locator('button', { hasText: 'Done' }).click();
  await expect(lc).toContainText('done', { timeout: 10_000 });
  // The Sequences view shows it with its steps.
  await page.locator('#crm-drawer .cx-drawer-close, #crm-drawer [aria-label="Close"]').first().click().catch(() => {});
  await crmView(page, 'Sequences');
  const row = page.locator('#crm-list .crm-row', { hasText: 'Outbound ' + R });
  await expect(row).toContainText('email email · day 0 post letter');
  // The brief: one read with the person, activity and touches.
  const brief = await api(page, 'GET', '/contacts/' + id + '/brief');
  expect([brief.status, brief.body.can_reach.ok, brief.body.touches.length]).toEqual([200, true, 2]);
  await page.screenshot({ path: test.info().outputPath('crm-sequence.png') });
});

// Phone: one row of controls above the list, and the list gets the screen.
test('on a phone the CRM has one row of controls and the list fills the screen', async ({ page }, info) => {
  test.skip(info.project.name !== 'mobile', 'the 375 px layout');
  await openCrm(page);
  const bar = await page.locator('#crm-bar').boundingBox();
  const list = await page.locator('#crm-list').boundingBox();
  const vh = page.viewportSize()!.height;
  expect(bar!.height, 'one row').toBeLessThanOrEqual(64);
  for (const sel of ['#as-crm', '#crm-chips', '.crm-new']) {
    const b = await page.locator(sel).boundingBox();
    expect(b!.y + b!.height / 2, sel + ' sits in the one bar').toBeGreaterThan(bar!.y);
    expect(b!.y + b!.height / 2, sel + ' sits in the one bar').toBeLessThan(bar!.y + bar!.height);
  }
  expect(list!.height, 'the list gets at least half the screen').toBeGreaterThanOrEqual(vh / 2);
  const newBtn = await page.locator('.crm-new').boundingBox();
  expect(newBtn!.height, 'touch target').toBeGreaterThanOrEqual(44);
  await page.locator('.crm-new').click();
  const d = await page.locator('#crm-drawer .cx-drawer').boundingBox();
  expect(Math.round(d!.width), 'the drawer is the full width').toBe(page.viewportSize()!.width);
  await page.screenshot({ path: test.info().outputPath('crm-phone-new.png') });
});

// Owner, 2026-11-27: "Enhance the crm in amux ux ... the goal is agentic crm
// powered by workers". The CRM's Outbound entry is the Outbound tab filtered to
// CRM touches (owner, MSG-131209: "make sure crm and outbound are in sync"):
// one list, so a draft has the same state, count and actions wherever it is
// seen. The owner reads a draft, opens its full review (brief, checks, edit),
// approves once on a double tap, declines the next with a note the worker
// reads, and a blocked one says why. Activity lists the events workers
// subscribe to.
test('outbound review: a draft is read with its brief and checks, edited, approved once on a double tap, the next declined with a note, and both land in history and activity', async ({ page, request }, info) => {
  test.setTimeout(120_000);
  const R = info.project.name + '-' + Math.random().toString(36).slice(2, 6);
  const W = 'crm-e2e-' + R;
  await openCrm(page);
  const asWorker = (m: string, p: string, b?: any) => page.evaluate(async ([mm, pp, bb, w]) => {
    const r = await fetch('/api/crm' + pp, { method: mm, headers: (window as any)._authHeaders({ 'Content-Type': 'application/json', 'X-Amux-Session': w }), body: bb ? JSON.stringify(bb) : undefined });
    return { status: r.status, body: await r.json().catch(() => ({})) };
  }, [m, p, b, W] as const);
  const person = async (name: string, extra: any = {}) => (await api(page, 'POST', '/contacts', { name, email: `${name.split(' ')[0].toLowerCase()}.${R}@renderwell-${R}.io`, company: 'Renderwell ' + R, role: 'Founder', icp_grade: 'A', notes: 'Starred amux after exploring tools for concurrent coding sessions ' + R, linkedin: `linkedin.com/in/${name.split(' ')[0].toLowerCase()}-${R}`, ...extra })).body.id;
  const nina = await person('Nina Park'), jon = await person('Jon Bell'), sam = await person('Sam Reed');
  const draft = async (id: string, text: string) => { const t = await asWorker('POST', '/touches', { contact_id: id, channel: 'linkedin', action: 'dm', body: text }); expect(t.status).toBe(201); return t.body.id; };
  // Sam's first: waiting drafts list oldest first, so Jon's is the one after Nina's.
  const tSam = await draft(sam, 'Hey Sam ' + R);
  const tNina = await draft(nina, 'Hey Nina, saw you starred amux ' + R);
  const tJon = await draft(jon, 'Hey Jon, how do you hand off agent work ' + R);
  // Sam opts out after the draft was written: it can no longer go out.
  expect((await api(page, 'PATCH', '/contacts/' + sam, { unsubscribed: true })).status).toBe(200);
  // A held message that is not a CRM touch: the CRM filter must leave it out of the counts.
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const held = await request.post('/api/outbound', { headers: { ...auth, 'X-Amux-Session': W }, data: { channel: 'x', action: 'dm', to: '@crm_e2e', target_url: 'https://x.com/messages/compose', text: 'Not a CRM touch ' + R, reason: 'count check' } });
  expect(held.status(), await held.text()).toBe(202);
  const heldId = (await held.json()).id as string;

  try {
    // One list: Nina and Jon can go out, Sam's is blocked and says why.
    await crmOutbound(page, R);
    const rows = page.locator('#ob-list .ob-row');
    await expect(rows).toHaveCount(3);
    await expect(page.locator('#ob-list .ob-row[data-ref="outbound:' + heldId + '"]'), 'the CRM filter leaves other messages out').toHaveCount(0);
    await expect(obRow(page, tSam).locator('.ob-blocked-pill')).toHaveText('blocked');
    await obRow(page, tSam).click();
    const detail = page.locator('#ob-detail');
    await expect(detail.locator('.ob-blocked')).toContainText('they unsubscribed');
    await expect(detail.locator('.ob-approve')).toBeDisabled();
    await expect(detail).not.toContainText('Fix it in the CRM tab');
    if (await page.locator('.ob-back').isVisible()) await page.locator('.ob-back').click();

    // The CRM entry's badge and the Outbound tab's "Needs approval" for CRM
    // touches are one number. Other specs on this server draft touches
    // meanwhile, so each poll reads both after one refresh and compares them
    // with the server's summary read in the same poll.
    await expect.poll(async () => {
      await page.evaluate('Promise.all([_obLoad(true), _crmLoad()])');
      const s = (await api(page, 'GET', '/summary')).body;
      const got = await page.evaluate(() => [
        document.querySelector('#crm-nav .crm-nav-item[data-v="outbound"] .crm-nav-n')?.textContent || '0',
        document.querySelector('.ob-view[data-v="needs"] .ob-count')?.textContent || '',
      ]);
      const want = [String(s.outbound_needs), String(s.outbound_needs)];
      return JSON.stringify(got) === JSON.stringify(want) ? 'match' : `crm badge, outbound count ${got} vs server ${want}`;
    }, { timeout: 15_000 }).toBe('match');

    // Nina's draft: the full review has the message, who she is, and what it passed.
    await obRow(page, tNina).click();
    await expect(obRow(page, tNina)).toHaveClass(/\bopen\b/);
    await expect(detail.locator('.ob-body')).toHaveText('Hey Nina, saw you starred amux ' + R);
    await detail.locator('.ob-crm-review').click();
    const review = page.locator('#crm-drawer .crm-touch-detail');
    await expect(review.locator('.crm-dtitle')).toHaveText('Hey Nina, saw you starred amux ' + R);
    await expect(review.locator('.crm-card', { hasText: 'Contact brief' })).toContainText('Renderwell ' + R);
    await expect(review.locator('.crm-card', { hasText: 'Contact brief' })).toContainText('concurrent coding sessions');
    await expect(review.locator('.crm-card', { hasText: 'Sequence and checks' })).toContainText('One-off touch · drafted by ' + W);
    await expect(review.locator('.crm-check', { hasText: 'Channel verified' })).toHaveClass(/\bok\b/);

    // Edit the draft; the saved text is what the worker sends, and Outbound shows it.
    await review.locator('button', { hasText: 'Edit draft' }).click();
    await review.locator('#crm-edit-body').fill('Hey Nina, thanks for the star. What do you run in amux? ' + R);
    await review.locator('button', { hasText: 'Save draft' }).click();
    await expect(review.locator('.crm-msg')).toHaveText('Hey Nina, thanks for the star. What do you run in amux? ' + R);
    expect((await api(page, 'GET', '/touches?contact_id=' + nina)).body[0].body).toBe('Hey Nina, thanks for the star. What do you run in amux? ' + R);
    await backToOutbound(page, R);
    await obRow(page, tNina).click();
    await expect(detail.locator('.ob-body')).toHaveText('Hey Nina, thanks for the star. What do you run in amux? ' + R);

    // A double tap on Approve approves Nina once; Jon's draft opens next and stays held.
    await detail.locator('.ob-approve').dblclick();
    await expect(detail.locator('.ob-body')).toHaveText('Hey Jon, how do you hand off agent work ' + R);
    await page.waitForTimeout(1000);
    const after = (await api(page, 'GET', '/touches?limit=1000')).body;
    expect(after.find((t: any) => t.id === tNina).status).toBe('approved');
    expect(after.find((t: any) => t.id === tJon).status).toBe('drafted');

    // Decline Jon's with a note: the worker reads why, in the CRM's own words.
    await detail.locator('.ob-discard').click();
    await page.locator('#modal-prompt-input').fill('too generic ' + R);
    await page.locator('#modal-prompt-input').press('Enter');
    await expect(obRow(page, tJon)).toHaveCount(0);
    await expect(rows).toHaveCount(1);   // Sam's, blocked
    const jt = (await api(page, 'GET', '/touches?contact_id=' + jon)).body[0];
    expect([jt.status, jt.result]).toEqual(['skipped', 'declined by the owner: too generic ' + R]);

    // History has both, by what happened.
    if (await page.locator('.ob-back').isVisible()) await page.locator('.ob-back').click();
    await page.locator('.ob-view[data-v="all"]').click();
    await expect(obRow(page, tNina).locator('.cx-pill')).toHaveText('approved');
    await expect(obRow(page, tJon).locator('.cx-pill')).toHaveText('declined');
    // After a reload the CRM entry still lands on the same filtered list.
    await page.reload();
    await page.waitForFunction(() => typeof (window as any).switchView === 'function');
    await crmOutbound(page, R);
    await page.locator('.ob-view[data-v="all"]').click();
    await expect(obRow(page, tNina)).toBeVisible();

    // Activity: the approval is an event a worker can subscribe to; tapping it opens Nina.
    await crmView(page, 'Activity');
    await page.locator('#as-crm').fill(W);   // this run's worker: repeats share one server
    const ev = page.locator('#crm-list .crm-act', { hasText: 'crm.touch.approved' }).filter({ hasText: 'Nina Park' });
    await expect(ev.first()).toContainText(W + ' does it');
    await ev.first().click();
    await expect(page.locator('#crm-drawer .cx-dhead .crm-name')).toHaveText('Nina Park');
    await expect(page.locator('#crm-drawer .cx-sec', { hasText: /^Sequences$/ })).toBeVisible();
    await page.screenshot({ path: test.info().outputPath('crm-activity.png') });
  } finally {
    await cleanup('reject the seeded outbound request', () => request.post(`/api/outbound/${heldId}/reject`, { headers: auth, data: {} }), info);
  }
});

// Phone: the CRM's Outbound entry lands on the Outbound tab with one row of
// controls (the From CRM chip in it), and a draft opens full width with a way back.
test('on a phone Outbound has one row of controls, and a draft opens full width with a way back', async ({ page }, info) => {
  test.skip(info.project.name === 'desktop', 'the phone layout; desktop is covered by the review test');
  const R = info.project.name + '-' + Math.random().toString(36).slice(2, 6);
  await openCrm(page);
  const made = await api(page, 'POST', '/contacts', { name: 'Phone Target ' + R, email: `phone.${R}@example.com` });
  const t = await page.evaluate(async ([id, r]) => { const x = await fetch('/api/crm/touches', { method: 'POST', headers: (window as any)._authHeaders({ 'Content-Type': 'application/json', 'X-Amux-Session': 'crm-e2e-phone' }), body: JSON.stringify({ contact_id: id, channel: 'email', action: 'email', body: 'Subject: hello ' + r + '\n\nHi there' }) }); return { status: x.status, id: (await x.json()).id }; }, [made.body.id, R] as const);
  expect(t.status).toBe(201);
  await crmOutbound(page, R);
  const bar = (await page.locator('.ob-bar').boundingBox())!;
  expect(bar.height, 'one row').toBeLessThanOrEqual(64);
  const chip = (await page.locator('#ob-kind .ob-kind-chip').boundingBox())!;
  expect(chip.y + chip.height / 2, 'the From CRM chip sits in the one bar').toBeGreaterThan(bar.y);
  expect(chip.y + chip.height / 2, 'the From CRM chip sits in the one bar').toBeLessThan(bar.y + bar.height);
  expect(chip.height, 'touch target').toBeGreaterThanOrEqual(44);
  await expect(page.locator('#crm-view')).toBeHidden();
  const list = (await page.locator('.ob-list-pane').boundingBox())!;
  expect(list.height, 'the list gets at least half the screen').toBeGreaterThanOrEqual(page.viewportSize()!.height / 2);
  const overflow = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
  expect(overflow, 'nothing pushes the page sideways').toBeLessThanOrEqual(0);
  await page.locator('.ob-bar').evaluate((e) => { e.scrollLeft = 0; });   // the search scrolled the row; show its start
  await page.screenshot({ path: test.info().outputPath('crm-outbound-phone-list.png') });
  await obRow(page, t.id).click();
  const detail = page.locator('#ob-detail');
  await expect(detail.locator('.ob-fields')).toContainText('hello ' + R);
  expect(Math.round((await detail.boundingBox())!.width), 'full width').toBeGreaterThanOrEqual(page.viewportSize()!.width * 0.8);
  // Read in one step: a refresh may redraw the draft between two reads.
  const heights = await page.evaluate(() => ['.ob-approve', '.ob-back', '.ob-crm-person'].map(b => [b, document.querySelector('#ob-detail ' + b)?.getBoundingClientRect().height ?? 0] as const));
  for (const [b, h] of heights) expect(h, b + ' touch target').toBeGreaterThanOrEqual(44);
  // A refresh leaves Approve in place, so it cannot swallow a tap on it.
  await page.evaluate('_obLoad(true)');
  const approve = await detail.locator('.ob-approve').elementHandle();
  await page.evaluate('_obLoad(true)');
  expect(await approve!.evaluate(e => e.isConnected), 'an unchanged Approve is not rebuilt').toBe(true);
  await page.screenshot({ path: test.info().outputPath('crm-phone-review.png') });
  await page.locator('.ob-back').click();
  await expect(page.locator('#ob-list')).toBeVisible();
  // Open person goes to the CRM record of the person the draft is for.
  await obRow(page, t.id).click();
  await detail.locator('.ob-crm-person').click();
  await expect(page.locator('#crm-drawer .cx-dhead .crm-name')).toHaveText('Phone Target ' + R);
});

// Closing the loop (docs/design/crm-outbound-acceptance.md sections 10 to 16;
// owner 2026-11-27: "it barely covers closing, and closing is the point").
// A worker reads a reply as interested, a booking moves the deal to demo and
// plans the prep, the owner signs it won only with its contract value and close
// date (a contract, not a subscription), and the Funnel shows the value signed.
test('closing: a reply read as interested, a booking to demo, won only with its numbers, and the funnel counts it', async ({ page }, info) => {
  test.setTimeout(120_000);
  const R = info.project.name + '-' + Math.random().toString(36).slice(2, 6);
  const W = 'crm-close-' + R;
  const phone = (page.viewportSize()?.width || 1280) < 1000;
  await openCrm(page, 'Deals');
  const asWorker = (m: string, p: string, b?: any) => page.evaluate(async ([mm, pp, bb, w]) => {
    const r = await fetch('/api/crm' + pp, { method: mm, headers: (window as any)._authHeaders({ 'Content-Type': 'application/json', 'X-Amux-Session': w }), body: bb ? JSON.stringify(bb) : undefined });
    return { status: r.status, body: await r.json().catch(() => ({})) };
  }, [m, p, b, W] as const);
  const acct = (await api(page, 'POST', '/accounts', { name: 'Closeco ' + R, domain: `closeco-${R}.io` })).body.id;
  const nina = (await api(page, 'POST', '/contacts', { name: 'Nina Close ' + R, email: `nina.${R}@closeco.io`, linkedin: 'linkedin.com/in/nina-' + R, account_id: acct })).body.id;
  const seq = (await asWorker('POST', '/sequences', { name: 'Close ' + R, steps: [{ channel: 'linkedin', action: 'dm', template: 'Hi {first_name}' }, { day: 3, channel: 'email', action: 'email', template: 'Hi {first_name}, following up' }] })).body.id;
  const en = await asWorker('POST', '/sequences/' + seq + '/enroll', { contact_ids: [nina], cohort: 'cohort-' + R, signal: 'hiring-' + R });
  const t1 = en.body.enrolled[0].touch_id;
  expect((await api(page, 'POST', '/touches/' + t1 + '/approve')).status).toBe(200);
  expect((await asWorker('POST', '/touches/' + t1 + '/done', { result: 'sent' })).status).toBe(200);
  // Their reply, then the worker's reading of it.
  const ix = (await asWorker('POST', '/contacts/' + nina + '/interactions', { type: 'dm', direction: 'in', notes: 'sounds great, tell me more ' + R })).body.id;
  const read = await asWorker('POST', '/replies/' + ix + '/intent', { intent: 'interested', why: 'asked for more' });
  expect(read.status).toBe(200);
  // A booking: the deal moves to demo and a prep touch is planned.
  expect((await asWorker('POST', '/contacts/' + nina + '/interactions', { type: 'meeting', direction: 'in', notes: 'calendly ' + R })).status).toBe(201);
  const deal = (await api(page, 'GET', '/deals?account_id=' + acct)).body[0];
  expect([deal.stage, deal.next_step.startsWith('prep the demo')]).toEqual(['demo', true]);
  // A worker cannot sign it.
  expect((await asWorker('PATCH', '/deals/' + deal.id, { stage: 'won', amount: 1, mrr_usd: 1, close_date: '2026-12-20' })).body.code).toBe('crm_deal_owner_stage');

  // The owner opens the deal: its history, then won is refused until the numbers are in.
  await crmView(page, 'Deals');
  await page.locator('#crm-list .crm-row', { hasText: deal.title }).click();
  const rec = page.locator('#crm-drawer .cx-drawer');
  await expect(rec.locator('.crm-stage-row')).toHaveCount(3);
  await expect(rec.locator('.crm-stage-row').last()).toContainText('qualification to demo');
  await rec.locator('#crmf-stage').selectOption('won');
  await expect(page.locator('#toast')).toContainText('a won deal needs');
  await expect.poll(async () => (await api(page, 'GET', '/deals/' + deal.id)).body.stage).toBe('demo');
  await rec.locator('#crmf-amount').fill('12000'); await rec.locator('#crmf-amount').blur();
  await expect.poll(async () => (await api(page, 'GET', '/deals/' + deal.id)).body.amount).toBe(12000);
  await rec.locator('[data-path$="' + deal.id + '"][type="date"]').fill('2026-12-20');
  await rec.locator('[data-path$="' + deal.id + '"][type="date"]').blur();
  await expect.poll(async () => (await api(page, 'GET', '/deals/' + deal.id)).body.close_date).toBe('2026-12-20');
  await rec.locator('#crmf-stage').selectOption('won');
  await expect.poll(async () => (await api(page, 'GET', '/deals/' + deal.id)).body.stage).toBe('won');
  await expect(rec.locator('.crm-stage-row').last()).toContainText('demo to won', { timeout: 10_000 });
  if (phone) await page.locator('#crm-drawer [aria-label="Close"]').first().click();

  // The person's timeline shows what the reply meant.
  await crmView(page, 'People');
  await page.locator('#as-crm').fill('Nina Close ' + R);
  await page.locator('#crm-list .crm-row', { hasText: 'Nina Close ' + R }).click();
  await expect(page.locator('#crm-drawer .crm-ix', { hasText: 'tell me more ' + R }).locator('.cx-pill')).toHaveText('interested');
  await page.locator('#crm-drawer [aria-label="Close"]').first().click();

  // The funnel: this cohort's one person at every step, and the contract value signed.
  await page.locator('#as-crm').fill('');
  await crmView(page, 'Funnel');
  await page.locator('#crm-chips .cx-filter', { hasText: 'By cohort' }).click();
  const card = page.locator('#crm-list .crm-funnel[data-key="cohort-' + R + '"]');
  for (const step of ['enrolled', 'contacted', 'replied', 'booked', 'demoed', 'won']) await expect(card.locator('.crm-step[data-step="' + step + '"] .crm-step-n')).toHaveText('1');
  await expect(card).toContainText('$12,000 signed');
  await expect(card.locator('.crm-step[data-step="interested"] .crm-step-n')).toHaveText('1');
  // By the signal that put her on the list: one contacted, one lead.
  await page.locator('#crm-chips .cx-filter', { hasText: 'By signal' }).click();
  await expect(page.locator('#crm-list .crm-funnel[data-key="hiring-' + R + '"]')).toContainText('1 contacted per lead');
  const f = await api(page, 'GET', '/funnel?group=cohort&cohort=cohort-' + R);
  expect([f.body.contract, f.body.groups[0].won, f.body.groups[0].won_amount_usd, f.body.groups[0].mrr_usd]).toEqual(['crm.funnel.v1', 1, 12000, 0]);
  await page.screenshot({ path: test.info().outputPath('crm-funnel.png') });
});

// Desktop: several drafts decided at once in the Outbound list; each still goes
// through its own approve, and a decline carries the owner's note.
test('bulk: the owner approves two drafts at once and declines one with a note', async ({ page }, info) => {
  test.skip(info.project.name !== 'desktop', 'a phone decides one draft at a time (no bulk row there)');
  const R = Math.random().toString(36).slice(2, 7);
  await openCrm(page);
  const ids: string[] = [];
  for (const n of ['A', 'B', 'C']) {
    const p = (await api(page, 'POST', '/contacts', { name: 'Bulk ' + n + ' ' + R, email: `bulk${n}.${R}@example.com`, linkedin: `linkedin.com/in/bulk${n}-${R}` })).body.id;
    const t = await page.evaluate(async ([id, r]) => (await (await fetch('/api/crm/touches', { method: 'POST', headers: (window as any)._authHeaders({ 'Content-Type': 'application/json', 'X-Amux-Session': 'crm-bulk' }), body: JSON.stringify({ contact_id: id, channel: 'linkedin', action: 'dm', body: 'Hi there ' + r }) })).json()).id, [p, R] as const);
    ids.push(t);
  }
  await crmOutbound(page, R);
  const rows = page.locator('#ob-list .ob-row');
  await expect(rows).toHaveCount(3);
  await obRow(page, ids[0]).locator('.ob-check').check();
  await obRow(page, ids[1]).locator('.ob-check').check();
  await page.locator('#ob-list-head .ob-bulk .btn.primary', { hasText: 'Approve 2' }).click();
  await page.locator('#modal-btns').getByRole('button', { name: 'Approve 2' }).click();
  await expect(rows).toHaveCount(1);
  await rows.first().locator('.ob-check').check();
  await page.locator('#ob-list-head .ob-bulk .btn', { hasText: 'Discard 1' }).click();
  await page.locator('#modal-prompt-input').fill('off-target ' + R);
  await page.locator('#modal-prompt-input').press('Enter');
  await expect(rows).toHaveCount(0);
  const all = (await api(page, 'GET', '/touches?limit=1000')).body.filter((t: any) => ids.includes(t.id));
  expect(all.map((t: any) => t.status).sort()).toEqual(['approved', 'approved', 'skipped']);
  expect(all.find((t: any) => t.status === 'skipped').result).toBe('declined by the owner: off-target ' + R);
});

// Campaigns (owner 2026-11-27: "Do we have the concept of a campaign?" ... "yes
// build it"): made from the tab, its sequences put in it, its app filled into
// the drafts, the funnel added up across it, and a pause holding new people.
test('a campaign is made in the tab, gathers its sequences, fills its app into drafts, rolls up the funnel, and a pause holds it', async ({ page }, info) => {
  test.setTimeout(120_000);
  const R = info.project.name + '-' + Math.random().toString(36).slice(2, 6);
  const W = 'crm-camp-' + R;
  const phone = (page.viewportSize()?.width || 1280) < 1000;
  await openCrm(page, 'Campaigns');
  const asWorker = (m: string, p: string, b?: any) => page.evaluate(async ([mm, pp, bb, w]) => {
    const r = await fetch('/api/crm' + pp, { method: mm, headers: (window as any)._authHeaders({ 'Content-Type': 'application/json', 'X-Amux-Session': w }), body: bb ? JSON.stringify(bb) : undefined });
    return { status: r.status, body: await r.json().catch(() => ({})) };
  }, [m, p, b, W] as const);
  const s1 = (await asWorker('POST', '/sequences', { name: 'IP email ' + R, steps: [{ channel: 'linkedin', action: 'dm', template: 'Hi {first_name}, {campaign}: {asset_url}' }, { day: 3, channel: 'linkedin', action: 'comment' }] })).body.id;
  const s2 = (await asWorker('POST', '/sequences', { name: 'IP X ' + R, steps: [{ channel: 'x', action: 'dm', template: 'hi' }] })).body.id;

  // + New makes it, as a draft.
  await page.locator('.crm-new').click();
  await page.locator('#crm-new-name').fill('IP check ' + R);
  await page.locator('#crm-new-goal').fill('book IP check demos');
  await page.locator('#crm-new-use_case').fill('ip-check');
  await page.locator('#crm-drawer .btn.primary', { hasText: 'Add' }).click();
  const rec = page.locator('#crm-drawer .cx-drawer');
  await expect(rec.locator('.cx-dhead .crm-name')).toHaveText('IP check ' + R);
  await expect(rec.locator('.cx-dhead .cx-pill')).toHaveText('draft');
  const camp = (await api(page, 'GET', '/campaigns')).body.find((c: any) => c.name === 'IP check ' + R);

  // Its app and both sequences, then active.
  await rec.locator('#crmf-asset_url').fill('https://apps.example/ip-' + R);
  await rec.locator('#crmf-asset_url').blur();
  await expect.poll(async () => (await api(page, 'GET', '/campaigns/' + camp.id)).body.asset_url).toBe('https://apps.example/ip-' + R);
  for (const s of [s1, s2]) {
    await rec.locator('#crm-camp-seq').selectOption(s);
    await rec.locator('button', { hasText: 'Add sequence' }).click();
    await expect(rec.locator('.crm-seq[data-id="' + s + '"]')).toBeVisible();
  }
  // Its mailboxes join the sending pool warming, and a warm one is switched on from the record.
  await rec.locator('#crmf-mailboxes').fill(`a.${R}@try-${R}.io, b.${R}@try-${R}.io`);
  await rec.locator('#crmf-mailboxes').blur();
  await expect(rec.locator('.crm-mbox')).toHaveCount(2);
  await expect(rec.locator('.crm-mbox').first().locator('.cx-pill')).toHaveText('warming');
  await rec.locator('.crm-mbox').first().locator('.crm-mbox-status').selectOption('active');
  await expect.poll(async () => (await api(page, 'GET', '/mailboxes')).body.mailboxes.find((m: any) => m.address === `a.${R}@try-${R}.io`).status).toBe('active');
  await rec.locator('#crmf-cstatus').selectOption('active');
  await expect.poll(async () => (await api(page, 'GET', '/campaigns/' + camp.id)).body.status).toBe('active');

  // A person enrolled in it gets a draft with its name and app.
  const ada = (await api(page, 'POST', '/contacts', { name: 'Ada Camp ' + R, email: `ada.${R}@acme.io`, linkedin: 'linkedin.com/in/ada-' + R })).body.id;
  const en = await asWorker('POST', '/sequences/' + s1 + '/enroll', { contact_ids: [ada] });
  expect(en.body.enrolled?.length, JSON.stringify(en.body)).toBe(1);
  const t = (await api(page, 'GET', '/touches?contact_id=' + ada)).body[0];
  expect(t.body).toBe('Hi Ada, IP check ' + R + ': https://apps.example/ip-' + R);

  // The list rolls it up, and the Funnel groups by campaign.
  if (phone) await page.locator('#crm-drawer [aria-label="Close"]').first().click();
  await crmView(page, 'Campaigns');
  await page.locator('#as-crm').fill(R);
  await expect(page.locator('#crm-list .crm-row', { hasText: 'IP check ' + R })).toContainText('2 sequences · 1 enrolled');
  await page.locator('#as-crm').fill('');
  await crmView(page, 'Funnel');
  await expect(page.locator('#crm-chips .cx-filter.on', { hasText: 'By campaign' })).toBeVisible();
  await expect(page.locator('#crm-list .crm-funnel[data-key="' + camp.id + '"] .crm-step[data-step="enrolled"] .crm-step-n')).toHaveText('1');

  // Paused: nobody new goes in.
  await crmView(page, 'Campaigns');
  await page.locator('#as-crm').fill(R);
  await page.locator('#crm-list .crm-row', { hasText: 'IP check ' + R }).click();
  await page.locator('#crm-drawer #crmf-cstatus').selectOption('paused');
  await expect.poll(async () => (await api(page, 'GET', '/campaigns/' + camp.id)).body.status).toBe('paused');
  const bo = (await api(page, 'POST', '/contacts', { name: 'Bo Camp ' + R, email: `bo.${R}@acme.io`, linkedin: 'linkedin.com/in/bo-' + R })).body.id;
  expect((await asWorker('POST', '/sequences/' + s1 + '/enroll', { contact_ids: [bo] })).body.code).toBe('crm_campaign_not_active');
  await expect(page.locator('#crm-drawer .crm-brief')).toContainText('Paused');
  await page.screenshot({ path: test.info().outputPath('crm-campaign.png') });
});

// Owner, 2026-12-01 (with Apollo screenshots): "create sequences that span
// those emails, it rotates between them ... comment on their LinkedIn public
// posts ... DMing on Twitter ... connecting LinkedIn with DM ... I want this
// all to be in the CRM -> Sequences". Built and run from the Sequences view.
test('a sequence is built in the CRM across rotating From emails, LinkedIn and X, and people are enrolled into it', async ({ page }, info) => {
  test.setTimeout(150_000);
  const R = info.project.name + '-' + Math.random().toString(36).slice(2, 6);
  const phone = info.project.name !== 'desktop';
  await openCrm(page, 'Sequences');

  // + New: a name, a goal and three From addresses on alternative domains.
  await page.locator('.crm-new').click();
  await page.locator('#crm-new-name').fill('Full GTM ' + R);
  await page.locator('#crm-new-goal').fill('Book a meeting');
  await page.locator('#crm-new-mailboxes').fill(`e.${R}@try-${R}.io, e.${R}@peak-${R}.io, e.${R}@run-${R}.io`);
  await page.locator('#crm-drawer .btn.primary', { hasText: 'Add' }).click();
  const rec = page.locator('#crm-drawer .cx-drawer');
  await expect(rec.locator('.cx-dhead .crm-name')).toHaveText('Full GTM ' + R);
  await rec.locator('.crm-stabs button', { hasText: 'Settings' }).click();
  await expect(rec.locator('.crm-from-chips .crm-chip')).toHaveCount(3);
  await expect(rec.locator('.crm-mbox')).toHaveCount(3);   // each joins the pool, warming
  await rec.locator('.crm-stabs button', { hasText: 'Steps' }).click();
  await expect(rec.locator('.crm-sstep')).toHaveCount(1);
  await expect(rec.locator('.crm-sstep').first()).toContainText('rotates across');

  // The first email's text, then four more touches on other channels.
  await rec.locator('.crm-sstep-row').first().click();
  await rec.locator('.crm-sstep.open textarea').fill('Subject: search {company} footage\n\nHi {first_name}, as {role} you might like this.');
  for (const kind of ['linkedin/comment', 'x/dm', 'email/followup', 'linkedin/connect', 'linkedin/dm']) {
    await rec.locator('#crm-seq-add').selectOption(kind);
    await rec.locator('button', { hasText: '+ Add step' }).click();
  }
  await expect(rec.locator('.crm-sstep')).toHaveCount(6);
  // A DM added right after a connect waits for the accept.
  await expect(rec.locator('.crm-sstep').nth(5)).toContainText('after they accept');
  await rec.locator('.crm-sstep.open textarea').fill('Thanks for connecting, {first_name}.');
  await rec.locator('#crm-seq-save').click();
  await expect(rec.locator('#crm-seq-save')).toHaveText('Steps saved');
  const seqs = (await api(page, 'GET', '/sequences')).body;
  const seq = seqs.find((q: any) => q.name === 'Full GTM ' + R);
  const full = (await api(page, 'GET', '/sequences/' + seq.id)).body;
  expect(full.steps.map((s: any) => s.channel + '/' + s.action + (s.after ? '/' + s.after : ''))).toEqual(
    ['email/email', 'linkedin/comment', 'x/dm', 'email/followup', 'linkedin/connect', 'linkedin/dm/accepted']);
  expect(full.from_pool).toEqual([`e.${R}@try-${R}.io`, `e.${R}@peak-${R}.io`, `e.${R}@run-${R}.io`]);

  // Enroll by ICP grade: an A with an email and LinkedIn goes in, a D does not.
  // A domain of this run's own: people at one shared domain are one company, and the
  // company cooldown (AMUX_CRM_ACCOUNT_COOLDOWN_DAYS) holds the next run's Ana back.
  const a = (await api(page, 'POST', '/contacts', { name: 'Ana Seq ' + R, email: `ana.${R}@acme-${R}.io`, company: 'Acme ' + R, role: 'CTO', linkedin: 'linkedin.com/in/ana-' + R, icp_grade: 'A' })).body.id;
  await api(page, 'POST', '/contacts', { name: 'Dee Seq ' + R, email: `dee.${R}@acme-${R}.io`, icp_grade: 'D' });
  await rec.locator('.crm-stabs button', { hasText: 'People' }).click();
  await rec.locator('#crm-seq-limit').fill('500');
  // Enroll names who it will add and asks first (a test click once enrolled 20
  // outside prospects, 12-08); Cancel enrolls nobody.
  await rec.locator('button', { hasText: 'Enroll' }).click();
  await expect(page.locator('#modal-msg')).toContainText('Ana Seq ' + R);
  await expect(page.locator('#modal-msg')).not.toContainText('Dee Seq ' + R);
  await page.locator('#modal-btns button').last().click();
  await expect(page.locator('#modal-msg')).toBeHidden();
  expect((await api(page, 'GET', '/touches?contact_id=' + a)).body.filter((x: any) => x.sequence === seq.id), 'Cancel enrolled nobody').toHaveLength(0);
  const enrolled = page.waitForResponse((r) => r.url().includes('/sequences/' + seq.id + '/enroll') && !(r.request().postData() || '').includes('preview'));
  await rec.locator('button', { hasText: 'Enroll' }).click();
  await page.locator('#modal-btns').getByRole('button', { name: /^Enroll \d+/ }).click();
  const why = await (await enrolled).json().catch(() => ({}));
  const mine = (why.skipped || []).find((k: any) => k.contact_id === a);
  expect(mine, 'Ana is not skipped: ' + JSON.stringify(mine)).toBeUndefined();
  await expect(rec.locator('.crm-row', { hasText: 'Ana Seq ' + R })).toBeVisible();
  await expect(rec.locator('.crm-row', { hasText: 'Dee Seq ' + R })).toHaveCount(0);
  const t = (await api(page, 'GET', '/touches?contact_id=' + a)).body.find((x: any) => x.sequence === seq.id);
  expect(t.body).toBe('Subject: search Acme ' + R + ' footage\n\nHi Ana, as CTO you might like this.');

  // The preview fills a step for an enrolled person, From one of the pool.
  await rec.locator('.crm-stabs button', { hasText: 'Steps' }).click();
  await rec.locator('.crm-sstep-row').first().click();
  await rec.locator('.crm-sstep.open button', { hasText: 'Preview' }).click();
  await expect(rec.locator('#crm-seq-preview')).toContainText('From: one of');
  await expect(rec.locator('#crm-seq-preview')).toContainText('Hi ');
  if (!phone) await page.screenshot({ path: test.info().outputPath('crm-sequence.png') });
});

// The list loads, somebody adds a person, and only then does the live stream
// open: nothing announces that change again, so opening catches the tab up.
test('a change made before the live stream opened shows once it opens', async ({ page }) => {
  const R = Math.random().toString(36).slice(2, 7);
  let open!: () => void;
  const held = new Promise<void>(r => { open = r; });
  await page.route('**/api/events*', async r => { await held; await r.continue().catch(() => { /* the page closed first */ }); });
  await openCrm(page);
  // The search has answered, so nothing else is about to load this list.
  const searched = page.waitForResponse(r => r.url().includes('/api/crm/contacts?') && r.url().includes('q=' + R));
  await page.locator('#as-crm').fill(R);
  await searched;
  await expect(page.locator('#crm-list .crm-row')).toHaveCount(0);
  await api(page, 'POST', '/contacts', { name: 'Early ' + R, email: `early.${R}@example.com` });
  open();
  await expect(page.locator('#crm-list .crm-row', { hasText: 'Early ' + R })).toBeVisible({ timeout: 10_000 });
});

// A refresh that arrives mid-press, or between filling a form and pressing Add,
// takes nothing from the person using the tab.
test('a refresh keeps a begun form and the buttons under a finger', async ({ page }) => {
  const R = Math.random().toString(36).slice(2, 7);
  await openCrm(page);
  const made = await api(page, 'POST', '/contacts', { name: 'Form ' + R, email: `form.${R}@example.com` });
  await page.evaluate(id => (window as any)._crmOpen('person', id), made.body.id);
  const where = page.locator('#crm-ch-where');
  await where.fill('https://example.com/careers-' + R);
  await page.locator('#crm-ch-w').check();
  await page.evaluate(() => (document.activeElement as HTMLElement)?.blur());   // Safari, on a tapped checkbox
  const chip = page.locator('#crm-nav .crm-nav-item:visible, #crm-chips .crm-vchip:visible').filter({ hasText: 'Funnel' }).first();
  const before = await chip.elementHandle();
  await page.evaluate('_crmLoad()');
  await page.waitForTimeout(500);
  await expect(where).toHaveValue('https://example.com/careers-' + R);
  await expect(page.locator('#crm-ch-w')).toBeChecked();
  expect(await before!.evaluate(e => e.isConnected), 'an unchanged button is not rebuilt').toBe(true);
});
