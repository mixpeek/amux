// Settings layout (owner, 2026-10-14; regrouped 2026-11-26: "a seperate
// settings from mac/client vs server"; 2026-11-28: "we dont need the server
// text, the tabs should just be tab buttons"): This device and This Mac (in
// the app), then Account, Workers, Alerts, Connect, with no group label. Connect lists connections first, folds Connection & security, and no
// longer carries Vault/Secrets, ChatGPT or API keys (a Vault tab will). Alerts
// folds Standing approvals. The style guide lives only in Device.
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
  for (const name of ['device', 'account', 'workers', 'notifications', 'speech', 'integrations']) await expect(item(name), name).toBeVisible();
  await expect(menu.locator('#settings-tabs')).toBeVisible({ visible: phone });
  if (phone) {
    const strip = await menu.locator('#settings-tabs').boundingBox();
    expect(strip!.height, 'no taller than one row of tabs').toBeLessThan(64);
  }
  // The device's own notification switches are in Device, not in the server's Alerts.
  await expect(page.locator('#stab-device #settings-device-notifs-section')).toHaveCount(1);
  await expect(page.locator('#stab-notifications #settings-device-notifs-section')).toHaveCount(0);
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

  // Speech: every speech engine in one place (owner, 2026-12-24: "make a
  // consolidated place to switch them all (stt, dictation, converse, etc.)").
  await item('speech').click();
  for (const id of ['transcription-engine', 'speech-converse-engine', 'readaloud-voice']) await expect(page.locator('#stab-speech #' + id), id).toBeVisible();
  for (const use of ['dictate', 'recordings', 'converse']) await expect(page.locator(`#transcription-use-${use}-provider`), use).toBeVisible();
  await expect(page.locator('#transcription-live-status')).toContainText('Live words');
  await expect(page.locator('#speech-converse-engine option').first()).toBeAttached();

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
