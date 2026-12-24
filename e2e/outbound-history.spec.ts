// Outbound says who did what (owner, 2026-12-23: "Make sure outbound logs who
// clicked approve, which user etc." and "indications on what was edited/sent
// etc. and the worker that made the outbound should know what the changes were").
//
// REAL PATH. A worker files two X messages; the owner edits and approves one and
// approves the other as written, through the visible buttons. The feed, the
// ledger and the page are then read back. Nothing is mocked and nothing is sent:
// a browser-typed message goes out only when its worker posts it.
import { test, expect } from './fixtures';
import { cleanup } from './teardown';

test('Outbound shows who asked, edited and approved a message, from which device, and the words that changed', async ({ page, request }, testInfo) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  const token = await page.evaluate(() => (window as any)._AMUX_AUTH_TOKEN as string);
  const auth = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' };
  const run = `${`${testInfo.repeatEachIndex}-${Math.random().toString(36).slice(2, 8)}`}-r${testInfo.retry}`;
  const worker = `ob-hist-${testInfo.project.name}-${run}`;
  const ids: string[] = [];
  try {
    const file = async (to: string, text: string) => {
      const r = await request.post('/api/outbound', { headers: { ...auth, 'X-Amux-Session': worker },
        data: { channel: 'x', action: 'dm', to, target_url: 'https://x.com/messages/compose', text, reason: 'they asked' } });
      expect(r.status(), await r.text()).toBe(202);
      ids.push((await r.json()).id);
      return ids[ids.length - 1];
    };
    const changed = await file('@ada_' + run, `Hi Ada, just circling back on the release ${run}`);
    const asIs = await file('@bo_' + run, `Hi Bo, the release ships Thursday ${run}`);

    await page.waitForFunction("typeof _obEnter === 'function'");
    await page.evaluate("switchView('outbound')");
    const phone = page.viewportSize()!.width <= 600;
    const row = (id: string) => page.locator(`#ob-list .ob-row[data-ref="outbound:${id}"]`);
    // Back is redrawn with the card, so a press can land on a button that just went.
    const back = page.locator('.ob-back');
    const toList = () => expect(async () => {
      if (await back.isVisible()) await back.click({ timeout: 1000 });
      await expect(back).toBeHidden({ timeout: 1000 });
    }).toPass({ timeout: 15_000 });
    const detail = page.locator('#ob-detail');
    await expect(row(changed)).toBeVisible();
    await page.locator('#ob-worker').selectOption(worker);

    await row(changed).click();
    await detail.locator('.ob-edit-btn').click();
    await page.locator('#ob-edit-box').fill(`Hi Ada, are you free Thursday? ${run}`);
    await detail.locator('.ob-approve').click();
    await expect.poll(async () => (await (await request.get(`/api/outbound/${changed}`, { headers: auth })).json()).state).toBe('approved');
    await toList();
    await row(asIs).click();
    await expect(detail.locator('.ob-body')).toContainText('Hi Bo');
    await detail.locator('.ob-approve:not([disabled])').click();
    await expect.poll(async () => (await (await request.get(`/api/outbound/${asIs}`, { headers: auth })).json()).state).toBe('approved');

    // The ledger names the person and the browser, one row per step.
    const led = await (await request.get(`/api/ledger?resource=item:outbound:${changed}`, { headers: auth })).json();
    const steps = led.events.filter((e: any) => e.kind === 'decision').map((e: any) => [e.decision, e.actor, !!e.client?.device]).reverse();
    expect(steps).toEqual([['edited', 'owner', true], ['approved', 'owner', true]]);

    await toList();
    await page.locator('.ob-view[data-v="approved"]').click();
    await page.evaluate('_obLoad(true)');
    await expect(row(changed).locator('.ob-row-to')).toContainText(/approved by .+ · edited/);
    await expect(row(asIs).locator('.ob-row-to')).not.toContainText('edited');
    await row(changed).click();
    const hist = page.locator('#ob-side .ob-history');
    await expect(hist.locator('.ob-step')).toHaveCount(3);
    await expect(hist.locator('.ob-step').nth(0)).toContainText(`Asked by ${worker}`);
    await expect(hist.locator('.ob-step').nth(1)).toContainText(/Edited by .*owner/i);
    await expect(hist.locator('.ob-step').nth(2)).toContainText(/Approved by .*owner/i);
    await expect(hist.locator('.ob-step').nth(2)).toContainText(/ on (Mac|iPhone|Windows|Linux|Android)/);
    await expect(detail.locator('.ob-diff del').first()).toContainText('just');
    await expect(detail.locator('.ob-diff ins').first()).toContainText('are');
    await expect(detail.locator('.ob-body')).toHaveText(`Hi Ada, are you free Thursday? ${run}`);
    if (phone) {
      expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 1), 'nothing overflows sideways').toBe(true);
    }
    await page.screenshot({ path: testInfo.outputPath('outbound-history-diff.png') });
    // The card redraws when the list refreshes, so the element found first may be gone.
    await expect(async () => { await hist.scrollIntoViewIfNeeded({ timeout: 1000 }); }).toPass({ timeout: 10_000 });
    await page.screenshot({ path: testInfo.outputPath('outbound-history.png') });

    await toList();
    await row(asIs).click();
    await expect(page.locator('#ob-side .ob-step')).toHaveCount(2);
    await expect(detail.locator('.ob-edited')).toHaveCount(0);
  } finally {
    for (const id of ids) {
      await cleanup('cancel a seeded outbound request', () => request.post(`/api/outbound/${id}/reject`, { headers: auth, data: {} }), testInfo);
    }
  }
});
