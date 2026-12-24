// The owner, 2026-11-29: "The name of the worker is cut off". In a worker view on
// a wide desktop, a worker that was asking a question showed its name as "m."
// beside NEEDS INPUT, the model chip, the ask and the toolbar: the ask and the
// toolbar took their full width, and in the name's row the status and model
// kept theirs, so the name absorbed every pixel the row was short.
import { test, expect, Page } from './fixtures';

const NAME = 'mixpeek-homepage-claude'; // measured live on 11-29: cut at 1120 and 1180
const ASK = 'May I re-extract the 410 all-zero embeddings in the ledger and re-run the cleanup on the restored rows before the window closes?';
const worker = {
  name: NAME, dir: '/tmp/', provider: 'claude', status: 'waiting', waiting_reason: 'owner', running: true, tags: ['e2e'],
  flags: '--model claude-opus-5-5 --effort high', desc: 'name floor', task_name: 'Fixing MongoDB ledger cleanup bugs',
  owner_block: { card: 'MF-1716', ask: ASK }, pinned: false, isolated: false,
};

async function openAt(page: Page, width: number) {
  await page.setViewportSize({ width, height: 900 });
  await page.route('**/api/sessions', r => r.fulfill({ json: [worker] }));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function');
  await page.evaluate((n) => (window as any).openPeek(n), NAME);
  await expect(page.locator('#peek-overlay')).toHaveAttribute('data-session', NAME);
  await expect(page.locator('#peek-needs-input-row .ni-ask')).toBeVisible();
  await expect(page.locator('#peek-model-badge')).not.toBeEmpty();
}

// How much of the name is on screen, in px, and the row it sits in.
// Measured from the text's own box: scrollWidth rounds to whole pixels, so a
// name cut by under a pixel (enough for the ellipsis to take its last letter,
// seen live on 11-29) reads as fitting.
const nameShown = (page: Page) => page.locator('#peek-title').evaluate(e => {
  const r = e.getBoundingClientRect(), row = e.parentElement!.getBoundingClientRect();
  const rg = document.createRange(); rg.selectNodeContents(e);
  return { shown: Math.min(r.right, row.right) - Math.max(r.left, row.left), full: rg.getBoundingClientRect().width, row: row.width };
});

test.describe('peek header name', () => {
  test.skip(({ viewport }) => !!viewport && viewport.width <= 600, 'desktop band; the phone keeps its own floor');

  // Just above the 1100px breakpoint the ask and the toolbar sit beside the
  // title, and the title column is about 360px: measured on 11-29, the name
  // showed 102 of its 190px at 1120 before this fix.
  for (const width of [1120, 1180]) {
    test(`at ${width}px the model chip yields before the name of an asking worker`, async ({ page }) => {
      await openAt(page, width);
      const n = await nameShown(page);
      // The whole name, while the model chip still has room to give: the
      // 2026-11-29 screenshot showed two characters of it.
      const model = await page.locator('#peek-model-badge').evaluate(e => e.getBoundingClientRect().width);
      if (model > 0) expect(n.shown, JSON.stringify({ ...n, model })).toBeGreaterThanOrEqual(n.full - 0.01);
      expect(n.shown, JSON.stringify(n)).toBeGreaterThan(80);
      // The ask yielded instead: it is still there, ellipsised.
      const ask = await page.locator('#peek-needs-input-row .ni-ask').evaluate(e => ({ w: e.clientWidth, full: e.scrollWidth }));
      expect(ask.w, JSON.stringify(ask)).toBeGreaterThan(0);
      // The status still says the worker is waiting on you.
      await expect(page.locator('#peek-session-status')).toBeVisible();
    });
  }
});

// The owner, 2026-12-23 (screenshot, "Fix this crowding"): a working worker
// with background agents on a cardless turn showed "Working", "agents" and
// "Cardless tu..." beside its name, and the model chip shrank to "c...".
test('a working worker with agents on a cardless turn shows one status and a gear, and the model fits', async ({ page }) => {
  const NAME2 = 'contosolabs-decomp-app';
  const busy = { ...worker, name: NAME2, status: 'active', waiting_reason: null, owner_block: null, agents_working: true,
    runtime_board: { measured: true, status: 'cardless-allowed' }, task_name: 'Review specialty extractor scoring methodology' };
  await page.route('**/api/sessions', r => r.fulfill({ json: [busy] }));
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).openPeek === 'function');
  await page.evaluate((n) => (window as any).openPeek(n), NAME2);
  const st = page.locator('#peek-session-status');
  await expect(st).toContainText(/working/i);
  await expect(st, 'cardless turn stays on the worker card, not the header').not.toContainText(/cardless/i);
  await expect(st.locator('.agents-compact'), 'agents shrink to the gear').toHaveCount(1);
  await expect(st, 'no "agents" word in the header').not.toContainText(/agents/i);
  const model = page.locator('#peek-model-badge');
  await expect(model).not.toBeEmpty();
  const m = await model.evaluate(e => ({ w: e.clientWidth, full: e.scrollWidth }));
  if (page.viewportSize()!.width > 600) expect(m.w, 'the model chip is not cut: ' + JSON.stringify(m)).toBeGreaterThanOrEqual(m.full);
});
