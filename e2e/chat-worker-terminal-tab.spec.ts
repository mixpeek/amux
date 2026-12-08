// A chat worker has a Terminal tab (Ethan, 2026-12-07: "I noticed intent based
// workers have no terminal tab, fix that."). Its first tab stays its Chat; a
// second tab, Terminal, opens the worker's CLI on its own conversation
// (POST /chat/terminal) and draws the pane through the ordinary terminal
// pipeline (/peek?view=terminal). A coding worker's tab row is unchanged: its
// first tab is already its terminal, so it gets no second one.
//
// The server is stubbed here: opening a real terminal spawns tmux, which the
// e2e servers (throwaway homes) refuse by design. The server side, with a
// real tmux pane, is crates/amux-server/tests/chat_terminal_tab.rs.
import { test, expect, Page, allowUnusedRoute } from './fixtures';

const CHAT = 'zz-intent-chat';
const CODER = 'zz-coder';
const CONV = 'aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee';

async function boot(page: Page) {
  const peeks: string[] = [];
  let opened = 0;
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: [
    { name: CHAT, dir: '/tmp/zz-chat', running: true, status: 'idle', flags: '', steering: [],
      worker_type: 'chat', renderer: 'chat', provider: 'claude' },
    { name: CODER, dir: '/tmp/zz-coder', running: true, status: 'idle', flags: '', steering: [] }] }));
  await page.route(new RegExp('/api/sessions/' + CHAT + '/chat(?:\\?.*)?$'), r => r.fulfill({ json: {
    name: CHAT, worker_type: 'chat', renderer: 'chat', running: true, busy: false, queued: 0, streaming: null,
    cursor: 'e1:0', conversation_id: CONV, terminal_open: opened > 0, has_more: false, measured: true, n_considered: 1,
    messages: [{ role: 'user', text: 'plan the week', turn_id: 't1', ts: Date.now() / 1000 - 60 },
      { role: 'assistant', text: 'CHAT-REPLY-MARKER: here is the plan', turn_id: 't1', ts: Date.now() / 1000 - 50 }] } }));
  await page.route(new RegExp('/api/sessions/' + CHAT + '/chat/terminal$'), r => {
    opened++;
    return r.fulfill({ json: { ok: true, started: opened === 1, open: true, conversation_id: CONV, mode: 'resume' } });
  });
  await page.route(new RegExp('/api/sessions/' + CHAT + '/peek\\?'), r => {
    peeks.push(r.request().url());
    const view = r.request().url().includes('view=terminal');
    return r.fulfill({ json: view
      ? { name: CHAT, output: '\u001b[1mClaude Code\u001b[0m resumed ' + CONV + '\nTERMINAL-PANE-MARKER > _', history: '', pane_cols: 100 }
      : { name: CHAT, renderer: 'chat', output: 'user: plan the week', history: '' } });
  });
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function' && typeof (window as any).setPeekTab === 'function');
  return { peeks, opened: () => opened };
}

test('a chat worker has its Chat tab and a Terminal tab that shows its pane', async ({ page }, info) => {
  const probe = await boot(page);
  await page.evaluate((w) => (window as any).openPeek(w), CHAT);
  const chatTab = page.locator('#peek-tab-terminal');
  const termTab = page.locator('#peek-tab-cli');
  await expect(chatTab.locator('.tab-lbl')).toHaveText('Chat');
  await expect(termTab).toBeVisible();
  await expect(termTab.locator('.tab-lbl')).toHaveText('Terminal');
  await expect(page.locator('#peek-body')).toContainText('CHAT-REPLY-MARKER');

  // One tab row: the Terminal tab sits on the same row as Chat.
  const a = (await chatTab.boundingBox())!;
  const b = (await termTab.boundingBox())!;
  expect(Math.abs((a.y + a.height / 2) - (b.y + b.height / 2)), 'Terminal is on the tab row').toBeLessThan(b.height);

  await termTab.click();
  await expect(termTab).toHaveClass(/active/);
  await expect(page.locator('#peek-body')).toContainText('TERMINAL-PANE-MARKER', { timeout: 15000 });
  await expect(page.locator('#peek-body')).not.toContainText('CHAT-REPLY-MARKER');
  expect(probe.opened(), 'opening the tab asked the server to start the terminal').toBeGreaterThanOrEqual(1);
  expect(probe.peeks.some(u => u.includes('view=terminal')), 'frames come from the pane, not the chat').toBe(true);
  // The content keeps most of the screen (phone real estate).
  const body = (await page.locator('#peek-body').boundingBox())!;
  const vp = page.viewportSize()!;
  expect(body.height, 'the terminal keeps at least a third of the screen').toBeGreaterThan(vp.height / 3);
  await page.screenshot({ path: info.outputPath('chat-worker-terminal-tab.png') });

  // Back to Chat: the conversation, not the pane.
  await chatTab.click();
  await expect(page.locator('#peek-body')).toContainText('CHAT-REPLY-MARKER', { timeout: 15000 });
  await expect(page.locator('#peek-body')).not.toContainText('TERMINAL-PANE-MARKER');
});

test('a coding worker shows no second Terminal tab', async ({ page }) => {
  await boot(page);
  // The chat worker's stubs: this test never opens it, so they must stay unused.
  allowUnusedRoute(page, new RegExp('/api/sessions/' + CHAT + '/chat(?:\\?.*)?$'));
  allowUnusedRoute(page, new RegExp('/api/sessions/' + CHAT + '/chat/terminal$'));
  allowUnusedRoute(page, new RegExp('/api/sessions/' + CHAT + '/peek\\?'));
  await page.evaluate((w) => (window as any).openPeek(w), CODER);
  await expect(page.locator('#peek-tab-terminal .tab-lbl')).toHaveText('Terminal');
  await expect(page.locator('#peek-tab-cli')).toBeHidden();
});
