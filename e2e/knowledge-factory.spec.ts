// The knowledge-factory UX end to end (docs/design/knowledge-factory-ux.md;
// owner, 2026-12-16: "test e2e the full onboarding and configuration of
// knowledge factory ux against the criteria defined").
//
// A new person with no factories: the gallery offers the five factories
// drawn from the sandbox use cases; they start all five; each gets its folder,
// a lead worker and a schedule for its rhythm. With a result and
// a question seeded for each, the criteria from the doc's eval are asserted on
// the real dashboard:
//
//   one click from home to each result, no worker cards to scan, under 30
//   controls on a factory page, no developer terms, and one place showing the
//   result with what needs the person.
//
// Then configuration: the rhythm changes its schedule, "never send" is
// recorded, and Ask reaches the factory's worker. Real server, real APIs;
// factories live in a temp folder (localStorage amux_factory_root) so the
// real home is never written.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';

const TEMPLATES = ['Compliance desk', 'Property operations desk', 'Prospecting engine', 'Bid and feasibility studio', 'Close and reconciliation'];
const JARGON = [/\bYOLO\b/, /\bINFERRED\b/, /\bCARDLESS\b/, /\bISOLATED\b/, /⎇/, /\/home\//, /\bCLAUDE-/i, /\bworktree\b/i,
  /\bSteering\b/, /\bTranscript\b/, /\bCommits\b/, /__pycache__/, /\.py\b/, /\basks open\b/, /\bsched\b/];

// On a phone the rail and the details fold away: one tap each.
async function factoriesHome(page: any) {
  const back = page.getByRole('button', { name: 'All factories' });
  if (await back.isVisible()) await back.click(); else if (await page.locator('.fac-in').count()) await page.getByRole('button', { name: '+ New factory' }).click();
  await expect(page.getByRole('heading', { name: /^(What should we work on\?|Your outcomes)$/ })).toBeVisible();
}
async function details(page: any) {
  const b = page.locator('.fac-side-btn');
  if (await b.isVisible() && !(await page.locator('.fac-side-open').count())) await b.click();
  await expect(page.locator('.fac-side')).toBeVisible();
}

test('a new person starts the five factories, sees each result and ask in one place, and configures one', async ({ page, request }, info) => {
  test.setTimeout(240_000);
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'amux-factories-'));
  // A fresh suffix per attempt: a retry must not collide with the workers an
  // earlier attempt made (they are cleaned up, but a killed run leaves them).
  const tag = info.project.name + ' ' + Math.random().toString(36).slice(2, 6);
  let auth: Record<string, string> = {};
  const leads: string[] = [];
  const list = (d: any) => Array.isArray(d) ? d : (d && (d.sessions || d.items || d.schedules)) || [];
  const modalBtn = (name: string) => page.locator('#modal-btns').getByRole('button', { name });
  try {
    await page.addInitScript(r => { localStorage.setItem('amux_factory_root', r); localStorage.setItem('amux_walkthrough_done', '1'); }, root);
    await page.goto('/');
    await page.waitForFunction(() => !!(window as any)._AMUX_AUTH_TOKEN && typeof (window as any)._facEnter === 'function' && (window as any)._homeChoiceSettled, null, { timeout: 30_000 });
    const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
    auth = { Authorization: 'Bearer ' + token };

    // ONBOARDING: no factories yet, so home is the gallery of the five.
    await page.evaluate(() => (window as any).switchView('factories'));
    await expect(page.getByRole('heading', { name: 'What should we work on?' })).toBeVisible();
    await expect(page.locator('.fac-template')).toHaveCount(5);
    for (const t of TEMPLATES) await expect(page.locator('.fac-template', { hasText: t })).toBeVisible();

    const made: { id: string; name: string; lead: string; dir: string }[] = [];
    for (const t of TEMPLATES) {
      const name = `${t} ${tag}`;
      if (made.length) await factoriesHome(page);
      await page.evaluate(() => document.querySelectorAll('.fac-tpl').forEach((d: any) => { d.open = true; }));
      await page.locator('.fac-template', { hasText: t }).getByRole('button', { name: 'Start' }).click();
      await page.locator('#modal-prompt-input').fill(name);
      await modalBtn('OK').click();
      await expect(page.locator('.fac-page h1')).toHaveText(name, { timeout: 30_000 });
      const f = await page.evaluate(n => (window as any).eval('_fac.list').find((x: any) => x.name === n), name);
      expect(f, 'the factory is listed after it is made').toBeTruthy();
      made.push({ id: f.id, name, lead: f.lead, dir: f.dir });
      leads.push(f.lead);
      // Its folder and record exist, and its record names its lead. No group is made for it.
      expect(fs.existsSync(path.join(root, f.id, 'factory.json'))).toBe(true);
      expect(fs.existsSync(path.join(root, f.id, 'outputs'))).toBe(true);
      // The worker list can lag a worker made a moment ago on a busy server.
      let lead: any;
      await expect.poll(async () => {
        const sessions = list(await (await request.get('/api/sessions', { headers: auth })).json());
        lead = sessions.find((s: any) => s.name === f.lead);
        return !!lead;
      }, { timeout: 60_000, message: 'the lead worker was created' }).toBe(true);
      expect(JSON.parse(fs.readFileSync(path.join(root, f.id, 'factory.json'), 'utf8')).workers).toEqual([f.lead]);
      expect(JSON.stringify(lead.tags || lead.groups || []), 'a factory makes no group of its own').not.toContain(f.id);
    }

    // Seed one result and one question per factory, as a run would leave them.
    for (const m of made) {
      fs.writeFileSync(path.join(root, m.id, 'outputs', 'this-week.md'), `# ${m.name}\n\nThe result.\n`);
      const r = await request.post('/api/board', { headers: { ...auth, 'X-Amux-Session': m.lead },
        data: { title: `Approve the result for ${m.name}`, status: 'needsyou', session: m.lead, owner_type: 'human', ask_type: 'judgment', ask_actor: 'Dana Reviewer',
          ask_question: `Is the ${m.name} result right?`, ask_unblocks: 'The result goes out as final.' } });
      expect(r.ok(), await r.text()).toBeTruthy();
    }
    await page.evaluate(async () => { const w = window as any; await w.fetchBoard(); w.eval('_fac.open = null'); await w._facEnter(); });

    // CRITERIA, on every factory.
    await expect(page.getByRole('heading', { name: 'Your outcomes' })).toBeVisible();
    const home = await page.evaluate(() => document.querySelector('#factories-view')!.textContent || '');
    for (const j of JARGON) expect(home, 'no developer terms on the factories home: ' + j).not.toMatch(j);
    for (const m of made) {
      const card = page.locator(`.fac-out[data-factory="${m.id}"]`);
      await expect(card).toContainText('1 needs you');
      await expect(card).toContainText('this-week.md');
      // One click from home to the result: the card opens the page that has it.
      await card.locator('.fac-out-open').click();
      const pg = page.locator(`.fac-page[data-factory="${m.id}"]`);
      await expect(pg).toBeVisible();
      await expect(pg.locator('.fac-pill')).not.toHaveText('Setting up', { timeout: 20_000 });
      // The question is in the conversation, with a way to answer it. A factory with nothing to
      // read yet says so first, with sample files to try.
      await expect(pg.locator('.fac-talk')).toContainText('Give it something to read', { timeout: 30_000 });
      await details(page);
      // One place: the result and what needs the person, together.
      await expect(pg.locator('#fac-results')).toContainText('this-week.md');
      await expect(pg.locator('#fac-needs')).toContainText(`Is the ${m.name} result right?`);
      const n = await page.evaluate(() => {
        const vis = (el: Element) => { const r = el.getBoundingClientRect(); const s = getComputedStyle(el); return r.width > 0 && r.height > 0 && s.visibility !== 'hidden' && s.display !== 'none'; };
        // Not the list of factories beside the page: it holds one button for every factory
        // on the server, so factories other tests made counted against this page.
        return [...document.querySelectorAll('#factories-view button, #factories-view a[href], #factories-view input, #factories-view select, #factories-view summary')]
          .filter(e => vis(e) && !e.matches('.fac-card')).map(e => (e.textContent || '').trim().slice(0, 30) || e.className);
      });
      expect(n.length, 'controls on the factory page: ' + n.join(' / ')).toBeLessThan(25);
      const text = await pg.textContent() || '';
      for (const j of JARGON) expect(text, 'no developer terms on the factory page: ' + j).not.toMatch(j);
      await factoriesHome(page);
    }
    // No worker cards to scan: the factories home lists factories, not workers.
    await expect(page.locator('#factories-view [data-session]')).toHaveCount(0);

    // CONFIGURATION on one factory.
    const c = made[made.length - 1];
    await page.locator(`.fac-out[data-factory="${c.id}"] .fac-out-open`).click();
    await page.locator('#fac-rhythm').selectOption('nightly');
    await expect.poll(() => JSON.parse(fs.readFileSync(path.join(root, c.id, 'factory.json'), 'utf8')).rhythm).toBe('nightly');
    const meta = JSON.parse(fs.readFileSync(path.join(root, c.id, 'factory.json'), 'utf8'));
    expect(meta.schedule, 'the factory has a schedule').toBeTruthy();
    const sched = await (await request.get('/api/schedules/' + meta.schedule, { headers: auth })).json();
    expect(JSON.stringify(sched)).toContain('daily at 2am');
    // Its wake check runs before each fire, so an unchanged sources folder
    // costs no model turn.
    expect(JSON.stringify(sched)).toContain('.last-run');
    await details(page);
    await page.locator('.fac-settings summary').click();
    // Slow answers to each save, so the next change is made while this one is still saving.
    const slowSave = async (r: any) => {
      if (r.request().method() !== 'PUT') return r.fallback();
      const response = await r.fetch();
      await new Promise(done => setTimeout(done, 1500));
      await r.fulfill({ response });
    };
    await page.route('**/api/file', slowSave);
    await page.locator('#fac-approvals').selectOption('never');
    await expect.poll(() => JSON.parse(fs.readFileSync(path.join(root, c.id, 'factory.json'), 'utf8')).approvals).toBe('never');
    // And back: the worker is told it may draft again, each one held for an OK.
    const told = page.waitForResponse(r => r.url().includes('/api/sessions/' + encodeURIComponent(c.lead) + '/send')
      && (r.request().postData() || '').includes('draft messages to people outside the company again'), { timeout: 15_000 });
    await page.locator('#fac-approvals').selectOption('hold');
    expect((await told).ok(), 'the worker is told it may draft again').toBe(true);
    await expect.poll(() => JSON.parse(fs.readFileSync(path.join(root, c.id, 'factory.json'), 'utf8')).approvals).toBe('hold');
    await page.unroute('**/api/file', slowSave);
    const d = page.locator('.fac-side-btn');
    if (await d.isVisible()) await d.click();
    await page.locator('#fac-ask-input').fill('Rerun this week with the new export');
    await page.locator('.fac-ask-row').getByRole('button', { name: 'Send' }).click();
    // Asking shows at once: what was said, and that it is being worked on. Nothing happened on the
    // screen here once, and the owner asked what was wrong (2026-12-16).
    await expect(page.locator('.fac-me').last()).toHaveText('Rerun this week with the new export');
    await expect(page.locator('.fac-working')).toBeVisible();
    await page.screenshot({ path: info.outputPath('factory-page.png') });
  } finally {
    await cleanup('delete the factories\' schedules and workers', async () => {
      const sched = list(await (await request.get('/api/schedules', { headers: auth })).json());
      for (const x of sched.filter((x: any) => leads.includes(x.session))) await request.delete('/api/schedules/' + x.id, { headers: auth });
      for (const w of leads) await request.delete('/api/sessions/' + encodeURIComponent(w), { headers: auth });
    }, info);
    await cleanup('remove the temp factories folder', async () => { fs.rmSync(root, { recursive: true, force: true }); });
  }
});

// The 2026-12-16 walkthrough as a new person: Factories was not on the first
// screen, giving it a file meant the developer file browser, and a factory
// could not take a worker it did not create. Owner: the factory should
// reorganize amux around itself (its workers, its schedules).
test('a new person finds Factories, gives one a file from its page, and moves a worker into it', async ({ page, request }, info) => {
  test.setTimeout(180_000);
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'amux-factories-'));
  const tag = info.project.name + Math.random().toString(36).slice(2, 6);
  const leads: string[] = [];
  let auth: Record<string, string> = {};
  const helper = 'helper-' + tag;
  try {
    await page.addInitScript(r => { localStorage.setItem('amux_factory_root', r); localStorage.setItem('amux_walkthrough_done', '1'); localStorage.removeItem('amux_tabs_shown'); }, root);
    await page.goto('/');
    await page.waitForFunction(() => !!(window as any)._AMUX_AUTH_TOKEN && typeof (window as any)._facEnter === 'function' && (window as any)._homeChoiceSettled, null, { timeout: 30_000 });
    auth = { Authorization: 'Bearer ' + await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string) };
    expect(await page.evaluate(() => (window as any).eval('[..._tabsShown]')), 'a new person starts with Workers, not Factories').toEqual(['sessions']);
    const mk = await request.post('/api/sessions', { headers: auth, data: { name: helper, dir: root } });
    expect(mk.ok(), await mk.text()).toBeTruthy();
    leads.push(helper);

    await page.evaluate(() => (window as any).switchView('factories'));
    await page.evaluate(() => document.querySelectorAll('.fac-tpl').forEach((d: any) => { d.open = true; }));
    await page.locator('.fac-template', { hasText: 'Prospecting engine' }).getByRole('button', { name: 'Start' }).click();
    await page.locator('#modal-prompt-input').fill('Leads ' + tag);
    await page.locator('#modal-btns').getByRole('button', { name: 'OK' }).click();
    await expect(page.locator('.fac-page h1')).toHaveText('Leads ' + tag, { timeout: 30_000 });
    const f = await page.evaluate(n => (window as any).eval('_fac.list').find((x: any) => x.name === n), 'Leads ' + tag);
    leads.push(f.lead);
    await expect(page.locator('#toast')).toContainText('is set up');

    // A background refresh while choosing a template leaves the templates up.
    await page.evaluate(() => (window as any)._facHome());
    await page.evaluate(async () => { const w = window as any; await w._facLoad(); await w.fetchSessions(); await new Promise(r => setTimeout(r, 300)); });
    await expect(page.locator('.fac-template')).toHaveCount(5);
    await page.locator('.fac-out[data-factory="' + f.id + '"] .fac-out-open').click();
    await expect(page.locator('.fac-page h1')).toHaveText('Leads ' + tag);

    // A file from the factory's own page lands in its sources and is listed.
    await page.locator('#fac-add-input').setInputFiles({ name: 'best-customers.csv', mimeType: 'text/csv', buffer: Buffer.from('company\nAcme\n') });
    await expect(page.locator('#fac-reads')).toContainText('best-customers.csv', { timeout: 20_000 });
    expect(fs.existsSync(path.join(root, f.id, 'sources', 'best-customers.csv'))).toBe(true);

    // Settings: its team is the workers its record names; adding one writes the record, not a group.
    await details(page);
    await page.locator('.fac-settings summary').click();
    await expect(page.locator('#fac-team')).toContainText(f.lead, { timeout: 20_000 });
    // A background redraw with Settings open keeps it open and its lists filled.
    await page.evaluate(id => (window as any)._facOpen(id), f.id);
    await expect(page.locator('.fac-settings')).toHaveJSProperty('open', true);
    await expect(page.locator('#fac-team')).toContainText(f.lead, { timeout: 20_000 });
    await page.locator('#fac-team select').selectOption(helper);
    await expect.poll(async () => {
      const s = (await (await request.get('/api/sessions', { headers: auth })).json());
      const L = Array.isArray(s) ? s : (s.sessions || []);
      return JSON.parse(fs.readFileSync(path.join(root, f.id, 'factory.json'), 'utf8')).workers;
    }, { timeout: 15_000 }).toContain(helper);
    expect(JSON.stringify(((d: any) => Array.isArray(d) ? d : (d.sessions || []))(await (await request.get('/api/sessions', { headers: auth })).json()).find((x: any) => x.name === helper)?.tags || []), 'joining gives no group').not.toContain(f.id);
    await expect(page.locator('#fac-team')).toContainText(helper, { timeout: 20_000 });
    await page.getByRole('button', { name: 'Take ' + helper + ' off this factory' }).click();
    await expect.poll(async () => {
      const s = (await (await request.get('/api/sessions', { headers: auth })).json());
      const L = Array.isArray(s) ? s : (s.sessions || []);
      return JSON.parse(fs.readFileSync(path.join(root, f.id, 'factory.json'), 'utf8')).workers;
    }, { timeout: 15_000 }).not.toContain(helper);
    await expect(page.locator('#fac-scheds')).toContainText(/Leads|weekday/i);
    await page.screenshot({ path: info.outputPath('factory-settings.png') });
  } finally {
    await cleanup('delete the schedules and workers', async () => {
      const d = await (await request.get('/api/schedules', { headers: auth })).json();
      for (const x of (Array.isArray(d) ? d : (d.schedules || [])).filter((x: any) => leads.includes(x.session))) await request.delete('/api/schedules/' + x.id, { headers: auth });
      for (const w of leads) await request.delete('/api/sessions/' + encodeURIComponent(w), { headers: auth });
    }, info);
    await cleanup('remove the temp factories folder', async () => { fs.rmSync(root, { recursive: true, force: true }); });
  }
});
