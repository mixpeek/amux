// One dialog (owner, 2026-12-25: "we should have a standardized modal. Audit all
// modals make sure they all use the standard modal"). Opens every dialog that can
// open without server data, in light and dark, and measures what a person sees:
// the same backdrop, box, title and Close. The report was "Get started" with a
// white title on its own lavender box.
import { test, expect } from './fixtures';

const DIALOGS: [name: string, open: string, root: string, opts?: { close?: false; title?: false }][] = [
  ['sign-in', "document.getElementById('apikey-setup-modal').style.display='flex'", '#apikey-setup-modal'],
  ['confirm', "void showConfirm('Delete this?')", '#modal-backdrop', { close: false, title: false }],
  ['form', "void showFormModal('A form', '<input class=\"input\">')", '#modal-backdrop'],
  ['prompt', "void showPrompt('Name it')", '#modal-backdrop'],
  ['read-only', "void showAlertHtml('Details', '<p>Text</p>')", '#modal-backdrop'],
  ['new worker: manual', 'openCreate()', '#create-overlay'],
  ['new worker: guided', 'openWorkflowWizard()', '#wfw-overlay'],
  ['connect', "document.getElementById('connect-overlay').classList.add('active')", '#connect-overlay'],
  ['iterm', "document.getElementById('iterm2-connect-overlay').classList.add('active')", '#iterm2-connect-overlay'],
  ['edit field', "document.getElementById('edit-overlay').classList.add('active')", '#edit-overlay'],
  ['offline queue', 'showQueueModal()', '#queue-overlay'],
  ['about', 'openAbout()', '#about-overlay', { title: false }],
  ['bulk actions', 'openBulkActions()', '#bulk-actions-overlay'],
  ['board card', "openBoardAdd('todo')", '#board-edit-overlay'],
  ['message history', 'openCmdHistoryModal()', '#cmd-history-modal'],
  ['filters', 'openFiltersModal()', '#filters-modal'],
  ['saved messages', "document.getElementById('saved-messages-modal').classList.add('active')", '#saved-messages-modal'],
  ['skill', 'editSkill()', '#skill-edit-modal'],
  ['scope editor', "document.getElementById('scope-edit-title').textContent='Memory';document.getElementById('scope-edit-backdrop').classList.add('open')", '#scope-edit-backdrop'],
  ['map pin', "document.getElementById('map-pin-modal').style.display='flex'", '#map-pin-modal'],
  ['map group', "document.getElementById('map-tag-modal').style.display='flex'", '#map-tag-modal'],
  ['connection', 'showConnHistory()', '#conn-hist-modal', { title: false }],
  ['themes', 'openThemes()', '#theme-dialog'],
  ['style guide', 'openStyleGuide()', '#ui-guide-overlay'],
  ['steer', "void _showSteerPrompt('hello')", '.amux-dialog-backdrop'],
  ['delay delivery', "_steeringDelayPrompt('m1')", '.amux-dialog-backdrop'],
  ['journal prompts', '_jrnlShowConfig()', '#jrnl-config-overlay'],
  ['team', "_teamScopeDialog('Edit team','','worker','','Save',true)", '#team-scope-modal'],
  ['workspace access', "_workspaceAccessModal('<h3>Invite</h3>')", '.amux-workspace-dialog'],
  ['calendar feed', 'showIcalInfo()', '[data-ical-modal]', { title: false }],
  ['look up', "_peekShowLookupModal('tmux','A terminal multiplexer',false)", '#peek-lookup-modal'],
  ['pin picker', "_showPinGroupPicker('/a/b.md',{},[])", '.pin-group-picker'],
  ['text to speech', "openTTS('hi')", '.tts-overlay'],
  ['connector scope', "void _connScopePicker('github','worker',true)", '.conn-picker-overlay', { title: false }],
  ['command picker', 'openChipPicker()', '.chip-picker-overlay', { title: false }],
  ['upgrade gate', "_upgradeModalShown=false;_showUpgradeModal({error:'trial_expired'})", '#upgrade-modal', { close: false }],
];

for (const theme of ['amux-light', 'amux-dark']) {
  test(`every dialog is the standard one: ${theme}`, async ({ page }) => {
    test.setTimeout(150_000);
    await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
    await page.goto('/');
    await page.waitForFunction(() => typeof (window as any).openWorkflowWizard === 'function');
    await page.evaluate(() => (0, eval)("_lazyLib('map')"));   // map.js loads with the tab; its dialogs come with it
    await page.evaluate(t => (window as any).themeActivate(t, { local: true }), theme);
    const wrong: string[] = [];
    let measured = 0;
    for (const [name, open, root, o = {}] of DIALOGS) {
      await page.evaluate(code => { (0, eval)(code); }, open);
      const at = page.locator(root).last();
      await expect(at, name).toBeVisible({ timeout: 20_000 });   // the connector picker loads the fleet first
      await page.waitForTimeout(320);   // the box's own entrance
      const got = await at.evaluate((el, phone) => {
        const box = el.firstElementChild as HTMLElement, s = getComputedStyle(box);
        const probe = document.createElement('i');
        probe.style.cssText = 'background:var(--bg);color:var(--text);border:1px solid var(--border);border-radius:var(--radius-dialog)';
        document.body.append(probe);
        const p = getComputedStyle(probe), out: string[] = [];
        if (s.backgroundColor !== p.backgroundColor) out.push('ground ' + s.backgroundColor);
        if (s.borderTopColor !== p.borderTopColor) out.push('border ' + s.borderTopColor);
        if (!phone && s.borderTopLeftRadius !== p.borderTopLeftRadius) out.push('corner ' + s.borderTopLeftRadius);
        const h = [...box.querySelectorAll('h2,h3')].find(e => e.getClientRects().length) as HTMLElement | undefined;
        const title = h && { text: h.textContent!.trim(), ok: getComputedStyle(h).color === p.color, size: getComputedStyle(h).fontSize, weight: getComputedStyle(h).fontWeight };
        const r = box.getBoundingClientRect();
        const x = [...box.querySelectorAll('.modal-close')].map(b => b.getBoundingClientRect()).filter(b => b.width);
        const res = { out, title, closes: x.length, closeRight: x.length ? r.right - x[x.length - 1].right : 0, closeTop: x.length ? x[0].top - r.top : 0,
          fits: r.left >= -1 && r.right <= innerWidth + 1 && r.top >= -1 && r.bottom <= innerHeight + 1, sideways: box.scrollWidth > box.clientWidth + 1 };
        probe.remove();
        return res;
      }, page.viewportSize()!.width <= 600);
      measured++;
      for (const w of got.out) wrong.push(`${name}: ${w}`);
      if (!got.fits) wrong.push(`${name}: outside the window`);
      if (got.sideways) wrong.push(`${name}: scrolls sideways`);
      if (o.title !== false && !(got.title && got.title.text && got.title.ok && got.title.size === '16px' && got.title.weight === '600')) wrong.push(`${name}: title ${JSON.stringify(got.title)}`);
      if (o.close === false ? got.closes : got.closes !== 1) wrong.push(`${name}: ${got.closes} close buttons`);
      if (got.closes && (got.closeRight > 40 || got.closeTop > 40)) wrong.push(`${name}: Close is not in the corner (${got.closeRight}, ${got.closeTop})`);
      const layout = await page.evaluate(() => (window as any)._modalLayoutCheck());
      for (const c of layout.clipped) wrong.push(`${name}: ${c}`);
      await at.screenshot({ path: test.info().outputPath(name.replace(/\W+/g, '-') + '.png') });
      // Close works, on every dialog that has one.
      if (got.closes) { await at.locator('.modal-close').first().click(); await expect(page.locator(root + ':visible'), name + ' closes').toHaveCount(0); }
      else if (root === '#modal-backdrop') await page.locator('#modal-btns button').last().click();
      else await at.evaluate(e => e.remove());
    }
    expect(measured).toBe(DIALOGS.length);
    expect(wrong).toEqual([]);
  });
}

test('an open dialog is framed once, not again and again', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openCreate === 'function');
  await page.evaluate(() => (window as any).openCreate());
  await expect(page.locator('#create-overlay .amux-dialog-x')).toHaveCount(1);
  await page.waitForTimeout(500);
  const changes = await page.evaluate(async () => {
    let n = 0;
    const o = new MutationObserver(r => { n += r.length; });
    o.observe(document.getElementById('create-overlay')!, { attributes: true, attributeFilter: ['class'] });
    await new Promise(r => setTimeout(r, 1000));
    o.disconnect();
    return n;
  });
  expect(changes).toBe(0);
});
