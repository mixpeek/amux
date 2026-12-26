// Pipelines (owner, 2026-12-25, MSG-166779): "a global tab in amux ui that showcases everything
// for every worker with full attribution, state, etc. as well as a worker tab", with a year of
// lands as a GitHub-style calendar. A real git repository, land log, deploy record and gate line
// are seeded into this project's AMUX_HOME in the shapes the land path writes, and the real
// endpoint joins them; only GitHub's answer is seeded, as the server's own cache file.
import { test, expect } from './fixtures';
import { execFileSync } from 'child_process';
import * as crypto from 'crypto';
import fs from 'fs';
import path from 'path';

const DAY = 86400;

function seed(home: string, tag: string) {
  const now = Math.floor(Date.now() / 1000), me = process.pid;
  const mine = `pw-pipe-${tag}`, other = `pw-pother-${tag}`, group = `pw-pgrp-${tag}`, slug = `acme/pipes-${tag}`;
  const files: string[] = [];
  const put = (rel: string, text: string) => { const f = path.join(home, rel); fs.mkdirSync(path.dirname(f), { recursive: true }); fs.writeFileSync(f, text); files.push(f); return f; };
  const repo = fs.mkdtempSync(path.join(home, 'pipes-'));
  files.push(repo);
  const git = (at: number, ...args: string[]) => execFileSync('git', ['-C', repo, '-c', 'user.name=Ethan', '-c', 'user.email=e@example.com', '-c', 'commit.gpgsign=false', '-c', 'core.hooksPath=/dev/null', ...args],
    { env: { ...process.env, GIT_AUTHOR_DATE: `@${at} +0000`, GIT_COMMITTER_DATE: `@${at} +0000` } }).toString().trim();
  const url = `https://github.com/${slug}.git`;
  git(now, 'init', '-q', '-b', 'main');
  git(now, 'remote', 'add', 'origin', url);
  const land = (at: number, subject: string, worker: string, req = '') => {
    git(at, 'commit', '-q', '--allow-empty', '-m', `${subject}\n\nwhy\n\nAmux-Session: ${worker}${req ? `\nAmux-Request: ${req}` : ''}`);
    return git(at, 'rev-parse', 'HEAD');
  };
  const old = land(now - 40 * DAY, 'chore: an old one', mine);
  for (let i = 0; i < 6; i++) land(now - 10 * DAY + i, `feat: busy day ${i}`, other);
  const live = land(now - 7200, 'fix: this one is live', mine, 'MSG-900011, MSG-900012');
  const building = land(now - 300, 'feat: this one is building', mine);
  git(now, 'update-ref', 'refs/remotes/origin/main', 'HEAD');

  // What the owner asked, as the message history keeps it. MSG-900012 is cited and was never kept.
  const ask = [[900011, 'make this one live', now - 7400], [900013, 'start the next thing', now - 60]].map(([id, text, at]) => [id, text, mine, Number(at) * 1000]);
  execFileSync('python3', ['-c', "import sqlite3,json,sys; c=sqlite3.connect(sys.argv[1],timeout=30); c.executemany(\"INSERT OR REPLACE INTO cmd_history (id,text,type,session,ts,origin) VALUES (?,?,'user',?,?,'')\",json.loads(sys.argv[2])); c.commit()", path.join(home, 'amux.db'), JSON.stringify(ask)]);
  // Reviews of the live one: another worker approved an earlier version, then asked for changes; the owner was asked and has not answered.
  execFileSync('python3', ['-c', `import sqlite3,sys
db,repo,sha,mine,other,now=sys.argv[1:6]+[float(sys.argv[6])]
c=sqlite3.connect(db,timeout=30); t='fix: this one is live'
n=c.execute("INSERT INTO review_changes (repo,subject,subject_key,author,latest_patch_id,created_at) VALUES (?,?,?,?,?,?)",(repo,t,t,mine,'n'+sha,now)).lastrowid
for p,s in (('o'+sha,'0'*40),('n'+sha,sha)): c.execute("INSERT INTO review_versions (repo,patch_id,change_id,exact_id,commit_sha,subject,proof,version_at) VALUES (?,?,?,?,?,?,'git',?)",(repo,p,n,p,s,t,now))
for p,k,w,v,at in (('o'+sha,'worker',other,'approved',now-7900),('n'+sha,'worker',other,'changes_requested',now-7500),('n'+sha,'person','owner','requested',None)):
  c.execute("INSERT INTO reviews (change_id,repo,patch_id,exact_id,commit_sha,author_kind,author,requester_kind,requester,reviewer_kind,reviewer,verdict,current,reason,requested_at,decided_at) VALUES (?,?,?,?,?,'worker',?,'worker',?,?,?,?,?,?,?,?)",(n,repo,p,p,sha,mine,mine,k,w,v,p[0]=='n','The till rounds twice.' if v=='changes_requested' else '',now-3700 if at is None else now-8000,at))
c.commit()`, path.join(home, 'amux.db'), slug, live, mine, other, String(now)]);
  put(`sessions/${mine}.env`, `CC_DIR="${repo}"\nCC_TAGS=${group}\n`);
  put(`sessions/${other}.env`, `CC_DIR="${repo}"\n`);
  const key = crypto.createHash('sha1').update(`${url} main`).digest('hex').slice(0, 16);
  const z = (t: number) => new Date(t * 1000).toISOString().replace(/\.\d+Z/, 'Z');
  fs.mkdirSync(path.join(home, 'logs'), { recursive: true });
  fs.appendFileSync(path.join(home, 'logs/land.log'),
    `${z(now - 90000)} ${mine} verdict=land_timeline outcome=failed rc=6 sha=abcdef123 gate_s=- total_s=44 [${key}]\n`
    + `${z(now - 7190)} ${mine} verdict=land_timeline outcome=landed rc=0 sha=${live.slice(0, 9)} gate_s=100 enqueue_s=10 queued_s=20 lease_wait_s=5 compose_s=3 push_s=11 total_s=149 [${key}]\n`);
  fs.appendFileSync(path.join(home, 'deploy-latency.jsonl'),
    [{ sha: old, at: now - 39 * DAY, from_push_s: 60, kind: 'compiled' }, { sha: live, at: now - 7000, from_push_s: 200, kind: 'compiled' }].map(x => JSON.stringify(x) + '\n').join(''));
  put(`locks/land-gate-ci/slot-1/owner`, `${me} ${other} ${now - 20}\n`);
  put(`locks/land-gate-ci/wait-${String(now - 10).padStart(12, '0')}-${me}`, `${me}\nx\n${mine}\n`);
  put(`land-gate/receipts/${live}.json`, JSON.stringify({ patch_id: live, head: live, lane: mine, at: now - 5, secs: 60, pass: true, blocked_by: [], legs: { review: { key: 'subject:something else', secs: 30, cost_usd: 1.25 } } }));
  const run = (id: number, workflow: string, conclusion: string | null, sha: string, secs: number) => ({ id, workflow, title: workflow, status: conclusion ? 'completed' : 'in_progress', conclusion, sha,
    event: 'push', branch: 'main', url: `https://github.com/${slug}/actions/runs/${id}`, by: 'ethan', created: now - id * 1000, started: now - id * 1000, ended: conclusion ? now - id * 1000 + secs : null });
  put('pipelines/github.json', JSON.stringify({
    tried: now + 36000, why: null, runner_of: {},
    runs: { [slug]: { at: now, rows: [run(1, 'land', null, live, 0), run(2, 'rust', 'success', live, 900), run(3, 'rust', 'failure', live, 300)] } },
    reconcile: { [slug]: { at: now, rows: [run(4, 'substrate-reconcile', 'success', live, 120)] } },
    runners: { [slug]: { tried: now, why: 'gh: Resource not accessible by integration (HTTP 403)' } },
  }));
  return { mine, other, group, slug, live, building, files, day: (t: number) => { const d = new Date(t * 1000); return [d.getFullYear(), String(d.getMonth() + 1).padStart(2, '0'), String(d.getDate()).padStart(2, '0')].join('-'); }, now };
}

test('Pipelines shows every land with who, where, what it waits for and when, for the workspace and for one worker', async ({ page }, info) => {
  test.setTimeout(240_000);
  const home = String(info.project.metadata?.home || '');
  expect(home, 'premise: the config names this project\'s AMUX_HOME').not.toBe('');
  const s = seed(home, `${info.project.name}-${Math.random().toString(36).slice(2, 7)}`.toLowerCase());
  const phone = info.project.name !== 'desktop';
  const shot = (name: string) => page.screenshot({ path: info.outputPath(`${name}.png`) });
  const body = page.locator('#pipelines-body'), bar = page.locator('#pipelines-filters');
  // On a phone the filters are one button and a sheet; on a desktop they are in the bar.
  const filter = async (label: string, value: string) => {
    if (!phone) { await bar.getByLabel(label).selectOption(value); return; }
    await bar.getByRole('button', { name: /^Filters/ }).click();
    const sheet = page.locator('#pipe-filters');
    const select = sheet.getByLabel(label);
    expect(await select.evaluate(e => parseFloat(getComputedStyle(e).fontSize)), 'iOS zooms a field under 16px').toBeGreaterThanOrEqual(16);
    await select.selectOption(value);
    await sheet.getByRole('button', { name: 'Close' }).first().click();
  };
  try {
    await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
    await page.goto('/');
    await page.waitForFunction(() => typeof (window as any)._pipeEnter === 'function', { timeout: 20000 });
    await page.evaluate(() => (window as any).fetchSessions());
    const asked: { q: string; bytes: number; ms: number }[] = [];
    page.on('response', async r => {
      if (!r.url().includes('/api/pipelines')) return;
      const n = await r.body().then(b => b.length, () => 0), t = r.request().timing();
      asked.push({ q: new URL(r.url()).search, bytes: n, ms: Math.round(t.responseStart - t.requestStart) });
    });
    const tab = page.locator('#tab-pipelines');
    await tab.scrollIntoViewIfNeeded();
    await tab.click();
    await expect(body.locator('.pipe-relbar h3')).toContainText('Upcoming releases', { timeout: 60_000 });

    // Held to the seeded repository: the CI runner's own checkout is a repository here too.
    await expect.poll(async () => page.evaluate(slug => (window as any)._pipeSelects((0, eval)('_pipe').main).includes(slug), s.slug), { timeout: 60_000 }).toBe(true);
    await filter('Repository', s.slug);
    const row = (text: string) => body.locator('.pipe-row', { hasText: text });
    const live = row('fix: this one is live');
    const tabTo = (name: string) => bar.getByRole('tab', { name }).click();
    // It opens on the upcoming releases: each row answers without being opened.
    const rel = (text: string) => body.locator('.pipe-rl[data-land]:not(.pipe-rl-head)', { hasText: text });
    const up = rel('feat: this one is building');
    await expect(up.locator('.pipe-rl-s')).toContainText('Going live', { timeout: 30_000 });
    await expect(body.locator('.pipe-rl:not(.pipe-rl-head)').first(), 'nearest to live leads').toContainText('feat: this one is building');
    await expect(up.locator('.pipe-st')).toHaveCount(8);
    await expect(up.locator('.pipe-st.active')).toHaveAttribute('title', /^Deploy: .* so far$/);
    await expect(up.locator('.pipe-st').first(), 'a guess says it is one').toHaveAttribute('title', /^Asked: 1 message, inferred/);
    await expect(up.locator('.pipe-st').nth(3), 'nothing recorded is a gap, never a tick').toHaveAttribute('title', /^Checks: not recorded/);
    await expect(body.locator('[data-part="pend"] h3')).toContainText('Asked, no change yet', { timeout: 30_000 });
    const waits = body.locator('.pipe-ask', { hasText: 'start the next thing' });
    await expect(waits.locator('.pipe-rl-s'), 'work shows from the moment it is asked for').toContainText('Not started');
    // Two taps: Prioritize, then the word. The worker is told once, since there is no commit to move.
    const told: string[] = [];
    await page.route('**/api/sessions/*/send', async r => { told.push(r.request().postDataJSON().text); await r.fulfill({ json: { ok: true } }); });
    await waits.getByRole('button', { name: 'Prioritize' }).click();
    const sheet = page.locator('#pipe-prio');
    await expect(sheet).toContainText('This changes order only. It never skips a check');
    await shot('pipelines-priority');
    await sheet.getByRole('button', { name: /^High/ }).click();
    await expect(sheet).toHaveCount(0);
    await expect(waits.locator('.pipe-prio')).toContainText(/High\s*you/);
    await expect.poll(() => told.length, { message: 'one message for one change of setting', timeout: 30_000 }).toBe(1);
    expect(told[0]).toContain('[Priority] MSG-900013: do this before your other open requests');
    await waits.locator('.pipe-prio').click();
    await sheet.getByRole('button', { name: 'Undo: take the priority off' }).click();
    await expect(waits.locator('.pipe-prio')).toHaveText('Prioritize');
    // Turned off on the server, the control goes and the page says why. Every answer says so, since
    // the page asks again by itself while this looks.
    const off = '**/api/pipelines?compact=1**';
    await page.route(off, async r => { const res = await r.fetch(); await r.fulfill({ response: res, json: { ...await res.json(), priorities: { on: false, step_h: 6 } } }); });
    await page.evaluate(() => (window as any)._pipeLoad('main'));
    await expect(body.getByText('Priorities are off on this server')).toBeVisible({ timeout: 30_000 });
    await expect(body.locator('.pipe-prio')).toHaveCount(0);
    await page.unroute(off);
    await page.evaluate(() => (window as any)._pipeLoad('main'));
    await expect(waits.locator('.pipe-prio')).toHaveText('Prioritize', { timeout: 30_000 });
    await page.unroute('**/api/sessions/*/send');
    await expect(up).toContainText(s.mine);
    await expect(up).toContainText('No message cited');
    await expect(up).toContainText('no estimate');
    await expect(body.locator('[data-part="rel"]'), 'what is live is on the next tab').not.toContainText('fix: this one is live');
    await expect(body.locator('.pipe-neck')).toContainText(/\S/);
    await shot('releases-upcoming');
    await tabTo('Released');
    const out = rel('fix: this one is live');
    await expect(out.locator('.pipe-rl-s'), 'what is live has no priority to set').toHaveText('Released', { timeout: 30_000 });
    await expect(out).toContainText('MSG-900011');
    await expect(out).toContainText('make this one live');
    await expect(out, 'MSG-900012 was never recorded here').toContainText('this message is no longer in the history');
    await shot('releases-released');

    // A release is a page: an address, the app's own crumbs, and Back to the same list and place.
    await out.locator('.pipe-rl-open').click();
    const pg = body.locator('[data-part="page"]');
    await expect(pg.locator('h2')).toHaveText('fix: this one is live');
    await expect(pg.locator('.pipe-crumbs')).toContainText('Released');
    await expect(pg.locator('.pipe-crumbs')).toContainText(s.slug);
    const trail = (name: string) => pg.locator('.pipe-trail > li', { has: page.locator('.pipe-step-n', { hasText: name }) });
    await expect(pg.locator('.pipe-trail > li')).toHaveCount(8);
    await expect(trail('Asked')).toContainText('The commit names it.');
    await expect(trail('Task')).toContainText('not recorded');
    await expect(trail('Commit').getByRole('link', { name: s.live.slice(0, 9) })).toHaveAttribute('href', `https://github.com/${s.slug}/commit/${s.live}`);
    await expect(trail('Deploy')).toContainText('3 min 20 s');
    await expect(trail('Review'), 'what was said of this version').toContainText(`${s.other} asked for changes, owner asked to review`);
    const reviews = pg.locator('.pipe-reviews');
    await expect(reviews.locator('.pipe-review.old'), 'an approval of an earlier version is not one of this').toContainText('approved an older version');
    await expect(reviews).toContainText('The till rounds twice.');
    await expect(reviews).toContainText(`by ${s.mine}`);
    await shot('release-trail');
    const step = (name: string) => pg.locator('.pipe-steps li', { has: page.locator('.pipe-step-n', { hasText: name }) });
    await expect(step('Queue'), 'no gate log: said, not drawn as zero').toContainText('Not measured');
    await expect(step('Merge and push')).toContainText('39 s');
    await expect(step('Merge and push')).toContainText('25 s of it waiting');
    await expect(step('Build')).toContainText('3 min 20 s');
    await expect(step('Build').locator('.pipe-where')).toHaveText(/This (Mac|server)/);
    await expect(step('Review'), 'no receipt: said, not drawn as zero').toContainText('Not measured');
    await pg.locator('summary', { hasText: 'Commit and files' }).click();
    await expect(pg.getByRole('link', { name: 'Diff on GitHub' })).toHaveAttribute('href', `https://github.com/${s.slug}/commit/${s.live}`, { timeout: 30_000 });
    await expect(pg).toContainText('Resource use not recorded');
    await shot('release-page');
    await pg.getByRole('button', { name: 'Send to worker' }).click();
    const send = page.locator('#pipe-send');
    await expect(send.locator('#pipe-s-worker')).toHaveValue(s.mine);
    const text = await send.locator('#pipe-s-text').inputValue();
    expect(text).toContain('Change: "fix: this one is live"');
    expect(text).toContain('Owner messages: MSG-900011, MSG-900012');
    expect(text).toContain('#view=pipelines&at=');
    await shot('pipelines-send');
    let sent = 0;
    page.on('request', q => { if (/\/api\/sessions\/[^/]+\/send/.test(q.url())) sent++; });
    await send.locator('#pipe-s-worker').fill('nobody-by-this-name');
    await send.getByRole('button', { name: 'Send', exact: true }).click();
    await expect(send.locator('#pipe-s-err')).toHaveText('No worker is named nobody-by-this-name.');
    expect(sent).toBe(0);
    await page.goBack();
    await expect(send, 'back closes the sheet').toHaveCount(0);
    await expect(pg.locator('h2'), 'and stays on the release').toBeVisible();
    const address = await page.evaluate(() => location.href);
    await page.reload();
    await expect(pg.locator('h2'), 'the address opens the release').toHaveText('fix: this one is live', { timeout: 60_000 });
    // Starting up writes the bare tab first and the release a moment later.
    await expect.poll(() => page.evaluate(() => location.href)).toBe(address);
    await pg.locator('.pipe-crumbs').getByRole('button', { name: 'Released' }).click();
    await expect(out).toBeVisible({ timeout: 30_000 });
    await expect(pg.locator('h2')).toBeHidden();
    // One Back from a release is the list it came from.
    await out.locator('.pipe-rl-open').click();
    await expect(pg.locator('h2')).toBeVisible();
    await page.waitForTimeout(900);
    await page.goBack();
    await expect(out, 'one Back, not two').toBeVisible({ timeout: 10_000 });
    // From the message: one row for each thing asked, with what it made.
    await tabTo('By message');
    const fromMessage = body.locator('[data-part="asked"] .pipe-ask', { hasText: 'make this one live' });
    await expect(fromMessage.locator('.pipe-rl-s')).toHaveText('Live', { timeout: 30_000 });
    await shot('pipelines-by-message');
    await fromMessage.getByRole('link', { name: 'fix: this one is live' }).click();
    await expect(pg.locator('h2')).toHaveText('fix: this one is live', { timeout: 30_000 });
    await page.goBack();
    await expect(fromMessage).toBeVisible({ timeout: 10_000 });
    await tabTo('Overview');

    // The first screen says what is live and what is moving, with nothing to scroll past.
    const tile = (t: string) => body.locator('.pipe-tile', { hasText: t });
    await expect(tile('Live now')).toContainText(s.live.slice(0, 9));
    await expect(tile('In progress')).toContainText('1');
    await expect(tile('Stuck').locator('b')).toHaveText('0');
    const first = await page.evaluate(() => { const r = document.querySelector('#pipelines-body .pipe-tiles')!.getBoundingClientRect(); return { bottom: r.bottom, h: innerHeight }; });
    expect(first.bottom).toBeLessThan(first.h);
    await shot('pipelines-first');

    // Every change counted by phase, who they wait on, and who owes a review.
    const phase = (n: string) => body.locator('.pipe-phase', { hasText: n });
    await expect(phase('Live').locator('b'), 'one deploy two hours ago took the six older commits live with it').toHaveText('7');
    await expect(phase('Deploying').locator('b')).toHaveText('1');
    await expect(phase('Stopped').locator('b')).toHaveText('1');
    await expect(phase('Written'), 'said, not drawn as zero').toContainText('not recorded');
    await expect(body.locator('[data-part="waits"]')).toContainText(s.mine);
    const owed = body.locator('[data-part="waits"] .pipe-wait-row', { hasText: 'fix: this one is live' });
    await expect(owed).toContainText('The owner');
    await expect(owed).toContainText('1 review, oldest 1 h');
    await body.locator('.pipe-by').getByRole('button', { name: 'Worker' }).click();
    await expect(body.locator('[data-part="table"] .pipe-wait-row', { hasText: s.mine })).toContainText('1 stopped in 7 days', { timeout: 20_000 });

    // A tap on a phase lists the changes behind its number.
    await phase('Deploying').click();
    await expect(body.locator('.pipe-row')).toHaveCount(1, { timeout: 20_000 });
    await body.getByRole('button', { name: /^Remove the filter Phase/ }).click();
    await expect(live.locator('.status-badge')).toHaveText('Live', { timeout: 30_000 });
    await expect(live).toContainText(s.mine);
    // The time to scale: waiting apart from work, with the target on it.
    await expect(live.locator('.pipe-bar rect.wait')).toHaveCount(1);
    await expect(live.locator('.pipe-target')).toHaveCount(1);


    // On main and not running yet is still in progress.
    const building = body.locator('[data-part="flying"] .pipe-row', { hasText: 'feat: this one is building' });
    await expect(building.locator('.status-badge')).toHaveText('Build');
    await expect(building).toContainText('Waiting for the builder');
    await expect(row('ended before it pushed').locator('.status-badge')).toHaveText('Failed');

    // The calendar: asked for when it nears the screen, newest week first, a value on focus or
    // tap, and a day lists its lands.
    await tabTo('Overview');
    const cal = body.locator('.pipe-cal');
    await cal.scrollIntoViewIfNeeded();
    await expect(cal.locator('h3')).toHaveText(`9 lands in the last year in ${s.slug}`, { timeout: 30_000 });
    const g = await cal.locator('.pipe-cal-scroll').evaluate(el => ({ over: el.scrollWidth - el.clientWidth, x: el.scrollLeft, days: el.querySelectorAll('.pipe-days .pipe-day').length }));
    expect(g.days).toBeGreaterThan(364);
    if (phone) { expect(g.over, 'a year does not fit a phone, so it scrolls').toBeGreaterThan(100); expect(g.x, 'and opens at the newest week').toBeGreaterThanOrEqual(g.over - 2); }
    await expect(cal.locator('.pipe-days .pipe-day').first(), 'before the repository began').toHaveClass(/none/);
    const day = cal.locator(`.pipe-day[data-day="${s.day(s.now - 10 * DAY)}"]`);
    await expect(day).toHaveClass(/l[1-4]/);
    await day.focus();
    await expect(page.locator('#pipe-tip')).toContainText('6 lands');
    await shot('pipelines-calendar');
    await day.click();
    await expect(body.locator('.pipe-row')).toHaveCount(6);
    await expect(row('feat: busy day 3')).toBeVisible();
    await body.getByRole('button', { name: 'Show every day' }).click();
    await expect(live).toBeVisible();

    // The choice is in the address and survives a reload.
    await expect.poll(() => page.evaluate(() => decodeURIComponent(location.href))).toMatch(/tab=lands.*repo=|repo=.*tab=lands/);
    await page.reload();
    await expect(live, 'the section and the filter both come back').toBeVisible({ timeout: 60_000 });
    if (phone) await expect(bar.getByRole('button', { name: 'Filters (1)' })).toBeVisible();

    // System: the sections, and what could not be measured in them.
    await bar.getByRole('tab', { name: 'System' }).click();
    const sec = (t: string) => body.locator('.pol-sec', { has: page.locator('h3', { hasText: t }) });
    await expect(sec('Runner capacity')).toContainText('Resource not accessible by integration', { timeout: 30_000 });
    await expect(sec('Runner capacity').locator('.pipe-line', { hasText: 'Land runners' })).toContainText('? idle');
    await expect(sec('Automated workflows')).toContainText('1 passed · 1 failed');
    await expect(sec('Infrastructure reconciliation')).toContainText('Passed');
    await expect(sec('Release history')).toContainText('3 min 20 s from push to live');
    await expect(sec('What was read')).toContainText('commits on main');
    await shot('pipelines-system');
    await bar.getByRole('tab', { name: 'Speed' }).click();
    await expect(body.locator('[data-part="speed"]')).toContainText('Not measured: the CI/CD audit has not run on this server', { timeout: 30_000 });
    await tabTo('Changes');

    // Every width a phone comes in, both ways up: nothing scrolls sideways, every control is a
    // finger wide, and the sections stay at the bottom of the screen.
    for (const [w, h] of phone ? [[360, 740], [390, 844], [430, 932], [844, 390]] : [[1280, 800], [768, 1024]]) {
      await page.setViewportSize({ width: w, height: h });
      await expect(live).toBeVisible();
      const fit = await page.evaluate(() => {
        const b = document.getElementById('pipelines-body')!, view = document.getElementById('pipelines-view')!, top = document.querySelector('#pipelines-view .pipe-topbar')!.getBoundingClientRect();
        const small = [...view.querySelectorAll<HTMLElement>('button:not(.pipe-day), a, select')].filter(e => { const r = e.getBoundingClientRect(); return r.height > 0 && r.height < 43.5; }).map(e => e.className);
        const wide = [...document.querySelectorAll('body *')].filter(e => { const r = e.getBoundingClientRect(); return r.width > 0 && r.right > innerWidth + 1; }).slice(0, 8).map(e => e.tagName + '#' + e.id + '.' + String(e.getAttribute('class')).slice(0, 40) + ' ' + Math.round(e.getBoundingClientRect().right));
        return { wide, page: document.documentElement.scrollWidth - innerWidth, body: b.scrollWidth - b.clientWidth, small, gap: innerHeight - top.bottom, issues: (window as any)._uiComponentCheck(view).issues };
      });
      expect(fit.page, `${w}x${h}: ${fit.wide.join(', ')}`).toBeLessThanOrEqual(1);
      expect(fit.body, `${w}x${h}`).toBeLessThanOrEqual(1);
      if (phone) { expect(fit.small, `${w}x${h}: 44 px targets`).toEqual([]); expect(fit.gap, `${w}x${h}: the sections are under the thumb`).toBeLessThanOrEqual(1); }
      if (w <= 600) expect(fit.issues).toEqual([]);
      for (const view of ['Upcoming', 'Released', 'By message', 'Overview', 'Changes', 'Spend']) {
        await tabTo(view);
        const over = await page.evaluate(() => [document.documentElement.scrollWidth - innerWidth, (b => b.scrollWidth - b.clientWidth)(document.getElementById('pipelines-body')!)]);
        expect(Math.max(...over), `${view} at ${w}x${h}`).toBeLessThanOrEqual(1);
        const cut = await page.evaluate(() => { const f = document.querySelector('#pipelines-view .pipe-filter-btn')!.getBoundingClientRect(); return f.width ? f.right - innerWidth : 0; });
        expect(cut, `the filters are on screen at ${w}`).toBeLessThanOrEqual(0);
        if (view === 'Spend' && phone) expect(await body.locator('[data-part="spend"] .pipe-chart-scroll').evaluate(e => e.scrollWidth - e.clientWidth - e.scrollLeft), 'the chart opens at the newest day').toBeLessThanOrEqual(2);
        await page.evaluate(() => scrollTo(0, 0));
        await shot(`pipelines-${view.toLowerCase()}-${w}x${h}`);
      }
      await tabTo('Changes');
      for (const scheme of ['dark', 'light']) {
        await page.evaluate(x => { (window as any)._applyTheme(x === 'light'); }, scheme);
        await shot(`pipelines-${w}x${h}-${scheme}`);
      }
    }
    await page.setViewportSize(info.project.use.viewport || { width: 1280, height: 800 });

    // Spend: a budget is set through the page, shown against what was spent, and refused to a worker.
    await bar.getByRole('tab', { name: 'Spend' }).click();
    const spend = body.locator('[data-part="spend"]');
    await expect(spend).toContainText('This month by location', { timeout: 30_000 });
    await expect(spend.locator('.pipe-line', { hasText: 'GitHub' }).first()).toContainText(/not recorded|\$0/i);
    await spend.getByRole('button', { name: 'Add a budget' }).click();
    const form = page.locator('#pipe-budget');
    await form.locator('#pipe-b-scope').selectOption('worker');
    await form.locator('#pipe-b-name').fill(s.mine);
    await form.locator('#pipe-b-day-max').fill('1.50');
    await form.locator('#pipe-b-counts').selectOption('all');
    await shot('pipelines-budget-form');
    await form.getByRole('button', { name: 'Save' }).click();
    await expect(form).toHaveCount(0);
    const budget = spend.locator('.pipe-budget', { hasText: s.mine });
    await expect(budget).toContainText('Today $1.25', { timeout: 30_000 });
    await expect(budget.locator('.status-badge'), '1.25 of 1.50 is past 80%').toHaveText('Near');
    await expect(spend, 'a review on a subscription is usage, not money').toContainText('Review usage, at list price');
    await shot('pipelines-spend');
    const refused = await page.evaluate(async w => (await fetch('/api/pipelines/budgets', { method: 'PUT', headers: { 'Content-Type': 'application/json', 'X-Amux-Session': w }, body: JSON.stringify({ scope: 'worker', name: w, day: { max: 999 } }) })).status, s.mine);
    expect(refused, 'a worker cannot raise its own budget').toBe(403);
    await tabTo('Changes');
    await expect(live).toBeVisible();

    // What a slow phone waits for: the first answer is small, and the sections are separate.
    const small = asked.filter(a => a.q.includes('compact=1')).pop()!;
    console.log(`[pipelines] first request: ${small.bytes} bytes, ${small.ms} ms to first byte; calendar: ${JSON.stringify(asked.filter(a => a.q.includes('calendar')).pop())}`);
    expect(small.bytes).toBeLessThan(60_000);

    // Offline: the last answer stays, with its age.
    await page.route('**/api/pipelines?compact=1**', r => r.abort());
    await page.evaluate(() => (window as any)._pipeLoad('main'));
    await expect(body.locator('.pipe-stale')).toContainText('Showing data from');
    await expect(live).toBeVisible();
    await page.unroute('**/api/pipelines?compact=1**');

    // In the line: its place, with no commit recorded.
    await filter('Repository', '');
    await filter('State', 'queued');
    await tabTo('Changes');
    const waiting = body.locator('.pipe-row', { hasText: s.mine });
    await expect(waiting, 'only the land in the line').toHaveCount(1, { timeout: 30_000 });
    await expect(waiting).toContainText('Waiting for a slot in the CI line, place 1 of 1', { timeout: 30_000 });

    // The worker's own tab: the same view, held to it.
    await page.evaluate(w => (window as any).openPeek(w), s.mine);
    await page.evaluate(() => (window as any).setPeekTab('pipelines'));
    const panel = page.locator('#peek-pipelines-panel');
    await expect(panel.locator('.pipe-rl', { hasText: 'feat: this one is building' }), 'a worker opens on its own upcoming releases').toBeVisible({ timeout: 30_000 });
    await expect(panel.locator('.pipe-rl', { hasText: s.other })).toHaveCount(0);
    await shot('pipelines-worker-overview');
    await panel.getByRole('tab', { name: 'Changes' }).click();
    await expect(panel.locator('.pipe-row', { hasText: 'fix: this one is live' })).toBeVisible({ timeout: 30_000 });
    await expect(panel.locator('.pipe-row', { hasText: 'feat: busy day' }), 'another worker\'s lands').toHaveCount(0);
    await expect(panel.getByLabel('Worker')).toHaveCount(0);
    await panel.getByRole('tab', { name: 'Overview' }).click();
    await panel.locator('.pipe-cal').scrollIntoViewIfNeeded();
    await expect(panel.locator('.pipe-cal h3')).toHaveText(`3 lands in the last year by ${s.mine}`, { timeout: 30_000 });
    const peekFit = await page.locator('#peek-pipelines-body').evaluate(el => ({ side: el.scrollWidth - el.clientWidth, share: el.clientHeight / innerHeight }));
    expect(peekFit.side).toBeLessThanOrEqual(1);
    expect(peekFit.share, 'the content keeps at least half the screen').toBeGreaterThanOrEqual(0.5);
    await shot('pipelines-worker');
  } finally {
    for (const f of s.files) fs.rmSync(f, { recursive: true, force: true });
  }
});

// Closing a sheet takes its history entry off; the address under it is from before the choice.
test('filters picked quickly in a sheet stay picked', async ({ page }, info) => {
  test.skip(info.project.name === 'desktop', 'the sheet is a phone\'s');
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._pipeEnter === 'function');
  await page.evaluate(() => (window as any).switchView('pipelines'));
  const bar = page.locator('#pipelines-filters');
  const pick = async (label: string, v: string, wait: number) => { await bar.getByRole('button', { name: /^Filters/ }).click(); const s = page.locator('#pipe-filters'); await s.getByLabel(label).selectOption(v); await page.waitForTimeout(wait); await s.getByRole('button', { name: 'Close' }).first().click(); };
  const bad: string[] = [];
  for (let i = 0; i < 10; i++) {
    const w = [0, 0, 0, 25, 70][i % 5], a = i % 2 ? 'queued' : 'live', b = i % 2 ? 'gke' : 'local';
    await pick('State', a, w); await pick('Where it ran', b, [0, 0, 40, 0, 90, 0, 150][i % 7]); await bar.getByRole('tab', { name: i % 2 ? 'Changes' : 'Overview' }).click();
    await page.waitForTimeout(700);
    const got = await page.evaluate(() => (window as any)._pipeSub((window as any).eval('_pipe.main')));
    if (!got.includes('state=' + a) || !got.includes('=' + b)) bad.push(`${i}: want ${a} ${b}, got ${got}`);
  }
  expect(bad).toEqual([]);
});

// "Where is X right now?" (MSG-167484, MSG-167493): search, filters and moving about are one system.
test('Pipelines finds anything by what is remembered of it, and every step has a way back', async ({ page }, info) => {
  test.setTimeout(240_000);
  const home = JSON.parse(process.env.AMUX_E2E_HOMES || '{}')[info.project.name];
  const s = seed(home, `${info.project.name}-s${Math.random().toString(36).slice(2, 7)}`.toLowerCase());
  const phone = info.project.name !== 'desktop';
  const shot = (name: string) => page.screenshot({ path: info.outputPath(name + '.png') });
  try {
    await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
    await page.goto('/#view=pipelines');
    const view = page.locator('#pipelines-view'), body = page.locator('#pipelines-body'), box = body.getByRole('combobox', { name: 'Search pipelines' });
    // The heading of whichever list is on screen.
    const title = body.locator('.pipe-relbar h3:visible').first();
    await expect(title).toContainText('Upcoming releases', { timeout: 60_000 });

    // The strip: a count is a tap from the rows it counts.
    const strip = body.locator('.pipe-strip');
    await expect(strip.locator('.btn')).toHaveCount(7, { timeout: 60_000 });
    const asked = strip.locator('.btn', { hasText: /Asked$/ });
    const n = Number((await asked.locator('b').textContent())!.replace(/\D/g, ''));
    await asked.click();
    await expect(asked).toHaveAttribute('aria-pressed', 'true');
    await expect(body.locator('.pipe-hit-g:visible')).toHaveCount(1, { timeout: 30_000 });
    await expect(body.locator('.pipe-hit-g .pol-count')).toHaveText(String(n));
    await shot('search-strip');
    await asked.click();
    await expect(title).toContainText('Upcoming releases');

    // One tap on a phone, "/" on a desktop.
    if (phone) { await expect(box).toBeHidden(); await view.getByRole('button', { name: 'Search pipelines' }).click(); } else await page.keyboard.press('/');
    await expect(box).toBeFocused();
    await expect(body.locator('.pipe-find-start')).toContainText('Failed today', { timeout: 30_000 });
    const hit = (text: string) => body.locator('.pipe-hit:visible', { hasText: text });
    const ask = async (q: string) => { await box.fill(q); await expect.poll(() => page.evaluate(() => { const p = (0, eval)('_pipe').main; return p.found?.q; }), { timeout: 30_000 }).toBe(q); };

    // His own words, a message id, a sha before and after the rebase, a file, a worker.
    await ask(`this one live ${s.mine}`);
    await expect(hit('fix: this one is live').locator('.pipe-hit-at')).toContainText(/^Live since /);
    for (const q of [`MSG-900011 ${s.mine}`, s.live.slice(0, 8), s.live]) { await ask(q); await expect(hit('fix: this one is live'), q).toHaveCount(1); }
    await expect(body.locator('.pipe-hit:visible mark').first()).toBeVisible();
    await ask(`start the next ${s.mine}`);
    await expect(hit('start the next thing').locator('.pipe-hit-at')).toContainText('Asked, not started');
    await ask(`worker:${s.mine}`);
    const groups = await body.locator('.pipe-hit-g:visible').evaluateAll(g => g.map(e => Number(e.querySelector('.pol-count')!.textContent)));
    const total = Number((await title.textContent())!.replace(/\D/g, ''));
    expect(groups.reduce((a, b) => a + b, 0), 'the groups add up').toBe(total);
    await shot('search-worker');

    // What the words matched is on each result and counted above them, and a count lists exactly those.
    await ask(s.mine);
    await expect(body.locator('.pipe-hit-why:visible', { hasText: 'Matched the' }).first()).toBeVisible();
    const ways = body.locator('.pipe-ways:visible');
    const one = ways.getByRole('button', { name: /^Worker / });
    const byWorker = Number((await one.locator('.pol-count').textContent())!.replace(/\D/g, ''));
    await one.click();
    await expect(one).toHaveAttribute('aria-pressed', 'true', { timeout: 30_000 });
    await expect(title).toHaveText(new RegExp(`^${byWorker} results?$`));
    await shot('search-ways');

    // Nothing found says what was looked through, and what is closest.
    await ask(`start the next zebra ${s.mine}`);
    await expect(body.locator('.pol-empty:visible')).toContainText('No change found.');
    await expect(body.locator('.pol-empty:visible')).toContainText('MSG-900013 mentions it');
    await expect(body.locator('.pol-why:visible').last()).toContainText('changes back to');
    await shot('search-none');

    // The search is the address: it opens a release, crumbs and Back return to the same results.
    await ask(`busy day ${s.slug}`);
    await expect(hit('feat: busy day')).toHaveCount(6);
    await expect(hit('feat: busy day 3').locator('.pipe-hit-open'), 'highlighting keeps the spaces').toHaveText('feat: busy day 3', { useInnerText: true });
    await expect.poll(() => page.evaluate(() => decodeURIComponent(decodeURIComponent(location.href)))).toContain('q=busy+day');
    await hit('feat: busy day 3').locator('.pipe-hit-open').click();
    const pg = body.locator('[data-part="page"]');
    await expect(pg.locator('h2')).toHaveText('feat: busy day 3', { timeout: 30_000 });
    await expect(pg.locator('.pipe-crumbs')).toContainText('Search: busy day');
    await expect(pg.locator('.pipe-steps-nav')).toContainText('of 6');
    const at = Number((await pg.locator('.pipe-steps-nav span').textContent())!.split(' ')[0]);
    await pg.locator('.pipe-steps-nav').getByRole('button', { name: at < 6 ? 'Next' : 'Previous' }).click();
    await expect(pg.locator('h2')).not.toHaveText('feat: busy day 3');
    await pg.getByRole('button', { name: /^Commit: / }).click();
    await expect(pg.locator('.pipe-trail li[data-step="commit"]')).toBeFocused();
    await expect(pg.locator('.pipe-gaps, .pipe-trail li.gap').first()).toContainText(/not recorded/i);
    await shot('search-page');
    await page.waitForTimeout(500);
    await page.goBack();
    await expect(hit('feat: busy day'), 'one Back is the results').toHaveCount(6, { timeout: 30_000 });
    // At once: the address says so already.
    await page.reload();
    await expect(hit('feat: busy day'), 'and a reload keeps them').toHaveCount(6, { timeout: 60_000 });

    // A picked filter and a typed one are the same thing, and one Clear takes them all off.
    await body.getByLabel('Filter by stage').selectOption('live');
    await expect.poll(() => page.evaluate(() => (0, eval)('_pipe').main.q)).toContain('stage:live');
    await body.getByRole('button', { name: 'Remove the filter Stage: Live' }).click();
    await expect.poll(() => page.evaluate(() => (0, eval)('_pipe').main.q)).not.toContain('stage:');
    await body.locator('.pipe-find').getByRole('button', { name: 'Clear' }).click();
    await expect(title).toContainText('Upcoming releases', { timeout: 30_000 });

    // Any list can be grouped, and a section a filter cannot reach says so.
    await view.getByRole('tab', { name: 'Released' }).click();
    await page.evaluate(slug => (window as any)._pipeSet('main', 'repo', slug), s.slug);
    await body.locator('select[aria-label="Group"]:visible').selectOption('worker');
    await expect(body.locator('.pipe-hit-g h3:visible').first()).toContainText('pw-', { timeout: 30_000 });
    await expect(body.locator('.pipe-active')).toContainText('Repository: ' + s.slug);
    await shot('released-by-worker');
    await view.getByRole('tab', { name: 'Spend' }).click();
    await expect(body.locator('[data-part="active"]')).toContainText('cannot narrow this section');
    await view.getByRole('tab', { name: 'Released' }).click();
    await body.locator('select[aria-label="Group"]:visible').selectOption('');
    await expect(body.locator('.pipe-rl[data-land^="commit/"]:visible').first()).toBeVisible({ timeout: 30_000 });

    // The keys.
    if (!phone) {
      await page.evaluate(() => (document.activeElement as HTMLElement)?.blur());
      await page.keyboard.press('j'); await page.keyboard.press('j');
      const second = await page.evaluate(() => document.activeElement?.textContent);
      await page.keyboard.press('Enter');
      await expect(pg.locator('h2')).toHaveText(second!, { timeout: 30_000 });
      await page.waitForTimeout(500);
      await page.keyboard.press('Escape');
      await expect(pg.locator('h2')).toBeHidden({ timeout: 10_000 });
      await page.keyboard.press('?');
      await expect(page.locator('#pipe-keys')).toContainText('Next and previous');
      await page.keyboard.press('Escape');
      await expect(page.locator('#pipe-keys')).toHaveCount(0);
      await page.keyboard.press('ControlOrMeta+k');
      await page.locator('#cmdk-input').fill('this one is live');
      await expect(page.locator('#cmdk-overlay')).toContainText('Live since', { timeout: 30_000 });
      await page.keyboard.press('Escape');
    }

    // It fits a phone, and everything is a finger wide.
    await page.evaluate(() => (window as any)._pipeFindGo('main', 'busy day'));
    await expect(hit('feat: busy day').first()).toBeVisible({ timeout: 30_000 });
    for (const [w, h] of phone ? [[360, 740], [390, 844]] : [[1440, 900], [768, 1024]]) {
      await page.setViewportSize({ width: w, height: h });
      const fit = await page.evaluate(() => {
        const b = document.getElementById('pipelines-body')!;
        const small = [...b.querySelectorAll<HTMLElement>('button, .pipe-hit-open, select, input')].filter(e => { const r = e.getBoundingClientRect(); return r.height > 0 && r.height < 43.5; }).map(e => e.className);
        return { side: Math.max(document.documentElement.scrollWidth - innerWidth, b.scrollWidth - b.clientWidth), small, issues: (window as any)._uiComponentCheck(b).issues };
      });
      expect(fit.side, `${w}x${h}`).toBeLessThanOrEqual(1);
      if (phone) { expect(fit.small, `${w}: 44 px targets`).toEqual([]); expect(fit.issues).toEqual([]); }
      await shot(`search-${w}`);
    }
  } finally {
    for (const f of s.files) fs.rmSync(f, { recursive: true, force: true });
  }
});
