// Settings layout (owner, 2026-10-14; regrouped 2026-11-26: "a seperate
// settings from mac/client vs server"; 2026-11-28: "we dont need the server
// text, the tabs should just be tab buttons"): This device and This Mac (in
// the app), then Account, Workers, Alerts, Connect, with no group label. Connect lists connections first, folds Connection & security, and no
// longer carries Vault/Secrets, ChatGPT or API keys (a Vault tab will). Alerts
// folds Standing approvals. The style guide lives only in Device.
// 2026-12-26 ("more consistent and intuitive, easy to read and not overwhelming"):
// this device's notification switches moved from General to Notifications, speech and
// read aloud moved from Connections to Voice, and every pane is group, card, row.
import { test, expect } from './fixtures';

test('settings tabs, folds and the style guide sit where the owner put them', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._settingsTab === 'function');
  await page.locator('#settings-btn').click();
  const menu = page.locator('#settings-menu');
  // A sidebar on a desktop, one row of tabs on a phone: every section is reachable on both.
  const phone = (page.viewportSize()?.width || 0) <= 600;
  const item = (name: string) => menu.locator(`${phone ? '.settings-tab-btn' : '.settings-sidebar-item'}[data-stab="${name}"]`);
  for (const name of ['device', 'account', 'workers', 'notifications', 'integrations', 'voice', 'domains']) await expect(item(name), name).toBeVisible();
  await expect(menu.locator('#settings-tabs')).toBeVisible({ visible: phone });
  if (phone) {
    const strip = await menu.locator('#settings-tabs').boundingBox();
    expect(strip!.height, 'no taller than one row of tabs').toBeLessThan(64);
  }
  // Everything about notifications is in the pane named Notifications, this device's first.
  await expect(page.locator('#stab-notifications .settings-section').first()).toHaveAttribute('id', 'settings-device-notifs-section');
  await expect(page.locator('#stab-device #settings-device-notifs-section')).toHaveCount(0);
  await expect(page.locator('#settings-tab-mac')).toBeHidden();

  // Account: no style guide here.
  await expect(page.locator('#style-guide-btn')).toBeHidden();

  // Connect: connections first, security folded, the moved sections gone.
  await item('integrations').click();
  const panel = page.locator('#stab-integrations');
  const first = await panel.locator('> .settings-section, > section').first().getAttribute('id');
  expect(first, 'connections are at the top of Connect').toBe('settings-connections-section');
  await expect(page.locator('#connection-security details.settings-fold')).not.toHaveAttribute('open', '');
  await expect(page.locator('#connection-owner-token')).toBeHidden();
  for (const id of ['settings-vault-section', 'settings-chatgpt-section']) {
    await expect(page.locator('#' + id), id + ' is not in Settings').toBeHidden();
  }
  await expect(page.locator('#style-guide-btn')).toBeHidden();
  await item('voice').click();
  // The transcription status line is the size of the help text around it
  // (owner, 2026-12-24); before, it drew larger than the paragraph above it.
  const fs = (sel: string) => page.locator(sel).first().evaluate((el) => getComputedStyle(el).fontSize);
  expect(await fs('#transcription-status')).toBe(await fs('#settings-transcription-section > .connection-help'));

  // Device: the style guide is here.
  await item('device').click();
  await expect(page.locator('#style-guide-btn')).toBeVisible();

  // Workers: every other server setting is one button away.
  await item('workers').click();
  await page.locator('#settings-server-env-btn').click();
  await expect(page.locator('#scope-edit-backdrop')).toHaveClass(/open/);
  await expect(page.locator('#scope-edit-title')).toHaveText('Global · env');
  await page.evaluate(() => (window as any)._scopeEditClose());

  // Alerts: standing approvals folded.
  await item('notifications').click();
  await expect(page.locator('#standing-approvals-section details.settings-fold')).not.toHaveAttribute('open', '');
  await expect(page.locator('#standing-approvals-list')).toBeHidden();
  await page.locator('#standing-approvals-section summary').click();
  await expect(page.locator('#standing-approvals-list')).toBeVisible();

  // Sent to sign in: the security fold opens itself.
  await page.evaluate(() => (window as any)._openConnectionSecurity());
  await expect(page.locator('#connection-owner-token')).toBeVisible();
});

test('every pane is made of the same parts: a title, cards, and rows with the control on the right', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._settingsTab === 'function');
  await page.locator('#settings-btn').click();
  for (const name of ['device', 'notifications', 'workers', 'integrations', 'voice', 'account']) {
    await page.evaluate((n) => (window as any)._settingsTab(n), name);
    await page.waitForTimeout(300);
    const got = await page.locator(`#stab-${name}`).evaluate((panel) => {
      const shown = (e: Element) => e.getClientRects().length > 0;
      const rows = [...panel.querySelectorAll('.settings-row')].filter(shown);
      const cards = [...panel.querySelectorAll('.settings-card')].filter(shown);
      const wrong: string[] = [];
      for (const r of rows) {
        const id = (r.textContent || '').trim().slice(0, 40);
        if (!r.closest('.settings-card, .settings-fold')) wrong.push(id + ': outside a card');
        const text = r.querySelector('.settings-row-text')?.getBoundingClientRect();
        if (!text || text.width < 60) wrong.push(id + ': its words are squeezed to ' + Math.round(text?.width || 0));
        const sw = r.querySelector('.theme-track');
        if (sw && shown(sw) && Math.abs(r.getBoundingClientRect().right - sw.getBoundingClientRect().right) > 20) wrong.push(id + ': its switch is not at the right');
      }
      const lefts = new Set(cards.map(c => Math.round(c.getBoundingClientRect().left)));
      return { title: panel.querySelectorAll('.settings-title h2').length, cards: cards.length, edges: lefts.size, wide: Math.max(...cards.map(c => c.getBoundingClientRect().width)), wrong };
    });
    expect(got.title, name).toBe(1);
    expect(got.cards, name + ' has cards').toBeGreaterThan(0);
    expect(got.edges, name + ': cards share one left edge').toBe(1);
    expect(got.wide, name + ': a readable width').toBeLessThanOrEqual(720);
    expect(got.wrong, name).toEqual([]);
  }
});

test('a pane opens at its top, whatever the last one was scrolled to', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._settingsTab === 'function');
  await page.locator('#settings-btn').click();
  await page.evaluate(() => { (window as any)._settingsTab('device'); document.getElementById('settings-content')!.scrollTop = 400; });
  expect(await page.locator('#settings-content').evaluate(e => e.scrollTop)).toBeGreaterThan(100);
  await page.evaluate(() => (window as any)._settingsTab('workers'));
  expect(await page.locator('#settings-content').evaluate(e => e.scrollTop)).toBe(0);
});
