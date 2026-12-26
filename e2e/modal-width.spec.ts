// Every content-bearing modal fills a reasonable share of the viewport on
// desktop and phone. The Connection modal at 440px was the trigger (pending
// operations wrapping to single words); this spec pins width minimums so a
// future CSS edit cannot re-narrow a modal without a test failure.
import { test, expect } from './fixtures';

test.beforeEach(async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
  await page.route(/\/api\/sessions(?:\?.*)?$/, r => r.fulfill({ json: [] }));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).showConnHistory === 'function');
});

type ModalSpec = {
  name: string;
  open: string;
  box: string;
  dismiss: string;
  minDesktopWidth: number;
};

const MODALS: ModalSpec[] = [
  {
    name: 'connection history',
    open: 'showConnHistory()',
    box: '#conn-hist-modal .conn-hist-box',
    dismiss: '#conn-hist-modal',
    minDesktopWidth: 520,
  },
  {
    name: 'confirm dialog',
    open: "void showConfirm('Confirm this action with enough text to test wrapping behavior across the modal width.')",
    box: '#modal-backdrop .modal-box',
    dismiss: '#modal-backdrop',
    minDesktopWidth: 400,
  },
  {
    name: 'theme dialog',
    open: 'openThemes()',
    box: '.theme-dialog',
    dismiss: '#theme-dialog',
    minDesktopWidth: 600,
  },
  {
    name: 'needs-input triage',
    open: 'openNeedsInput()',
    box: '.ni-modal',
    dismiss: '.ni-overlay',
    minDesktopWidth: 520,
  },
  {
    name: 'upgrade modal',
    open: "_upgradeModalShown=false;_showUpgradeModal({error:'trial_expired'})",
    box: '#upgrade-modal > div',
    dismiss: '#upgrade-modal',
    minDesktopWidth: 380,
  },
];

test('content modals fill adequate width on desktop and mobile', async ({ page }, info) => {
  const isPhone = (info.project.use.viewport?.width || 1280) <= 600;
  const vw = page.viewportSize()!.width;

  for (const m of MODALS) {
    await page.evaluate(code => { (0, eval)(code); }, m.open);
    const box = page.locator(m.box).first();
    await expect(box).toBeVisible({ timeout: 3000 });

    const rect = await box.evaluate(el => {
      const r = el.getBoundingClientRect();
      return { width: r.width, left: r.left, right: r.right };
    });

    if (isPhone) {
      const ratio = rect.width / vw;
      expect(ratio, `${m.name}: phone width ratio ${(ratio * 100).toFixed(0)}% < 88%`).toBeGreaterThanOrEqual(0.88);
    } else {
      expect(rect.width, `${m.name}: desktop width ${rect.width}px < ${m.minDesktopWidth}px`).toBeGreaterThanOrEqual(m.minDesktopWidth);
    }

    expect(rect.left, `${m.name}: overflows left`).toBeGreaterThanOrEqual(-1);
    expect(rect.right, `${m.name}: overflows right`).toBeLessThanOrEqual(vw + 1);

    await page.evaluate(sel => document.querySelector(sel)?.remove(), m.dismiss);
    await expect(box).not.toBeVisible({ timeout: 3000 });
  }
});
