// The look is Athena's, and it reads (owner, 2026-12-22: "way too colorful and
// playful it needs to be more serious", "evaluate against ada compliance/contrast").
// Every token pair and every main tab, in both themes, at WCAG AA.
import { test, expect, type Page } from './fixtures';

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
      // Two statuses never share a colour: waiting (yellow) and needs you (orange) did in Light.
      const status = ['green', 'red', 'yellow', 'cyan', 'orange'];
      for (const [i, x] of status.entries()) for (const y of status.slice(i + 1)) if (g(x) === g(y)) out.push(`${x} is ${y}`);
      return out;
    });
    expect(bad).toEqual([]);
  });

  test(`${theme}: every main tab reads at WCAG AA`, async ({ page }) => {
    test.setTimeout(120_000);
    // Some files to list, so the counts on the Artifacts switch are always on screen: they
    // failed only when another spec had left files behind.
    await page.route(/\/api\/artifacts(\?.*)?$/, r => r.fulfill({ json: { measured: true, complete: true, days: 90,
      artifacts: ['doc', 'deck'].map(kind => ({ path: `/tmp/repo/${kind}.x`, name: `The ${kind}`, kind, ext: 'x', size: 10, modified: now - 60, workers: ['zz-busy'] })) } }));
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
  // The status is a coloured tag: the word takes its state's colour, over a tint of it.
  const tag = await card.locator('.status-badge').first().evaluate(e => { const p = document.createElement('i'); p.style.color = 'var(--green)'; document.body.append(p); const c = getComputedStyle(e), green = getComputedStyle(p).color; p.remove(); return { word: c.color === green, tint: c.backgroundColor !== 'rgba(0, 0, 0, 0)' }; });
  expect(tag).toEqual({ word: true, tint: true });
  for (const gone of ['.card-facts', '.badge.effort']) for (const el of await card.locator(gone).all()) await expect(el, gone).toBeHidden();
  await expect(card).not.toContainText('sched');
  await page.evaluate(() => (window as any).toggle('zz-busy'));
  await expect(card).toHaveClass(/expanded/);
  await expect(card.locator('.card-facts')).toBeVisible();
  await expect(card.locator('.branch-badge')).toHaveCount(0);   // no branch on a card, open or closed
  await expect(card).toContainText('sched');
});

test('nothing is heavier than 600, or counts on a global tab', async ({ page }) => {
  await boot(page, 'light');
  const r = await page.evaluate(() => ({
    heavy: [...document.querySelectorAll<HTMLElement>('.card *, .tab-bar *, .header-row *')].filter(e => +getComputedStyle(e).fontWeight > 600).map(e => (e.closest('[id]')?.id || '') + '>' + e.tagName + ' ' + e.textContent!.slice(0, 20)).slice(0, 5),
    font: getComputedStyle(document.body).fontFamily.split(',')[0], digits: document.querySelector<HTMLElement>('.tab-bar')!.innerText.match(/\d+/)?.[0] || '',
  }));
  expect(r).toEqual({ heavy: [], font: 'Inter', digits: '' });
});

test('one missed refresh keeps the status colours; a list over a minute old greys them', async ({ page }) => {
  await boot(page, 'light');
  const grey = (age: number) => page.evaluate(a => { localStorage.setItem('amux_sessions_cache_at', String(Date.now() - a)); (0, eval)("_sessionLoadError = { status: 503, reason: 'http_error' }; render()"); return document.getElementById('cards')!.classList.contains('workers-stale'); }, age);
  expect(await grey(5_000)).toBe(false);
  expect(await grey(120_000)).toBe(true);
});

test('the + menu keeps each entry on one line, and New worker uses the room there is', async ({ page }) => {
  await boot(page, 'light');
  await page.locator('#add-btn').click();
  const m = await page.evaluate(() => { const b = document.getElementById('add-menu')!.getBoundingClientRect(); return { left: b.left, right: b.right, vw: innerWidth, tall: [...document.querySelectorAll('#add-menu .card-menu-item')].filter(e => { const r = document.createRange(); r.selectNodeContents(e); return new Set([...r.getClientRects()].filter(x => x.width > 30).map(x => Math.round(x.top / 12))).size > 1; }).map(e => e.textContent!.trim()) }; });
  expect(m.tall).toEqual([]);
  expect(m.left).toBeGreaterThanOrEqual(0);
  expect(m.right).toBeLessThanOrEqual(m.vw);
  await page.evaluate(() => { (window as any).closeAddMenu(); (window as any).openCreate(); });
  const w = await page.locator('#create-overlay .edit-box').evaluate(e => e.getBoundingClientRect().width);
  expect(w).toBeGreaterThanOrEqual(Math.min(640, m.vw - 48));
  await page.screenshot({ path: test.info().outputPath('new-worker.png') });
});

test('no emoji: saved button labels draw Lucide icons, and every tab is free of picture characters', async ({ page }) => {
  test.setTimeout(120_000);
  await boot(page, 'light');
  const html = await page.evaluate(() => ['\u{1F4E5} Load log', '\u2B06 Push', '\u2191 Up', '/clear', 'Yes'].map(l => (0, eval)('_chipLabelHtml')(l)));
  expect(html.map(h => (h.match(/data-ic="([^"]+)"/) || [])[1] || null)).toEqual(['inbox', 'upload', 'arrow-up', null, null]);
  expect(html.map(h => h.replace(/<svg.*<\/svg>/, '').trim())).toEqual(['Load log', 'Push', 'Up', '/clear', 'Yes']);
  const found: string[] = [];
  for (const t of await page.evaluate(() => [...document.querySelectorAll('.tab-bar button[id^="tab-"]')].map(b => b.id.slice(4)))) {
    if (t === 'hotkeys') continue;   // the Globe key is printed on the keyboard as this symbol
    await page.evaluate(v => (window as any).switchView(v), t);
    await page.waitForTimeout(250);
    found.push(...(await page.evaluate(() => (document.body.innerText.match(/.{0,12}[\u{1F300}-\u{1FAFF}\u25B6\u23F8].{0,12}/gu) || []))).map(x => t + ': ' + x));
  }
  expect([...new Set(found)]).toEqual([]);
});
