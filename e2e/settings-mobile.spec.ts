// Settings on a phone (owner, 2026-12-24: "make sure settings is mobile optimized").
// The screenshot behind it: the tab strip scrolled sideways with "General" cut to
// "Ge" and the way out (a back arrow) sitting inside the strip as if it were a tab;
// "Switch server" and "amux Cloud account" at a bigger size than the buttons around
// them; and every folded section (Signed-in devices, Your tailnet, Connection &
// security) leaving an empty band under its title.
//
// This walks every Settings pane, with its folds closed and then open, at 375 and
// 390 px on the phone targets (and at the desktop width on desktop), in a browser
// and as the iPhone app (its bridge stubbed, which is what shows "Switch server").
// Each pane must hold: nothing wider than the screen, the open tab fully in view,
// no Back or Close inside the scrolling strip, buttons at the 44 px touch minimum
// on a phone, and a closed fold no taller than its title.
import { test, expect, Page } from './fixtures';

const PHONE_MAX = 600;

async function openSettings(page: Page, app: boolean) {
  await page.addInitScript((inApp) => {
    localStorage.setItem('amux_walkthrough_done', '1');
    if (inApp) (window as any).webkit = { messageHandlers: { amuxApp: { postMessage() {} } } };
  }, app);
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._settingsTab === 'function' && typeof (window as any).toggleSettings === 'function');
  // A second pass on the same page may come back with Settings already open (the nav
  // history restores it), so open it only when it is closed.
  if (!(await page.locator('#settings-menu.open').count())) await page.locator('#settings-btn').click();
  await expect(page.locator('#settings-menu')).toHaveClass(/open/);
}

// Every pane a person can reach: the strip's tabs on a phone, the sidebar on a desktop.
async function panes(page: Page, phone: boolean): Promise<string[]> {
  return page.evaluate((ph) => {
    const sel = ph ? '#settings-tabs .settings-tab-btn' : '#settings-sidebar .settings-sidebar-item';
    return [...document.querySelectorAll<HTMLElement>(sel)].filter(b => !b.hidden && b.offsetParent).map(b => b.dataset.stab!);
  }, phone);
}

type Audit = {
  docOverflow: number; contentOverflow: number; wide: string[]; small: string[]; tallFolds: string[];
  tabVisible: boolean | null; tabWhy: string; backInStrip: string[]; gappyFolds: string[];
};

async function audit(page: Page, pane: string, phone: boolean): Promise<Audit> {
  return page.evaluate(({ pane, phone }) => {
    const vw = document.documentElement.clientWidth;
    const name = (el: Element) => el.tagName.toLowerCase() + (el.id ? '#' + el.id : '')
      + (typeof (el as HTMLElement).className === 'string' && (el as HTMLElement).className ? '.' + (el as HTMLElement).className.trim().split(/\s+/).join('.') : '')
      + ' "' + ((el as HTMLElement).innerText || (el as HTMLElement).getAttribute('aria-label') || '').trim().slice(0, 30) + '"';
    const shown = (el: Element) => { const r = el.getBoundingClientRect(); const cs = getComputedStyle(el); return r.width > 0 && r.height > 0 && cs.visibility !== 'hidden'; };
    const content = document.getElementById('settings-content')!;
    const panel = document.querySelector<HTMLElement>('#settings-menu .settings-tab-panel[data-stab="' + pane + '"]')!;
    // An element inside a box that scrolls sideways on purpose (a table, a code block) is allowed past the edge.
    const inScroller = (el: Element) => {
      for (let p = el.parentElement; p && p !== panel; p = p.parentElement) {
        const ox = getComputedStyle(p).overflowX;
        if ((ox === 'auto' || ox === 'scroll' || ox === 'hidden' || ox === 'clip') && p.getBoundingClientRect().right <= vw + 1) return true;
      }
      return false;
    };
    const wide: string[] = [];
    for (const el of panel.querySelectorAll('*')) {
      if (!shown(el) || inScroller(el)) continue;
      const r = el.getBoundingClientRect();
      if (r.right > vw + 1 || r.left < -1) wide.push(name(el) + ' ' + Math.round(r.left) + '..' + Math.round(r.right));
    }
    const small: string[] = [];
    if (phone) {
      const strip = document.getElementById('settings-tabs')!;
      for (const el of [...strip.querySelectorAll('button'), ...panel.querySelectorAll('button, a.btn, select, summary, input[type=checkbox]')]) {
        if (!shown(el) || el.matches(':disabled')) continue;
        // A checkbox counts by its label, the thing a finger lands on.
        const target = el.matches('input[type=checkbox]') ? (el.closest('label') || el) : el;
        const r = target.getBoundingClientRect();
        if (r.height < 43.5 || r.width < 43.5) small.push(name(el) + ' ' + Math.round(r.width) + 'x' + Math.round(r.height));
      }
    }
    let tabVisible: boolean | null = null, tabWhy = '';
    const backInStrip: string[] = [];
    if (phone) {
      const tab = document.querySelector<HTMLElement>('#settings-tabs .settings-tab-btn.active')!;
      let scroller: HTMLElement | null = tab.parentElement;
      while (scroller && !/(auto|scroll)/.test(getComputedStyle(scroller).overflowX)) scroller = scroller.parentElement;
      const r = tab.getBoundingClientRect();
      const s = (scroller || document.documentElement).getBoundingClientRect();
      const inside = r.left >= Math.max(0, s.left) - 0.5 && r.right <= Math.min(vw, s.right) + 0.5;
      const pts = [r.left + 3, r.left + r.width / 2, r.right - 3];
      const hits = pts.map(x => { const h = document.elementFromPoint(x, r.top + r.height / 2); return !!h && (h === tab || tab.contains(h)); });
      tabVisible = inside && hits.every(Boolean);
      tabWhy = 'tab ' + Math.round(r.left) + '..' + Math.round(r.right) + ' in strip ' + Math.round(s.left) + '..' + Math.round(s.right) + ' hits ' + hits.join(',');
      if (scroller) for (const b of scroller.querySelectorAll('button, a')) {
        if (!b.classList.contains('settings-tab-btn')) backInStrip.push(name(b));
      }
    }
    const gappyFolds: string[] = [], tallFolds: string[] = [];
    for (const d of panel.querySelectorAll<HTMLDetailsElement>('details.settings-fold:not([open])')) {
      if (!shown(d)) continue;
      const sec = d.closest('.settings-section') as HTMLElement;
      const sum = d.querySelector('summary')!.getBoundingClientRect();
      const sr = sec.getBoundingClientRect();
      const ps = getComputedStyle(sec);
      // The section is the fold's title plus its own padding and nothing else.
      const extra = sr.height - sum.height - parseFloat(ps.paddingTop) - parseFloat(ps.paddingBottom);
      const alone = sec.querySelectorAll(':scope > :not(details)').length === 0;
      if (alone && extra > 2) gappyFolds.push(name(d) + ' +' + Math.round(extra) + 'px');
      // The band a closed fold takes on the page, in CSS px: its section when the fold is
      // all the section holds, else the fold itself (coordinator, 2026-12-24: under 64 px).
      const band = alone ? sr.height : d.getBoundingClientRect().height;
      if (band >= 64) tallFolds.push(name(d) + ' ' + Math.round(band) + 'px');
    }
    return {
      docOverflow: document.documentElement.scrollWidth - document.documentElement.clientWidth,
      contentOverflow: content.scrollWidth - content.clientWidth,
      wide: wide.slice(0, 12), small: small.slice(0, 20), tabVisible, tabWhy, backInStrip, gappyFolds, tallFolds,
    };
  }, { pane, phone });
}

async function walk(page: Page, app: boolean, shots: string) {
  const phone = (page.viewportSize()?.width || 0) <= PHONE_MAX;
  await openSettings(page, app);
  const list = await panes(page, phone);
  expect(list.length, 'Settings has panes to walk').toBeGreaterThanOrEqual(5);
  for (const pane of list) {
    await page.locator(phone ? `#settings-tabs .settings-tab-btn[data-stab="${pane}"]` : `#settings-sidebar .settings-sidebar-item[data-stab="${pane}"]`).click();
    await expect(page.locator(`#settings-menu .settings-tab-panel[data-stab="${pane}"]`)).toHaveClass(/active/);
    await page.waitForTimeout(300);   // the pane's loaders fill it in
    for (const folds of ['closed', 'open'] as const) {
      if (folds === 'open') await page.evaluate((p) => {
        document.querySelectorAll<HTMLDetailsElement>('#settings-menu .settings-tab-panel[data-stab="' + p + '"] details').forEach(d => { d.open = true; });
      }, pane);
      if (folds === 'open') await page.waitForTimeout(200);
      const a = await audit(page, pane, phone);
      const at = `${pane}, folds ${folds}${app ? ', iPhone app' : ''}`;
      expect.soft(a.docOverflow, `${at}: the page is no wider than the screen`).toBeLessThanOrEqual(0);
      expect.soft(a.contentOverflow, `${at}: the pane is no wider than the screen`).toBeLessThanOrEqual(0);
      expect.soft(a.wide, `${at}: nothing reaches past the screen's edge`).toEqual([]);
      if (phone) {
        expect.soft(a.tabVisible, `${at}: the open tab is fully in view (${a.tabWhy})`).toBe(true);
        expect.soft(a.backInStrip, `${at}: no Back or Close inside the scrolling strip`).toEqual([]);
        expect.soft(a.small, `${at}: every button is at least 44 px`).toEqual([]);
      }
      if (folds === 'closed') expect.soft(a.gappyFolds, `${at}: a closed fold is no taller than its title`).toEqual([]);
      if (folds === 'closed' && phone) expect.soft(a.tallFolds, `${at}: a closed fold takes under 64 px`).toEqual([]);
      if (folds === 'closed' && shots) await page.screenshot({ path: test.info().outputPath(`${shots}-${pane}.png`) });
    }
  }
}

for (const app of [false, true]) {
  test(`every Settings pane fits the screen${app ? ' in the iPhone app' : ''}`, async ({ page }) => {
    test.setTimeout(300_000);   // every pane, folds closed and open, at two widths
    const w = page.viewportSize()?.width || 0;
    if (w > PHONE_MAX) { test.skip(app, 'the iPhone app is a phone'); await walk(page, app, ''); return; }
    for (const width of [375, 390]) {
      await page.setViewportSize({ width, height: 844 });
      await walk(page, app, width === 390 ? (app ? 'app-390' : 'web-390') : '');
    }
  });
}

test('on a phone the way out sits beside the strip, and the open tab scrolls into view', async ({ page }) => {
  test.skip((page.viewportSize()?.width || 0) > PHONE_MAX, 'the strip is the phone layout');
  await openSettings(page, false);
  const close = page.locator('#settings-close');
  await expect(close).toBeInViewport({ ratio: 1 });
  // The last tab, then the first: each is brought fully into view, and the strip scrolls under nothing.
  for (const pane of ['integrations', 'device']) {
    await page.evaluate((p) => (window as any)._settingsTab(p), pane);
    const a = await audit(page, pane, true);
    expect(a.tabVisible, `${pane}: ${a.tabWhy}`).toBe(true);
  }
  // Reopening on a saved far tab still shows it.
  await page.evaluate(() => (window as any)._settingsTab('integrations'));
  await close.click();
  await expect(page.locator('#settings-menu')).not.toHaveClass(/open/);
  await page.locator('#settings-btn').click();
  const a = await audit(page, 'integrations', true);
  expect(a.tabVisible, `reopened: ${a.tabWhy}`).toBe(true);
  await close.click();
  await expect(page.locator('#settings-menu')).not.toHaveClass(/open/);
});
