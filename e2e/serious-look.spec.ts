// The look is Athena's, and it reads (owner, 2026-12-22: "way too colorful and
// playful it needs to be more serious", "evaluate against ada compliance/contrast").
// Every token pair and every main tab, in both themes, at WCAG AA.
import { test, expect, type Page } from '@playwright/test';

const now = Date.now() / 1000;
const base = { tags: ['infra', 'ops'], flags: '--model claude-opus-5-6 --effort high', dir: '/tmp/repo', branch: 'main', creator: 'Mac', last_activity: now, sched_on: 3, sched_off: 9 };
const WORKERS = [
  { ...base, name: 'zz-busy', running: true, status: 'active', task_name: 'Land the fix' },
  { ...base, name: 'zz-asks', running: true, status: 'waiting', waiting_reason: 'owner', task_name: 'Pick a region' },
  { ...base, name: 'zz-stopped', running: false, status: 'stopped' },
];
async function boot(page: Page, theme: 'light' | 'dark') {
  await page.route(/\/api\/sessions(\?.*)?$/, r => r.fulfill({ json: WORKERS }));
  await page.goto('/');
  await expect(page.locator('.card[data-session="zz-busy"]')).toBeVisible();
  await page.evaluate(t => (window as any).themeActivate('amux-' + t), theme);
}

/** Text on screen below 4.5:1 (3:1 when large), as "ratio selector text". */
const weak = () => {
  const cv = document.createElement('canvas').getContext('2d', { willReadFrequently: true })!;
  const px = (c: string) => { cv.clearRect(0, 0, 1, 1); cv.fillStyle = c; cv.fillRect(0, 0, 1, 1); const d = cv.getImageData(0, 0, 1, 1).data; return [d[0], d[1], d[2], d[3] / 255]; };
  const over = (a: number[], b: number[]) => [0, 1, 2].map(i => a[i] * a[3] + b[i] * (1 - a[3])).concat(1);
  const lum = (c: number[]) => { const f = c.slice(0, 3).map(v => { v /= 255; return v <= .04045 ? v / 12.92 : ((v + .055) / 1.055) ** 2.4; }); return .2126 * f[0] + .7152 * f[1] + .0722 * f[2]; };
  const out: string[] = []; let seen = 0;
  for (const e of document.querySelectorAll<HTMLElement>('body *')) {
    if (![...e.childNodes].some(t => t.nodeType === 3 && t.textContent!.trim())) continue;
    const r = e.getBoundingClientRect(), s = getComputedStyle(e);
    if (r.width < 2 || r.height < 2 || r.bottom < 0 || r.top > innerHeight || r.left > innerWidth || r.right < 0 || s.visibility === 'hidden' || e.closest('[disabled],[aria-disabled=true]')) continue;
    const hit = document.elementFromPoint(Math.min(innerWidth - 1, Math.max(0, r.left + r.width / 2)), Math.min(innerHeight - 1, Math.max(0, r.top + r.height / 2)));
    if (!hit || !(e.contains(hit) || hit.contains(e))) continue;
    const stack: number[][] = []; let o = 1;
    for (let p: HTMLElement | null = e; p; p = p.parentElement) { const q = getComputedStyle(p); stack.push(px(q.backgroundColor)); o *= +q.opacity; }
    if (o < .05) continue;
    let bg = [255, 255, 255, 1]; for (const b of stack.reverse()) bg = over(b, bg);
    let fg = px(s.color); fg[3] *= o; fg = over(fg, bg);
    const a = lum(fg), b = lum(bg), c = (Math.max(a, b) + .05) / (Math.min(a, b) + .05), size = parseFloat(s.fontSize);
    seen++;
    if (c < (size >= 24 || (size >= 18.66 && +s.fontWeight >= 700) ? 3 : 4.5)) out.push(c.toFixed(2) + ' ' + e.tagName + '.' + e.className + ' "' + e.textContent!.trim().slice(0, 30) + '"');
  }
  return { seen, out };
};

for (const theme of ['light', 'dark'] as const) {
  test(`${theme}: every colour word reads on every surface`, async ({ page }) => {
    await boot(page, theme);
    const bad = await page.evaluate(() => {
      const g = (n: string) => getComputedStyle(document.body).getPropertyValue('--' + n).trim();
      const lum = (h: string) => { const f = [1, 3, 5].map(i => { const v = parseInt(h.slice(i, i + 2), 16) / 255; return v <= .04045 ? v / 12.92 : ((v + .055) / 1.055) ** 2.4; }); return .2126 * f[0] + .7152 * f[1] + .0722 * f[2]; };
      const c = (a: string, b: string) => { const x = lum(g(a)), y = lum(g(b)); return (Math.max(x, y) + .05) / (Math.min(x, y) + .05); };
      const out: string[] = [];
      for (const t of ['text', 'dim', 'accent', 'green', 'red', 'yellow', 'cyan', 'orange', 'purple', 'pink']) for (const s of ['bg', 'bg-inset', 'card']) if (c(t, s) < 4.5) out.push(`${t} on ${s} ${c(t, s).toFixed(2)}`);
      if (c('on-accent', 'accent') < 4.5) out.push('on-accent on accent');
      return out;
    });
    expect(bad).toEqual([]);
  });

  test(`${theme}: every main tab reads at WCAG AA`, async ({ page }) => {
    test.setTimeout(120_000);
    await boot(page, theme);
    const tabs = await page.evaluate(() => [...document.querySelectorAll('.tab-bar button[id^="tab-"]')].map(b => b.id.slice(4)));
    expect(tabs.length).toBeGreaterThan(30);
    const bad: string[] = []; let seen = 0;
    for (const t of tabs) {
      await page.evaluate(v => (window as any).switchView(v), t);
      await page.waitForTimeout(350);
      const r = await page.evaluate(weak); seen += r.seen;
      bad.push(...r.out.map(x => t + ': ' + x));
    }
    expect(seen, 'text was measured').toBeGreaterThan(tabs.length * 10);
    expect([...new Set(bad)]).toEqual([]);
  });
}

test('a closed card says who, how it is going and on what; the rest is in the open card', async ({ page }) => {
  await boot(page, 'light');
  const card = page.locator('.card[data-session="zz-busy"]');
  await expect(card).toContainText('Land the fix');
  await expect(card.locator('.status-badge').first()).toHaveText('working');
  for (const gone of ['.branch-badge', '.card-dir', '.grp-chip', '.badge.effort']) for (const el of await card.locator(gone).all()) await expect(el, gone).toBeHidden();
  await expect(card).not.toContainText('sched');
  await page.evaluate(() => (window as any).toggle('zz-busy'));
  await expect(card).toHaveClass(/expanded/);
  await expect(card.locator('.card-dir').first()).toBeVisible();
  await expect(card).toContainText('sched');
});

test('nothing is heavier than 600, shouts in capitals on a badge, or counts on a global tab', async ({ page }) => {
  await boot(page, 'light');
  const r = await page.evaluate(() => ({
    heavy: [...document.querySelectorAll<HTMLElement>('.card *, .tab-bar *, .header-row *')].filter(e => +getComputedStyle(e).fontWeight > 600).map(e => (e.closest('[id]')?.id || '') + '>' + e.tagName + ' ' + e.textContent!.slice(0, 20)).slice(0, 5),
    caps: [...document.querySelectorAll('.card .badge, .card .status-badge')].filter(e => getComputedStyle(e).textTransform === 'uppercase').length,
    font: getComputedStyle(document.body).fontFamily.split(',')[0], digits: document.querySelector<HTMLElement>('.tab-bar')!.innerText.match(/\d+/)?.[0] || '',
  }));
  expect(r).toEqual({ heavy: [], caps: 0, font: 'Inter', digits: '' });
});
