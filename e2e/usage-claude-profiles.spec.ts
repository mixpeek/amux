// One Claude row per profile (owner, 2026-12-18: a Teams login under
// ~/Repos/watrfall and a personal one everywhere else "all come from the same
// provider but should be distinguishable by profile"). The server returns a
// row per CLAUDE_CONFIG_DIR (api/usage_profiles.rs); each row names its login,
// shows its own numbers and says how many workers run on it. The team row
// offers no dashboard sign-in, because that profile signs in from its folder.
import { test, expect } from './fixtures';

const report = { cache_age_s: 0, cache_ttl_s: 60, claude_profile_count: 2, providers: [
  { id: 'claude', label: 'Claude · default', available: true, metered: true, account: 'me@personal.example',
    profile: 'default', config_dir: '/Users/x/.claude', workers: 33,
    windows: [{ label: '5-hour session', remaining_percent: 66, used_percent: 34 }] },
  { id: 'claude:440743c1', provider: 'claude', label: 'Claude · team', available: true, metered: true,
    account: 'me@team.example', profile: 'team', organization: 'Team Org', config_dir: '/Users/x/.claude-team', workers: 17,
    windows: [{ label: '5-hour session', remaining_percent: 9, used_percent: 91 }] },
] };

test('each Claude profile has its own usage row naming its login and workers', async ({ page }, info) => {
  await page.route(/\/api\/usage$/, r => r.fulfill({ json: report }));
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.setItem('amux_settings_tab', 'account'); });
  await page.goto('/');
  await page.locator('#settings-btn').click();

  const own = page.locator('.usage-provider[data-provider="claude"]');
  const team = page.locator('.usage-provider[data-provider="claude:440743c1"]');
  await expect(own).toHaveCount(1);
  await expect(team).toHaveCount(1);
  await expect(own.locator('.usage-provider-name')).toHaveText('Claude · default');
  await expect(team.locator('.usage-provider-name')).toHaveText('Claude · team');
  await expect(own.locator('.usage-provider-account')).toHaveText('me@personal.example');
  await expect(team.locator('.usage-provider-account')).toHaveText('me@team.example');
  await expect(own.locator('.usage-provider-status')).toHaveText('66% left');
  await expect(team.locator('.usage-provider-status')).toHaveText('9% left');

  // The team row is nearest its limit, so it opens by itself.
  await expect(team).toHaveAttribute('open', '');
  await expect(team.locator('.usage-provider-meta')).toContainText('17 workers on this profile');
  await expect(team.locator('.usage-provider-meta')).toContainText('Team Org');
  await expect(team).toContainText('Signed in from /Users/x/.claude-team');
  await expect(team.locator('.usage-connect')).toHaveCount(0);
  await expect(team).not.toContainText('No dashboard sign-in');

  // The server's own row keeps its sign-in button and says how many workers use it.
  await own.locator('summary').click();
  await expect(own.locator('.usage-connect')).toHaveCount(1);
  await expect(own.locator('.usage-provider-meta')).toContainText('33 workers on this profile');

  // Both rows fit the screen: nothing runs off the side on a phone.
  const width = page.viewportSize()!.width;
  for (const row of [own, team]) {
    const box = await row.boundingBox();
    expect(box!.x + box!.width, 'row fits the viewport').toBeLessThanOrEqual(width + 1);
  }
  await page.screenshot({ path: info.outputPath(`claude-profiles-${info.project.name}.png`) });
});
