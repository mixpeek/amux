// Granular event triggers (owner, 2026-12-20): the schedule form's "On an
// event" preset picks any event type (with its description and 7-day count),
// filters on the type's fields (rows that write trigger_filter), sets the
// cooldown, and previews how many of the last 7 days' events would have
// matched (the subscription dry run). Checked at desktop width and at 375px,
// where the builder stays inside the form and nothing scrolls sideways.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';
import type { Page } from '@playwright/test';

async function settle(page: Page): Promise<void> {
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openSchedModal === 'function'
    && typeof (window as any).apiCall === 'function');
  await page.addLocatorHandler(page.locator('#sw-fail-bar'), async (bar) => {
    await bar.locator('button').last().click();
  });
}

for (const width of [1280, 375]) {
  test(`an event trigger with a field filter and cooldown saves and reopens (${width}px)`, async ({ page, request }, testInfo) => {
    await page.setViewportSize({ width, height: width === 375 ? 812 : 900 });
    await settle(page);
    const tok = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
    const auth = { Authorization: `Bearer ${tok}` };
    const title = `evf-${width}-${Date.now()}`;
    const mine = async () => ((await (await request.get('/api/schedules', { headers: auth })).json()) as any[])
      .filter(s => s.title === title);

    await page.evaluate("switchView('scheduler')");
    await page.evaluate('openSchedModal()');
    await expect(page.locator('#sched-overlay')).toBeVisible();
    await page.fill('#sched-title', title);
    await page.locator('label[for="sched-kind-shell"]').click();
    await page.fill('#sched-command', 'true');
    await page.locator('.sx-preset[data-preset="event"]').click();

    const picker = page.locator('#sched-trigger-on');
    await expect(picker.locator('option[value="board.card.moved"]')).toHaveCount(1);
    await expect(picker.locator('option[value="board.card.moved"]')).toContainText('in 7d');
    await picker.selectOption('board.card.moved');
    await expect(page.locator('#sched-trigger-desc')).toContainText('status');

    await page.locator('#sched-trigger-addf').click();
    const row = page.locator('#sched-trigger-filter .sx-tf-row');
    await expect(row).toHaveCount(1);
    await row.locator('.sx-tf-field').selectOption('status');
    await row.locator('.sx-tf-op').selectOption('eq');
    await row.locator('.sx-tf-val').fill('backlog');
    await page.fill('#sched-trigger-cooldown', '600');
    await expect(page.locator('#sched-trigger-match')).toContainText(/Would have matched \d+ of \d+ events in 7 days/);

    const overflow = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
    expect(overflow, 'the form fits the screen').toBeLessThanOrEqual(1);
    for (const sel of ['#sched-trigger-on', '.sx-tf-field', '.sx-tf-op', '.sx-tf-val', '.sx-tf-del', '#sched-trigger-addf', '#sched-trigger-cooldown']) {
      const box = await page.locator(sel).first().boundingBox();
      expect(box, `${sel} is laid out`).not.toBeNull();
      expect(box!.x + box!.width, `${sel} stays on screen`).toBeLessThanOrEqual(width + 1);
    }

    // A row with no value is refused in the form; nothing reaches the server.
    await row.locator('.sx-tf-val').fill('');
    await page.locator('#sched-save-btn').click();
    expect(await mine()).toHaveLength(0);
    await row.locator('.sx-tf-val').fill('backlog');

    await page.locator('#sched-save-btn').click();
    await expect(page.locator('#sched-overlay')).toBeHidden();
    const [saved] = await mine();
    try {
      expect(saved.trigger_on).toBe('board.card.moved');
      expect(saved.trigger.filter).toEqual({ field: 'status', op: 'eq', value: 'backlog' });
      expect(saved.trigger.cooldown_s).toBe(600);

      // Editing shows the stored filter and cooldown, and a second row saves as all-of.
      await page.evaluate(`openSchedModal(${JSON.stringify(saved.id)})`);
      await expect(page.locator('#sched-trigger-filter .sx-tf-row')).toHaveCount(1);
      await expect(page.locator('#sched-trigger-filter .sx-tf-val')).toHaveValue('backlog');
      await expect(page.locator('#sched-trigger-cooldown')).toHaveValue('600');
      await page.locator('#sched-trigger-addf').click();
      const second = page.locator('#sched-trigger-filter .sx-tf-row').nth(1);
      await second.locator('.sx-tf-field').selectOption('old_status');
      await second.locator('.sx-tf-op').selectOption('in');
      await second.locator('.sx-tf-val').fill('doing, todo');
      await page.locator('#sched-save-btn').click();
      await expect(page.locator('#sched-overlay')).toBeHidden();
      const [edited] = await mine();
      expect(edited.trigger.filter).toEqual({ all: [
        { field: 'status', op: 'eq', value: 'backlog' },
        { field: 'old_status', op: 'in', value: ['doing', 'todo'] },
      ] });
    } finally {
      await cleanup('delete the test schedule', () => request.delete(`/api/schedules/${saved.id}`, { headers: auth }), testInfo);
    }
  });
}
