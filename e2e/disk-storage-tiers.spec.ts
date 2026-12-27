// The owner, 2026-10-29: "folders that we watch and migrate them to and from our
// selected hdd to local mac drive based on access patterns ... configurable in
// the disk amux tab". Nothing here is stubbed: the real server moves real
// files. The folders are throwaway trees made by this spec, and the cold root
// is a temp folder, or a folder under AMUX_E2E_TIER_ROOT (point it at a real
// external drive, e.g. /Volumes/Bulk/amux-e2e-tier, to cross a disk boundary).
import {test, expect} from './fixtures';
import type {Page} from './fixtures';
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import {createHash} from 'node:crypto';
import {execFileSync} from 'node:child_process';

test.describe.configure({mode: 'serial'});

const DAY = 86_400;
let base = '';
let cold = '';

test.beforeAll(async ({}, info) => {
  base = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), `amux-tier-${info.project.name}-`)));
  const root = process.env.AMUX_E2E_TIER_ROOT;
  cold = root ? path.join(root, `${info.project.name}-${process.pid}-${Date.now()}`) : path.join(base, 'cold-drive');
});

test.afterAll(async () => {
  for (const d of [base, cold, cold && cold + '-files']) if (d) fs.rmSync(d, {recursive: true, force: true});
});

/** A small project-like tree: nested folders, a binary file, a hard link. */
function makeTree(root: string, ageDays = 0) {
  fs.mkdirSync(path.join(root, 'runs/2026-10'), {recursive: true});
  fs.writeFileSync(path.join(root, 'README.md'), '# fixture\n');
  fs.writeFileSync(path.join(root, 'runs/2026-10/output.bin'), Buffer.alloc(256 * 1024, 7));
  fs.writeFileSync(path.join(root, 'runs/notes.txt'), 'notes');
  fs.linkSync(path.join(root, 'README.md'), path.join(root, 'runs/README.hardlink'));
  if (ageDays) ageTree(root, ageDays);
}

/** Set every file and folder's atime and mtime `ageDays` back. */
function ageTree(root: string, ageDays: number) {
  const t = Date.now() / 1000 - ageDays * DAY;
  const walk = (d: string) => {
    for (const e of fs.readdirSync(d, {withFileTypes: true})) {
      const p = path.join(d, e.name);
      if (e.isDirectory()) walk(p);
      fs.utimesSync(p, t, t);
    }
    fs.utimesSync(d, t, t);
  };
  walk(root);
}

/** relative path -> sha256, reading through a link at the root. */
function digest(root: string): Record<string, string> {
  const out: Record<string, string> = {};
  const walk = (d: string, rel: string) => {
    for (const e of fs.readdirSync(d, {withFileTypes: true}).sort((a, b) => a.name.localeCompare(b.name))) {
      const p = path.join(d, e.name), r = path.join(rel, e.name);
      if (e.isDirectory()) walk(p, r);
      else out[r] = createHash('sha256').update(fs.readFileSync(p)).digest('hex');
    }
  };
  walk(root, '');
  return out;
}

const card = (page: Page, p: string) => page.locator(`.tier-folder[data-tier-path="${p}"]`);

async function openDisk(page: Page) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/#view=disk', {waitUntil: 'domcontentloaded'});
  await expect(page.locator('#tier-title')).toBeVisible();
}

async function chooseColdRoot(page: Page, p: string) {
  await page.selectOption('#tier-drive-pick', '');
  await page.click('#tier-drive-save');
  const input = page.locator('#modal-prompt-input');
  await input.fill(p);
  await input.press('Enter');
}

async function watch(page: Page, p: string, days = 14) {
  await page.fill('#tier-add-path', p);
  await page.fill('#tier-add-days', String(days));
  await page.click('#tier-add-btn');
  await expect(card(page, p)).toBeVisible();
  // The add queues a check that measures it.
  await expect(card(page, p)).toContainText('files', {timeout: 30_000});
}

test('watch a folder, move it to the cold drive and back, from the Disk tab', async ({page}) => {
  const src = path.join(base, 'projects/customer-a/data');
  makeTree(src);
  const before = digest(src);
  await openDisk(page);
  await expect(page.locator('#tier-empty')).toBeVisible();

  await chooseColdRoot(page, cold);
  await expect(page.locator('#tier-drive-text')).toContainText(cold);
  // A folder not created yet still reports its drive's space (live bug, 2026-10-29).
  await expect(page.locator('#tier-drive-text')).not.toContainText('0 B free of 0 B');
  expect(fs.statSync(cold).isDirectory()).toBe(true);

  await watch(page, src);
  const c = card(page, src);
  await expect(c).toHaveAttribute('data-tier-location', 'mac');
  await expect(c.locator('[data-tier-state]')).toHaveText('On this Mac');

  await c.locator('[data-tier-act="to-hdd"]').click();
  await expect(c).toHaveAttribute('data-tier-location', 'hdd', {timeout: 60_000});
  await expect(c.locator('[data-tier-state]')).toHaveText('On the cold drive');
  await expect(c.locator('[data-tier-note="moved"]')).toContainText('moved to the cold drive');
  await expect(c.locator('[data-tier-note="reads"]')).toContainText('comes back at 3, or on any write');

  // What a user actually depends on: the old path still works and holds the same bytes.
  expect(fs.lstatSync(src).isSymbolicLink()).toBe(true);
  const target = fs.readlinkSync(src);
  expect(target.startsWith(cold + '/')).toBe(true);
  expect(digest(src)).toEqual(before);
  expect(digest(target)).toEqual(before);
  expect(fs.statSync(path.join(target, 'runs/README.hardlink')).nlink).toBe(2);
  expect(fs.existsSync(src + '.amux-tier-old')).toBe(false);

  // It survives a reload.
  await page.reload({waitUntil: 'domcontentloaded'});
  await expect(card(page, src)).toHaveAttribute('data-tier-location', 'hdd');

  await card(page, src).locator('[data-tier-act="to-mac"]').click();
  await expect(card(page, src)).toHaveAttribute('data-tier-location', 'mac', {timeout: 60_000});
  const m = fs.lstatSync(src);
  expect(m.isDirectory() && !m.isSymbolicLink()).toBe(true);
  expect(digest(src)).toEqual(before);
  expect(fs.existsSync(target)).toBe(false);
  for (const s of ['.amux-tier-link', '.amux-tier-new', '.amux-tier-old']) expect(fs.existsSync(src + s)).toBe(false);

  // Stop watching moves nothing.
  await card(page, src).locator('[data-tier-act="unwatch"]').click();
  await page.locator('#modal-btns button.primary').click();
  await expect(card(page, src)).toHaveCount(0);
  expect(digest(src)).toEqual(before);
});

test('the policy moves an idle folder out, and brings it back once it is used', async ({page}) => {
  const src = path.join(base, 'projects/customer-b/archive');
  makeTree(src);
  // digest() reads every file, and on Linux (relatime) that read sets an atime
  // older than the mtime to now, so the folder looked used a moment ago and the
  // policy rightly kept it (red on all three engines on CI, 50d4a37f8). Age the
  // tree after reading it.
  const before = digest(src);
  ageTree(src, 30);
  await openDisk(page);
  await expect(page.locator('#tier-drive-text')).toContainText(cold);
  await expect(page.locator('#tier-auto')).toBeChecked();
  await watch(page, src, 14);
  const c = card(page, src);
  // Added folders are checked right away; 30 idle days is past the 14-day limit.
  await page.click('#tier-run');
  await expect(c).toHaveAttribute('data-tier-location', 'hdd', {timeout: 60_000});
  await expect(c.locator('[data-tier-note="moved"]')).toContainText('by policy');
  expect(digest(src)).toEqual(before);

  // A Check now right away must not bounce it back: the move itself is not a use.
  await page.click('#tier-run');
  await expect(page.locator('#tier-run')).toBeEnabled({timeout: 30_000});
  await expect(c).toHaveAttribute('data-tier-location', 'hdd');

  // A worker uses it through the old path.
  await page.waitForTimeout(11_000);
  fs.writeFileSync(path.join(src, 'runs/new-result.json'), '{"ok":true}');
  await page.click('#tier-run');
  await expect(c).toHaveAttribute('data-tier-location', 'mac', {timeout: 60_000});
  await expect(c.locator('[data-tier-note="moved"]')).toContainText('this Mac');
  expect(fs.lstatSync(src).isSymbolicLink()).toBe(false);
  expect(fs.readFileSync(path.join(src, 'runs/new-result.json'), 'utf8')).toBe('{"ok":true}');
  expect({...digest(src), 'runs/new-result.json': undefined}).toEqual({...before, 'runs/new-result.json': undefined});
});

test('a folder that keeps growing: old subfolders move, new ones stay and are found', async ({page}) => {
  const runs = path.join(base, 'projects/customer-c/runs');
  makeTree(path.join(runs, 'run-2026-09-01'), 30);
  makeTree(path.join(runs, 'run-2026-09-02'), 30);
  makeTree(path.join(runs, 'run-today'));
  await openDisk(page);
  await page.fill('#tier-add-path', runs);
  await page.fill('#tier-add-days', '14');
  await page.check('#tier-add-each');
  await page.click('#tier-add-btn');
  const root = page.locator(`.tier-root[data-tier-path="${runs}"]`);
  await expect(root.locator('[data-tier-summary]')).toContainText('3 subfolders', {timeout: 30_000});
  await expect(page.locator('#tier-add-each')).not.toBeChecked();
  await page.click('#tier-run');
  const kid = (n: string) => card(page, path.join(runs, n));
  await expect(kid('run-2026-09-01')).toHaveAttribute('data-tier-location', 'hdd', {timeout: 60_000});
  await expect(kid('run-2026-09-02')).toHaveAttribute('data-tier-location', 'hdd', {timeout: 60_000});
  await expect(kid('run-today')).toHaveAttribute('data-tier-location', 'mac');
  await expect(root.locator('[data-tier-summary]')).toContainText('1 on this Mac');
  await expect(root.locator('[data-tier-summary]')).toContainText('2 on the cold drive');
  // The root itself never moves, and a subfolder has no Stop watching of its own.
  expect(fs.lstatSync(runs).isSymbolicLink()).toBe(false);
  expect(fs.lstatSync(path.join(runs, 'run-2026-09-01')).isSymbolicLink()).toBe(true);
  await root.locator('[data-tier-kids] summary').click();
  await expect(kid('run-today')).toBeVisible();
  await expect(kid('run-today').locator('[data-tier-act="unwatch"]')).toHaveCount(0);

  // The root's idle limit is edited in place: every subfolder follows, the ones
  // already on the cold drive stay there, and a subfolder has no edit of its own.
  await expect(kid('run-today').locator('[data-tier-act="edit-days"]')).toHaveCount(0);
  await root.locator('[data-tier-act="edit-days"]').last().click();
  const days = page.locator('#modal-prompt-input');
  await expect(days).toHaveValue('14');
  await days.fill('1');
  await days.press('Enter');
  await expect(root.locator('.reclaim-safe-text').nth(1)).toContainText('after 1 idle day', {timeout: 15_000});
  await expect(kid('run-today')).toContainText('Moves out after 1 idle day');
  await expect(kid('run-2026-09-01')).toHaveAttribute('data-tier-location', 'hdd');
  await expect(kid('run-today')).toHaveAttribute('data-tier-location', 'mac');

  // Tomorrow's run appears and is picked up, on the Mac.
  makeTree(path.join(runs, 'run-tomorrow'));
  await page.click('#tier-run');
  await expect(root.locator('[data-tier-summary]')).toContainText('4 subfolders', {timeout: 30_000});
  await expect(kid('run-tomorrow')).toHaveAttribute('data-tier-location', 'mac');

  // Stop watching the root: every file stays where it is.
  await root.locator('[data-tier-act="unwatch"]').last().click();
  await page.locator('#modal-btns button.primary').click();
  await expect(root).toHaveCount(0);
  await expect(kid('run-today')).toHaveCount(0);
  expect(fs.lstatSync(path.join(runs, 'run-2026-09-01')).isSymbolicLink()).toBe(true);
  expect(fs.readFileSync(path.join(runs, 'run-2026-09-01/runs/notes.txt'), 'utf8')).toBe('notes');
});

test('a place covers a new repo by itself, from the Disk tab', async ({page}) => {
  test.setTimeout(150_000); // two real moves or refusals, each allowed 60 s
  const dev = path.join(base, 'dev');
  makeTree(path.join(dev, 'repo-a/.worktrees/old'), 30);
  await openDisk(page);
  // A test server shares the real home, so it must start with no places of its own.
  await expect(page.locator('[data-tier-place]')).toHaveCount(0);
  await expect(page.locator('#tier-coverage')).toContainText('used on this Mac');

  await page.fill('#tier-place-new', '~/*');
  await page.click('#tier-place-add');
  await expect(page.locator('#toast')).toContainText('too wide');
  const pattern = path.join(dev, '*/.worktrees');
  await page.fill('#tier-place-new', pattern);
  await page.click('#tier-place-add');
  const place = page.locator(`[data-tier-place="${pattern}"]`);
  await expect(place).toBeVisible();
  await expect(page.locator('#tier-place-new')).toHaveValue('');
  // No click and no reload from here: saving the place starts the check, and the page follows it.
  const kid = (p: string) => card(page, path.join(dev, p));
  await expect(kid('repo-a/.worktrees/old')).toHaveAttribute('data-tier-location', 'hdd', {timeout: 60_000});
  expect(fs.readFileSync(path.join(dev, 'repo-a/.worktrees/old/runs/notes.txt'), 'utf8')).toBe('notes');

  // Another repo appears. A folder with a link that would break stays, and says why.
  makeTree(path.join(dev, 'repo-b/.worktrees/linked'));
  fs.symlinkSync('../../node_modules', path.join(dev, 'repo-b/.worktrees/linked/node_modules'));
  ageTree(path.join(dev, 'repo-b/.worktrees/linked/runs'), 30);
  await page.click('#tier-run');
  await expect(place).toContainText('2 found', {timeout: 30_000});
  const b = page.locator(`.tier-root[data-tier-path="${path.join(dev, 'repo-b/.worktrees')}"]`);
  await expect(b).toContainText('Found by the place');
  await b.locator('[data-tier-kids] summary').click();
  await kid('repo-b/.worktrees/linked').locator('[data-tier-act="to-hdd"]').click();
  await expect(kid('repo-b/.worktrees/linked').locator('[data-tier-note="refused"]')).toContainText('relative link', {timeout: 60_000});

  // The panel fits the page, on a phone too.
  expect(await page.locator('#tier-places').evaluate(e => e.scrollWidth <= e.clientWidth + 1)).toBe(true);

  await place.locator('[data-tier-act="place-remove"]').click();
  await expect(place).toHaveCount(0);
  await page.click('#tier-run');
  await expect(b).toHaveCount(0, {timeout: 30_000});
  expect(fs.lstatSync(path.join(dev, 'repo-a/.worktrees/old')).isSymbolicLink()).toBe(true);
});

test('old conversations move one by one, and still read and grow through their path', async ({page}) => {
  test.setTimeout(150_000);
  const proj = path.join(base, 'history/projects/-p');
  fs.mkdirSync(proj, {recursive: true});
  const line = JSON.stringify({type: 'user', message: {content: 'x'.repeat(1000)}}) + '\n';
  const body = line.repeat(1500);
  const old = path.join(proj, 'old.jsonl'), fresh = path.join(proj, 'fresh.jsonl');
  fs.writeFileSync(old, body);
  fs.writeFileSync(fresh, body);
  const t = Date.now() / 1000 - 30 * DAY;
  fs.utimesSync(old, t, t);
  const pattern = path.dirname(proj);
  await openDisk(page);
  await page.fill('#tier-place-new', pattern);
  await page.check('#tier-place-files');
  await page.click('#tier-place-add');
  const place = page.locator(`[data-tier-place="${pattern}"]`);
  await expect(place).toContainText('file by file');
  await expect(page.locator('#tier-place-files')).not.toBeChecked();
  await expect(async () => {
    if (!fs.lstatSync(old).isSymbolicLink()) await page.locator('#tier-run').click({timeout: 1000});
    expect(fs.lstatSync(old).isSymbolicLink()).toBe(true);
  }).toPass({timeout: 60_000, intervals: [2000]});
  await expect(place).toContainText('1.5 MB on the cold drive, 1.5 MB on this Mac', {timeout: 30_000});
  expect(fs.lstatSync(fresh).isSymbolicLink()).toBe(false);
  expect(fs.readFileSync(old, 'utf8')).toBe(body);
  expect(fs.readlinkSync(old).startsWith(cold + '-files/')).toBe(true);
  fs.appendFileSync(old, line);
  expect(fs.readFileSync(old, 'utf8')).toBe(body + line);
  expect(await page.locator('#tier-places').evaluate(e => e.scrollWidth <= e.clientWidth + 1)).toBe(true);

  // Changing its days from the page keeps it a place for files.
  // A redraw while it is typed, as during a check, keeps it and the unsaved policy.
  const days = place.locator('input[type=number]');
  await page.fill('#tier-low', '14');
  await days.fill('20');
  await page.evaluate(() => (window as any)._tierPoll());
  await expect(days).toHaveValue('20');
  await days.blur();
  const places = () => page.evaluate(async () => (await (await fetch('/api/tiering')).json()).places);
  await expect.poll(places, {timeout: 15_000}).toMatchObject([{pattern, idle_days: 20, files: true}]);
  await expect(days).toHaveValue('20');
  await expect(page.locator('#tier-low')).toHaveValue('14');
  await place.locator('[data-tier-act="place-remove"]').click();
  await expect(place).toHaveCount(0);
});

test('refusals are specific and never read as success', async ({page}) => {
  await openDisk(page);
  const msg = page.locator('#tier-add-msg');

  await page.fill('#tier-add-path', path.join(base, 'does-not-exist'));
  await page.click('#tier-add-btn');
  await expect(msg).toContainText('does not exist');
  await page.fill('#tier-add-path', 'relative/folder');
  await page.click('#tier-add-btn');
  await expect(msg).toContainText('absolute path');

  // In use: a file is held open inside the folder.
  const busy = path.join(base, 'busy');
  makeTree(busy);
  const fd = fs.openSync(path.join(busy, 'README.md'), 'r');
  try {
    await watch(page, busy);
    await page.fill('#tier-add-path', busy);
    await page.click('#tier-add-btn');
    await expect(msg).toContainText('already watched');
    await page.fill('#tier-add-path', path.dirname(busy) + '/busy/runs');
    await page.click('#tier-add-btn');
    await expect(msg).toContainText('overlaps');
    await card(page, busy).locator('[data-tier-act="to-hdd"]').click();
    await expect(card(page, busy).locator('[data-tier-note="refused"]')).toContainText('open inside', {timeout: 60_000});
    await expect(card(page, busy)).toHaveAttribute('data-tier-location', 'mac');
    expect(fs.lstatSync(busy).isSymbolicLink()).toBe(false);
  } finally {
    fs.closeSync(fd);
  }

  // Inside a git repo: tracked files, and an untracked folder git does not ignore.
  const repo = path.join(base, 'repo');
  fs.mkdirSync(path.join(repo, 'tracked'), {recursive: true});
  fs.writeFileSync(path.join(repo, 'tracked/a.txt'), 'a');
  const git = (...a: string[]) => execFileSync('git', ['-C', repo, ...a], {stdio: 'ignore'});
  git('init', '-q');
  git('add', 'tracked/a.txt');
  git('-c', 'user.email=e2e@amux', '-c', 'user.name=e2e', 'commit', '-qm', 'fixture');
  makeTree(path.join(repo, 'loose'));
  for (const [dir, says] of [[path.join(repo, 'tracked'), 'tracked'], [path.join(repo, 'loose'), 'git status']] as const) {
    await watch(page, dir);
    await card(page, dir).locator('[data-tier-act="to-hdd"]').click();
    await expect(card(page, dir).locator('[data-tier-note="refused"]')).toContainText(says, {timeout: 60_000});
    await expect(card(page, dir)).toHaveAttribute('data-tier-location', 'mac');
  }

  // A drive that is not connected is refused when it is chosen.
  await chooseColdRoot(page, '/Volumes/amux-e2e-no-such-drive/tier');
  await expect(page.locator('#toast, .toast').first()).toContainText('not on a connected drive');
  await expect(page.locator('#tier-drive-text')).toContainText(cold);
});

test('the tiering policy is set from the Disk tab, validated, and kept', async ({page}) => {
  await openDisk(page);
  await page.fill('#tier-low', '30');
  await page.fill('#tier-target', '20');
  await page.click('#tier-policy-save');
  await expect(page.locator('#toast')).toContainText('must be above the low-space level');
  await page.fill('#tier-recall', '2');
  await page.fill('#tier-low', '12');
  await page.fill('#tier-target', '30');
  await page.click('#tier-policy-save');
  await expect(page.locator('#toast')).toContainText('Policy saved');
  await page.reload({waitUntil: 'domcontentloaded'});
  await expect(page.locator('#tier-recall')).toHaveValue('2');
  await expect(page.locator('#tier-low')).toHaveValue('12');
  await expect(page.locator('#tier-target')).toHaveValue('30');
  // Put the default back for the rest of the file.
  await page.fill('#tier-recall', '3');
  await page.fill('#tier-low', '15');
  await page.fill('#tier-target', '25');
  await page.click('#tier-policy-save');
  await expect(page.locator('#toast')).toContainText('Policy saved');
});

test('a drive that is connected and cannot be read says so where its space is shown', async ({page}) => {
  // The server's own answer with the drive's fault put in: a real blocked open() cannot be made here.
  const why = 'cannot read /Volumes/Cold: a read did not return within 10s. The drive is not answering';
  await page.route('**/api/tiering', async route => {
    const res = await route.fetch();
    const body = await res.json();
    await route.fulfill({response: res, json: {...body, cold_root: {path: '/Volumes/Cold/tier', available: true, free: 5e12, total: 18e12, cannot_read: why}}});
  });
  await openDisk(page);
  await expect(page.locator('#tier-drive-text')).toContainText('free of');
  await expect(page.locator('#tier-drive-unreadable')).toContainText('amux ' + why);
});

test('a double click queues one move', async ({page}) => {
  const src = path.join(base, 'double');
  makeTree(src);
  await openDisk(page);
  await watch(page, src);
  const accepted: number[] = [];
  page.on('response', r => { if (r.url().endsWith('/api/tiering/move')) accepted.push(r.status()); });
  await card(page, src).locator('[data-tier-act="to-hdd"]').dblclick();
  await expect(card(page, src)).toHaveAttribute('data-tier-location', 'hdd', {timeout: 60_000});
  expect(accepted.filter(s => s === 202)).toHaveLength(1);
  expect(fs.lstatSync(src).isSymbolicLink()).toBe(true);
});

test('the panel fits a phone: no sideways scroll, real touch targets', async ({page}) => {
  test.skip((page.viewportSize()?.width || 1280) > 600, 'phone layout check');
  await openDisk(page);
  await page.locator('#tier-panel').scrollIntoViewIfNeeded();
  const fit = await page.locator('#tier-panel').evaluate(el => ({sw: el.scrollWidth, cw: el.clientWidth}));
  expect(fit.sw).toBeLessThanOrEqual(fit.cw + 1);
  for (const b of await page.locator('#tier-panel button').all()) {
    const box = await b.boundingBox();
    if (box) expect(box.height).toBeGreaterThanOrEqual(43);
  }
  await page.screenshot({path: test.info().outputPath('tier-phone.png'), fullPage: false});
});
