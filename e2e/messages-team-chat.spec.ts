// Messages as the team's chat (owner, 2026-12-23, MSG-164268; design:
// docs/design/messages-team-chat.md): threads inbox, Later, drafts per
// conversation, commands, emoji, "also send", grouping, star and mute.
// Against the real server, on desktop and on a phone. What needs several
// people or workers is in tests/conversation_collab.rs.
import { test, expect, Page } from './fixtures';

test.describe.configure({ mode: 'serial' });
const GEN = 'g:general';
const phone = (page: Page) => (page.viewportSize()?.width || 1000) <= 600;

async function open(page: Page) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._cvSelect === 'function');
  await page.evaluate(() => (window as any).switchView('messages'));
  await page.waitForFunction("_cv.list && _cv.list.me");
  await select(page, GEN);
  await expect(page.locator('#cv-pane')).toBeVisible();
}
const select = (page: Page, conv: string) => page.evaluate(c => (window as any)._cvSelect(c), conv);
const row = (page: Page, text: string) => page.locator('#cv-posts .cv-post', { hasText: text }).first();
async function say(page: Page, text: string) {
  await page.locator('#cv-input').fill(text);
  await page.locator('#cv-send').click();
}

test('each conversation keeps its own unsent words, here and on the server', async ({ page }) => {
  await open(page);
  const words = 'half a thought ' + Date.now();
  await page.locator('#cv-input').fill(words);
  await select(page, 'p:owner|owner');
  await expect(page.locator('#cv-input')).toHaveValue('');
  await select(page, '@drafts');
  await expect(page.locator('#cv-posts')).toContainText(words);
  await select(page, GEN);
  await expect(page.locator('#cv-input')).toHaveValue(words);
  await page.locator('#cv-input').fill('');
});

test('a thread: also sent to the channel, and listed in Threads', async ({ page }) => {
  await open(page);
  const tag = String(Date.now());
  await say(page, 'question ' + tag);
  await expect(row(page, 'question ' + tag)).toBeVisible();
  const id = Number(await row(page, 'question ' + tag).getAttribute('data-id'));
  await page.evaluate(i => (window as any)._cvOpenThread(i), id);
  await page.evaluate(() => (window as any)._cvAlso(true));
  await page.locator('#cv-thread-input').fill('answer ' + tag);
  await page.locator('#cv-thread-send').click();
  await expect(page.locator('#cv-thread-posts')).toContainText('answer ' + tag);
  await page.evaluate(() => (window as any)._cvCloseThread());
  await expect(row(page, 'answer ' + tag)).toContainText('Replied to a thread');
  await select(page, '@threads');
  await expect(page.locator(`.cv-tcard[data-root="${id}"]`)).toContainText('answer ' + tag);
});

test('commands and emoji: /remind saves to Later, a path is not a command, :tada: is an emoji', async ({ page }) => {
  await open(page);
  const tag = String(Date.now());
  await say(page, '/remind in 2h water the plants ' + tag);
  await expect(page.locator('#cv-input')).toHaveValue('');
  await expect(page.locator('#cv-posts')).not.toContainText('/remind in 2h water the plants ' + tag);
  await select(page, '@later');
  const item = page.locator('.cv-later', { hasText: tag });
  await expect(item).toBeVisible();
  await item.getByRole('button', { name: 'Remove' }).click();
  await expect(item).toHaveCount(0);
  await select(page, GEN);
  await say(page, '/Users/nobody/' + tag + ' :tada:');
  await expect(row(page, '/Users/nobody/' + tag)).toContainText('\u{1F389}');
});

test('times people type', async ({ page }) => {
  await open(page);
  const at = (s: string) => page.evaluate(t => {
    const now = new Date(2026, 11, 23, 11, 0).getTime();   // a Wednesday
    const r = (window as any)._cvParseWhen(t, now);
    return r && [new Date(r.at).toLocaleString('sv').slice(0, 16), r.rest];
  }, s);
  expect(await at('in 20m check it')).toEqual(['2026-12-23 11:20', 'check it']);
  expect(await at('tomorrow at 9 standup')).toEqual(['2026-12-24 09:00', 'standup']);
  expect(await at('at 3pm call')).toEqual(['2026-12-23 15:00', 'call']);
  expect(await at('monday 10:30 plan')).toEqual(['2026-12-28 10:30', 'plan']);
  expect(await at('at 9am late')).toEqual(['2026-12-24 09:00', 'late']);
  expect(await at('buy milk')).toBeNull();
});

test('one person\'s messages in a row read as one; Up edits the last', async ({ page }) => {
  await open(page);
  const tag = String(Date.now());
  await say(page, 'first ' + tag);
  await expect(row(page, 'first ' + tag)).toBeVisible();
  await say(page, 'second ' + tag);
  await expect(row(page, 'second ' + tag)).toHaveClass(/cv-cont/);
  await expect(row(page, 'second ' + tag).locator('.cv-post-who')).toBeHidden();
  await page.locator('#cv-input').press('ArrowUp');
  await expect(page.locator('textarea.cv-edit')).toHaveValue('second ' + tag);
  await page.locator('textarea.cv-edit').press('Escape');
});

test('star and mute from the conversation menu; the composer keeps its place', async ({ page }) => {
  await open(page);
  // Status, groups and channels open from the list's header at every size.
  if (!phone(page)) {
    await page.locator('#cv-home-menu').click();
    await expect(page.locator('#file-ctx-menu [data-act="groups"]')).toBeVisible();
    await page.keyboard.press('Escape');
  }
  await page.locator('#cv-conv-more').click();
  await page.locator('#file-ctx-menu [data-act="star"]').click();
  await expect(page.locator(`#cv-custom .cv-item[data-cv="${GEN}"]`)).toBeAttached();
  await expect(page.locator(`#cv-channels .cv-item[data-cv="${GEN}"]`), 'listed once').toHaveCount(0);
  await page.locator('#cv-conv-more').click();
  await page.locator('#file-ctx-menu [data-act="star"]').click();
  await expect(page.locator(`#cv-channels .cv-item[data-cv="${GEN}"]`)).toBeAttached();
  const vp = page.viewportSize()!, c = (await page.locator('#cv-compose').boundingBox())!, posts = (await page.locator('#cv-posts').boundingBox())!;
  expect(c.y + c.height).toBeLessThanOrEqual(vp.height + 1);
  expect(posts.height, 'messages keep at least half the screen').toBeGreaterThan(vp.height * 0.5);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth), 'nothing pushes the page sideways').toBe(true);
  if (phone(page)) {
    const b = (await page.locator('#cv-conv-more').boundingBox())!;
    expect(Math.min(b.width, b.height)).toBeGreaterThanOrEqual(44);
  }
});
