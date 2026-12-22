// Chats in Home (the Chat tab until 2026-12-22): conversations that are not
// workers. A real server runs each turn through the chat engine with the fake
// provider (fixtures/fake-claude-stream.py, set in playwright.config.ts), so
// this watches a real streamed reply arrive in the tab, then renames the chat
// and sends it to a worker. Desktop shows the list beside the conversation; a
// phone shows them as two screens, one row of controls above each.
//
// Server side, with the not-a-worker invariant: crates/amux-server/tests/chat_threads.rs.
import { test, expect, Page } from './fixtures';
import { cleanup } from './teardown';

async function boot(page: Page) {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._chatxNew === 'function'
    && (globalThis as any).eval('typeof sessions') !== 'undefined');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  return { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
}

async function openChats(page: Page) {
  await page.evaluate(() => { const w = window as any; w.switchView('chat'); w._homeSetMode('chats'); });   // an old link's name
  await expect(page.locator('#home-view')).toBeVisible();
  await expect(page.locator('#tab-chat')).toHaveCount(0);
}

test('a chat streams a reply, renames, and goes to a worker', async ({ page, request }, info) => {
  test.setTimeout(150_000);
  const phone = (page.viewportSize()?.width || 1280) <= 760;
  const auth = await boot(page);
  const worker = `chatpush-${info.project.name}-${Date.now()}`.toLowerCase();
  const made = await request.post('/api/sessions', { headers: auth, data: { name: worker, dir: '/tmp', start: false } });
  expect(made.status(), await made.text()).toBe(201);
  let chatId = '';
  try {
    await page.evaluate(() => (window as any).fetchSessions?.());
    await openChats(page);
    await expect(page.locator('#home-list')).toContainText('No chats yet');

    // Asking with nobody named starts a chat with your model. The reply streams
    // into the same renderer a chat worker uses.
    await page.locator('#home-composer #peek-cmd-input').fill('what crates does the workspace have?');
    await page.locator('#home-composer #peek-cmd-input').press('ControlOrMeta+Enter');
    await expect(page.locator('#home-view')).toHaveClass(/thread/);
    chatId = await page.evaluate(() => (globalThis as any).eval('_chatx.open'));
    expect(chatId).toMatch(/^[0-9a-z]{26}$/);
    if (phone) await expect(page.locator('.home-side')).toBeHidden();
    const body = page.locator('#chatx-body');
    await expect(body.locator('.chat-msg.chat-user').first()).toContainText('what crates does the workspace have?');
    await expect(body).toContainText('Workspace crates', { timeout: 30_000 });
    await expect(body).toContainText('Ask about any crate for details', { timeout: 60_000 });
    await expect(body.locator('table')).toBeVisible();

    // The first message named it; the list row says so.
    await expect(page.locator('#chatx-title')).toHaveText('what crates does the workspace have?', { timeout: 10_000 });

    await page.screenshot({ path: info.outputPath(`chat-${info.project.name}.png`) });

    // The reply is done: its row stops showing busy and shows the reply's words.
    const row = page.locator(`#home-list .home-row[data-chat="${chatId}"]`);
    await expect(row.locator('.home-dot.working')).toHaveCount(0, { timeout: 15_000 });
    await expect(row.locator('.home-row-snip')).toHaveText(/^Workspace crates/);

    // A search that leaves the open chat out of the rows keeps its header working.
    if (!phone) {
      await page.locator('#home-find').fill('zebra');
      await expect(page.locator('#home-list')).toContainText('Nothing matches');
      await expect(page.locator('#chatx-title')).toHaveText('what crates does the workspace have?');
      await page.locator('#home-find').fill('');
    }

    // Rename, through the shared prompt.
    await page.locator('#chatx-title').click();
    await page.locator('#modal-prompt-input').fill('Crate tour');
    await page.locator('#modal-prompt-input').press('Enter');
    await expect(page.locator('#chatx-title')).toHaveText('Crate tour');

    // Send it to the worker: the chat records where it went.
    // On a phone it is in the chat's own menu, which leaves the title its room.
    if (await page.locator('#chatx-push-btn').isVisible()) await page.locator('#chatx-push-btn').click();
    else { await page.locator('#chatx-more-btn').click(); await page.locator('#chatx-more-menu [data-act="push"]').click(); }
    // No worker is chosen for you, and naming a new one chooses that option.
    await expect(page.locator('#chatx-push-worker')).toHaveValue('');
    await page.locator('#chatx-push-new').fill('someone-new');
    await expect(page.locator('input[name="chatx-push-kind"][value="new"]')).toBeChecked();
    await page.screenshot({ path: info.outputPath(`chat-push-${info.project.name}.png`) });
    await page.locator('#chatx-push-worker').selectOption(worker);
    await expect(page.locator('input[name="chatx-push-kind"][value="send"]')).toBeChecked();
    await page.locator('#chatx-push-note').fill('take it from here');
    await page.locator('#modal-btns .btn.primary').click();
    const rec = await expect.poll(async () => {
      const r = await request.get(`/api/chats/${chatId}`, { headers: auth });
      return ((await r.json()).pushes || []).map((p: any) => p.worker);
    }, { timeout: 20_000 }).toEqual([worker]).then(() => true, () => false);
    if (!rec) {
      const r = await request.post(`/api/chats/${chatId}/push`, { headers: auth, data: { worker } });
      throw new Error(`push not recorded; the server says ${r.status()} ${await r.text()}`);
    }
    if (!phone) await expect(page.locator('#chatx-pushes')).toContainText(worker);
    await page.locator('#chatx-more-btn').click();
    await expect(page.locator('#chatx-more-menu [data-act="worker"]')).toHaveText('Open ' + worker);
    await page.screenshot({ path: info.outputPath(`chat-menu-${info.project.name}.png`) });
    await page.locator('#chatx-title').click({ trial: true });
    await page.locator('#chatx-body').click({ position: { x: 5, y: 5 } });
    await expect(page.locator('#chatx-more-menu')).not.toHaveClass(/open/);

    // The worker got it through its normal inbox (queued for a stopped worker).
    // And the chat is nowhere in the workers list.
    const names = (await (await request.get('/api/sessions', { headers: auth })).json()).map((s: any) => s.name);
    expect(names.some((n: string) => n.includes(chatId) || n.endsWith('@thread')), names.join(',')).toBe(false);

    // Phone: back returns to the list, which shows the renamed chat.
    if (phone) {
      await page.locator('.chatx-back').click();
      await expect(page.locator('.home-side')).toBeVisible();
      await expect(page.locator('#home-list')).toContainText('Crate tour');
      await page.screenshot({ path: info.outputPath(`chat-list-${info.project.name}.png`) });
    }

    // Deleted from its row's menu, it is gone here and on the server.
    await page.locator(`.home-more[data-id="${chatId}"]`).click();
    await page.locator('#file-ctx-menu [data-act="rename"]').waitFor();
    await page.keyboard.press('Escape');

    // Search finds the chat by title.
    const listed = await request.get('/api/chats?q=crate', { headers: auth });
    expect((await listed.json()).chats.map((c: any) => c.id)).toContain(chatId);
    await page.locator(`.home-more[data-id="${chatId}"]`).click();
    await page.locator('#file-ctx-menu [data-act="delete"]').click();
    await page.locator('#modal-btns .btn').filter({ hasText: 'Delete' }).click();
    await expect(row).toHaveCount(0);
    expect((await request.get(`/api/chats/${chatId}`, { headers: auth })).status()).toBe(404);
    chatId = '';
  } finally {
    await cleanup('delete the chat', async () => {
      if (chatId) await request.delete(`/api/chats/${chatId}`, { headers: auth });
    }, info);
    await cleanup('delete the worker', () => request.delete(`/api/sessions/${encodeURIComponent(worker)}`, { headers: auth }), info);
  }
});
