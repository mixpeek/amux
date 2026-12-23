// Owner, 2026-10-29: "make it so i can tag workers in md files and i can link
// the worker it should only be clickable when in preview mode (not in edit
// mode)". In a markdown file's Preview a worker's @name is a link that opens
// it; an email, an unknown @word and code stay text. Edit and Raw show the text
// as typed, and in Edit typing @ offers the workers, as every input does.
import { test, expect, Page, allowUnusedRoute } from './fixtures';
import { mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const W = 'md-tag-w';
const DIR = mkdtempSync(join(tmpdir(), 'amux-e2e-mdw-'));
const FILE = join(DIR, 'plan.md');
writeFileSync(FILE, '# Plan\n\nAsk @' + W + ' about the launch.\n\nMail owner@example.com, not @nobody-here.\n\nIn code: `@' + W + '` stays.\n');

const TASK = 'S3 EventBridge notifications';
const TODO = join(DIR, 'To-Do.md');
writeFileSync(TODO, '# To-Do\n\n- @' + W + ': launch the beta\n- buy milk\n');

async function boot(page: Page) {
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: [{ name: W, running: true, status: 'active', dir: DIR,
    desc: 'The md tag test worker', task_name: TASK, task_source: 'board' }] }));
  await page.route(/\/api\/sessions\/md-tag-w\/peek\?/, r => r.fulfill({ json: { name: W, live: 'ready', history: '' } }));
  await page.route(/\/api\/sessions\/md-tag-w\/subagents$/, r => r.fulfill({ json: { session: W, subagents: [] } }));
  // Only the test that opens the worker reads these.
  allowUnusedRoute(page, /\/api\/sessions\/md-tag-w\/peek\?/);
  allowUnusedRoute(page, /\/api\/sessions\/md-tag-w\/subagents$/);
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(w => typeof (window as any).openFilePreview === 'function'
    && (globalThis as any).eval('sessions').some((s: any) => s.name === w), W);
  await page.evaluate(p => (window as any).openFilePreview(p), FILE);
  await expect(page.locator('#file-body')).toContainText('Ask');
}

test('a worker tagged in a markdown file is a link in Preview, and opens the worker', async ({ page }) => {
  await boot(page);
  const links = page.locator('#file-body .md-worker-link');
  await expect(links).toHaveCount(1);
  await expect(links.first()).toHaveText('@' + W);
  // Not links: an email, an @word that is no worker, a tag inside code.
  await expect(page.locator('#file-body')).toContainText('owner@example.com');
  await expect(page.locator('#file-body')).toContainText('@nobody-here');
  await expect(page.locator('#file-body code')).toHaveText('@' + W);
  // A plain click opens the task card (next test); ⌘/Ctrl-click opens the worker.
  await links.first().click({ modifiers: ['ControlOrMeta'] });
  await expect(page.locator('#peek-overlay')).toHaveAttribute('data-session', W);
  // The worker shows: the file closed rather than covering it (owner,
  // 2026-10-29: "when i @ a worker and click it it should open that worker").
  await expect(page.locator('#file-overlay')).not.toHaveClass(/active/);
  await expect(page.locator('#peek-overlay')).toBeVisible();
  // And Back returns to the file.
  await expect.poll(() => page.evaluate(() => (globalThis as any).eval('_nav.list[_nav.pos] && _nav.list[_nav.pos].k'))).toBe('peek');
  await page.evaluate(() => (window as any).navBack());
  await expect(page.locator('#file-overlay')).toHaveClass(/active/);
  await expect(page.locator('#file-body')).toContainText('Ask');
});

test('Edit and Raw show the tag as text, and Edit offers workers after @', async ({ page }) => {
  await boot(page);
  // Raw is the editor's source pane: the text as typed, no preview showing.
  await page.evaluate(() => (window as any).setFileViewMode('raw'));
  await expect(page.locator('#mdx .mdx-view')).toBeHidden();
  await expect(page.locator('#file-edit-ta')).toHaveValue(new RegExp('Ask @' + W));
  await page.evaluate(() => (window as any).setFileViewMode('edit'));
  const ta = page.locator('#file-edit-ta');
  await expect(ta).toBeVisible();
  await expect(page.locator('#file-edit-wrap a.md-worker-link')).toHaveCount(0);
  await expect(ta).toHaveValue(new RegExp('Ask @' + W));
  // Type a new tag at the end: the worker list opens and Enter takes it.
  await ta.evaluate((el: HTMLTextAreaElement) => { el.focus(); el.setSelectionRange(el.value.length, el.value.length); });
  await page.keyboard.type('\nThen @md-t');
  const list = page.locator('#file-edit-wrap .ac-list.open');
  await expect(list).toBeVisible();
  await expect(list).toContainText(W);
  await page.keyboard.press('Enter');
  await expect(ta).toHaveValue(new RegExp('Then @' + W + ' $'));
  // Back in Preview the new tag is a link too. Preview draws what is typed. This once
  // also set the page's copy of the saved file to the typed text, which told the file's
  // live room, when it answered late, that nothing was typed: it put the file's text back.
  await page.evaluate(() => (window as any).setFileViewMode('preview'));
  await expect(page.locator('#file-body .md-worker-link')).toHaveCount(2);
});

// Owner, 2026-10-29 (MSG-100765): "this should autocomplete dropdown the
// worker". Typed partway down the editor, the list opened under the whole
// box, behind the status bar. It opens at the caret, on top, and Enter takes it.
test('the worker list opens at the caret in the editor, on top, and Enter takes it', async ({ page }) => {
  await boot(page);
  await page.evaluate(() => (window as any).setFileViewMode('edit'));
  const ta = page.locator('#file-edit-ta');
  await ta.evaluate((el: HTMLTextAreaElement) => { el.focus(); el.setSelectionRange(8, 8); });
  await page.keyboard.type(' contract, comments @md-t');
  const list = page.locator('#file-edit-wrap .ac-list.open');
  await expect(list).toBeVisible();
  const r = await page.evaluate(() => {
    const l = document.querySelector('#file-edit-wrap .ac-list.open') as HTMLElement;
    const b = l.getBoundingClientRect(), t = document.getElementById('file-edit-ta')!.getBoundingClientRect();
    const hit = document.elementFromPoint(b.left + 10, b.top + 10);
    return { onTop: !!hit && l.contains(hit), inside: b.top >= t.top && b.bottom <= t.bottom + 1, nearTop: b.top - t.top < 120 };
  });
  expect(r.onTop, 'nothing covers the list').toBe(true);
  expect(r.inside, 'inside the editor').toBe(true);
  expect(r.nearTop, 'by the caret (line 3), not at the bottom').toBe(true);
  await page.screenshot({ path: test.info().outputPath('md-at-caret.png') });
  await page.keyboard.press('Enter');
  await expect(ta).toHaveValue(new RegExp('comments @' + W + ' '));
});

// Owner, 2026-10-29: "when i refresh an open md file it goes to the worker
// view". A file opened over a worker takes the address, so a reload reopens
// the file; closing it gives the worker's address back.
test('a file opened over a worker reopens on reload, and closing it gives the worker back its address', async ({ page }) => {
  await boot(page);
  await page.evaluate(() => (window as any).closeFilePreview());
  await page.evaluate(w => (window as any).openPeek(w), W);
  await expect.poll(() => page.evaluate(() => location.hash)).toContain('peek=');
  await page.evaluate(p => (window as any).openFilePreview(p), FILE);
  await expect.poll(() => page.evaluate(() => location.hash)).toContain('#path=');
  await page.reload();
  await expect(page.locator('#file-overlay')).toHaveClass(/active/, { timeout: 15000 });
  await expect(page.locator('#file-body')).toContainText('Ask');
  // Closing a file opened over a worker puts the worker's address back.
  await page.evaluate(() => (window as any).closeFilePreview());
  await page.evaluate(w => (window as any).openPeek(w), W);
  await expect.poll(() => page.evaluate(() => location.hash)).toContain('peek=');
  await page.evaluate(p => (window as any).openFilePreview(p), FILE);
  await page.evaluate(() => (window as any).closeFilePreview());
  await expect.poll(() => page.evaluate(() => location.hash)).toContain('peek=');
});

// Owner, 2026-11-09: "Make it so when I hover a tagged worker it shows a
// preview of the card of that worker like in the worker list page. I want to
// see the task, status, etc." Hover is a mouse thing: a phone taps the link.
test('hovering a tagged worker shows its worker-list card', async ({ page }) => {
  await boot(page);
  test.skip(!(await page.evaluate(() => matchMedia('(hover: hover)').matches)), 'no hover on a touch screen');
  const link = page.locator('#file-body .md-worker-link').first();
  await link.hover();
  const pop = page.locator('#worker-hovercard');
  await expect(pop).toBeVisible();
  // The worker list's own card: its name, its task and its status.
  const card = pop.locator('.card');
  await expect(card).toHaveAttribute('data-session', W);
  await expect(card).toContainText(W);
  await expect(card).toContainText(TASK);
  expect(await card.getAttribute('data-worker-status')).toBeTruthy();
  if (process.env.HOVER_SHOT) await page.screenshot({ path: process.env.HOVER_SHOT });
  // A copy that nothing in the page can find or click.
  expect(await pop.locator('[id]').count()).toBe(0);
  expect(await pop.evaluate(el => (el as any).inert)).toBe(true);
  // Beside the mention and inside the window.
  const lb = (await link.boundingBox())!, pb = (await pop.boundingBox())!, vp = page.viewportSize()!;
  expect(pb.y >= lb.y + lb.height - 1 || pb.y + pb.height <= lb.y + 1).toBe(true);
  expect(pb.x).toBeGreaterThanOrEqual(0);
  expect(pb.x + pb.width).toBeLessThanOrEqual(vp.width + 1);
  // The mouse leaves: it goes away.
  await page.mouse.move(2, vp.height - 2);
  await expect(pop).toBeHidden();
  // ⌘/Ctrl-click still opens the worker, with no card left over.
  await link.click({ modifiers: ['ControlOrMeta'] });
  await expect(page.locator('#peek-overlay')).toHaveAttribute('data-session', W);
  await expect(pop).toBeHidden();
});

// Owner, 2026-11-22: "a simple way to check the status of a task from within
// md". Each @worker carries a dot in its status colour; a click opens a card
// with its status, what it is on, its latest reply, and an ask pre-filled with
// the line's task, whose reply shows in the card.
test('a task line\'s @worker shows its status, and its card asks about the task and shows the reply', async ({ page }) => {
  const sent: any[] = [];
  let reply = 'Earlier: the plan is drafted.';
  await page.route(/\/api\/sessions\/md-tag-w\/last-message$/, r => r.fulfill({ json: { name: W, text: reply, empty: false } }));
  await page.route(/\/api\/sessions\/md-tag-w\/send$/, async r => {
    sent.push(JSON.parse(r.request().postData() || '{}'));
    // The first ask is answered at once; the second only after the test says so.
    if (sent.length === 1) reply = '**Beta** ships Friday.';
    await r.fulfill({ json: { ok: true, message: 'sent' } });
  });
  await boot(page);
  await page.evaluate(p => (window as any).openFilePreview(p), TODO);
  const link = page.locator('#file-body li .md-worker-link');
  await expect(link).toHaveCount(1);
  await expect(link.locator('.md-worker-dot')).toHaveAttribute('data-status', 'working');

  await link.click();
  const card = page.locator('#md-task-card');
  await expect(card).toBeVisible();
  await expect(page.locator('#file-overlay')).toHaveClass(/active/);   // the file stays open
  await expect(card.locator('.mtc-name')).toHaveText('@' + W);
  await expect(card.locator('.mtc-status')).toHaveText('Working');
  await expect(card.locator('.mtc-doing')).toHaveText(TASK);
  await expect(card.locator('.mtc-reply')).toContainText('the plan is drafted');
  await expect(card.locator('.mtc-ask')).toHaveValue('Where are you on: launch the beta?');
  await page.screenshot({ path: test.info().outputPath('md-task-card.png') });

  await card.locator('.mtc-send').click();
  await expect(card.locator('.mtc-note')).toContainText('Sent');
  expect(sent).toEqual([{ text: 'Where are you on: launch the beta?' }]);
  // The reply arrives in the card as markdown, read from the worker's latest message.
  await expect(card.locator('.mtc-reply strong')).toHaveText('Beta', { timeout: 15000 });
  await expect(card.locator('.mtc-reply-label')).toHaveText('Reply');

  // A second ask from the same card waits for a newer reply, rather than
  // showing the first one again as its answer.
  await card.locator('.mtc-ask').fill('And the docs?');
  await card.locator('.mtc-send').click();
  await expect(card.locator('.mtc-note')).toContainText('Sent');
  await page.waitForTimeout(6500);   // past one 5 s read of the latest reply
  await expect(card.locator('.mtc-note')).toContainText('Sent');
  await expect(card.locator('.mtc-reply strong')).toHaveText('Beta');
  reply = 'Docs are *done*.';
  await expect(card.locator('.mtc-reply em')).toHaveText('done', { timeout: 15000 });
  expect(sent.map(x => x.text)).toEqual(['Where are you on: launch the beta?', 'And the docs?']);

  // The dot and the card follow the worker's status.
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: [{ name: W, running: true, status: 'idle', dir: DIR,
    desc: 'The md tag test worker', task_name: TASK, task_source: 'board' }] }));
  await page.evaluate(() => (globalThis as any).eval('fetchSessions')());
  await expect(link.locator('.md-worker-dot')).toHaveAttribute('data-status', 'idle');
  await expect(card.locator('.mtc-status')).toHaveText('Idle');

  // Terminal opens the worker on that view, the file closing as a plain click used to.
  await card.locator('.mtc-term').click();
  await expect(card).toBeHidden();
  await expect(page.locator('#peek-overlay')).toHaveAttribute('data-session', W);
  await expect(page.locator('#peek-overlay')).toHaveAttribute('data-peek-tab', 'terminal');
  await expect(page.locator('#file-overlay')).not.toHaveClass(/active/);
});

// Owner, 2026-11-23: a card opened before mxp-decomp's newest reply kept
// showing the one before it, with nothing to say it was 40 minutes old.
test('an open task card picks up a reply the worker writes later, and says when each was written', async ({ page }) => {
  const old = new Date(Date.now() - 40 * 60000).toISOString();
  let msg = { name: W, text: 'The only flag this run was DROUGHT.', at: old, empty: false };
  let reads = 0;
  await page.route(/\/api\/sessions\/md-tag-w\/last-message$/, r => { reads++; return r.fulfill({ json: msg }); });
  await boot(page);
  await page.evaluate(p => (window as any).openFilePreview(p), TODO);
  await page.locator('#file-body li .md-worker-link').click();
  const card = page.locator('#md-task-card');
  await expect(card.locator('.mtc-reply')).toContainText('only flag this run was DROUGHT');
  await expect(card.locator('.mtc-reply-label')).toHaveText(/^Latest reply · .+, 40m ago$/);
  // The worker replies again while the card stays open; nobody asks.
  msg = { name: W, text: 'This run had **five** flags.', at: new Date().toISOString(), empty: false };
  await expect(card.locator('.mtc-reply strong')).toHaveText('five', { timeout: 15000 });
  await expect(card.locator('.mtc-reply-label')).toHaveText(/^Latest reply · .+, just now$/);
  // Closing the card stops its reads.
  await card.locator('.mtc-close').click();
  const after = reads;
  await page.waitForTimeout(11000);
  expect(reads).toBe(after);
});

test('on a phone the task card is a bottom sheet with one row of controls', async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 740 });
  await page.route(/\/api\/sessions\/md-tag-w\/last-message$/, r => r.fulfill({ json: { name: W, text: 'Working on it.', empty: false } }));
  await boot(page);
  await page.evaluate(p => (window as any).openFilePreview(p), TODO);
  await page.locator('#file-body li .md-worker-link').click();
  const card = page.locator('#md-task-card');
  await expect(card.locator('.mtc-reply')).toContainText('Working on it.');
  const g = await card.evaluate(el => {
    const r = el.getBoundingClientRect();
    const row = el.querySelector('.mtc-row')!.getBoundingClientRect();
    const btns = [...el.querySelectorAll('.mtc-row .btn')].map(b => b.getBoundingClientRect());
    return { left: r.left, right: r.right, bottom: r.bottom, vw: innerWidth, vh: innerHeight, rowH: row.height,
      oneRow: btns.every(b => b.top >= row.top - 1 && b.bottom <= row.bottom + 1), tall: btns.every(b => b.height >= 44) };
  });
  expect(g.left).toBe(0);
  expect(g.right).toBe(g.vw);
  expect(Math.abs(g.bottom - g.vh)).toBeLessThanOrEqual(1);
  expect(g.oneRow, 'Ask, Chat and Terminal share one row').toBe(true);
  expect(g.tall, '44px touch targets').toBe(true);
  await page.screenshot({ path: test.info().outputPath('md-task-card-phone.png') });
});
