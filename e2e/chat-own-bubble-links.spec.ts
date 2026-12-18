// Owner, 2026-12-18 (MSG-156237): worker names in their own chat bubble were
// invisible. The bubble is filled with the accent, and every link kind was
// drawn in the accent. Measured as contrast against what is really behind it.
import { test, expect } from './fixtures';

const W = { name: 'decomp-app', status: 'active', running: true, chat_companion: true, renderer: 'terminal' };
const TEXT = 'Ok coordinate with @decomp-app, read /tmp/notes/plan.md and https://example.com/spec then [the doc](docs/agents.md)';

for (const light of [true, false]) {
  test(`links in your own chat bubble are readable, ${light ? 'light' : 'dark'} theme`, async ({ page }, info) => {
    await page.route(/\/api\/sessions(?:\?.*)?$/, (r: any) => r.request().method() === 'GET' ? r.fulfill({ json: [W] }) : r.fallback());
    await page.addInitScript(() => localStorage.setItem('amux_walkthrough_done', '1'));
    await page.goto('/');
    await page.waitForFunction(() => typeof (window as any)._chatLinkify === 'function' && typeof (window as any).openPeek === 'function');
    const { links, accent } = await page.evaluate(({ w, text, light }: any) => {
      const g = globalThis as any;
      g._applyTheme(light);
      if (!g.eval('sessions').some((x: any) => x.name === w.name)) g.eval('sessions').push(w);
      g.openPeek(w.name); g._stopPeekPoll();
      const body = document.getElementById('peek-body')!;
      body.classList.add('peek-chat');
      body.innerHTML = '<div class="chat-log"><div class="chat-msg chat-user"><div class="chat-bubble">'
        + g._chatLinkify(g.renderMarkdown(text)) + '</div></div></div>';
      const cv = document.createElement('canvas'); cv.width = cv.height = 1;
      const ctx = cv.getContext('2d', { willReadFrequently: true })!;
      // Paint each layer in order, so a tint over the bubble is measured as seen.
      const px = (...layers: string[]) => { ctx.clearRect(0, 0, 1, 1); for (const c of layers) { ctx.fillStyle = c; ctx.fillRect(0, 0, 1, 1); } return [...ctx.getImageData(0, 0, 1, 1).data].slice(0, 3); };
      const lum = (c: number[]) => { const f = c.map(v => { v /= 255; return v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4; }); return 0.2126 * f[0] + 0.7152 * f[1] + 0.0722 * f[2]; };
      const bubble = body.querySelector('.chat-bubble') as HTMLElement;
      const under = getComputedStyle(bubble).backgroundColor;
      const links = [...bubble.querySelectorAll('a')].map(a => {
        const s = getComputedStyle(a), bg = px(under, s.backgroundColor), fg = px(under, s.backgroundColor, s.color);
        const [hi, lo] = [lum(fg), lum(bg)].sort((x, y) => y - x);
        return { text: a.textContent!.trim(), kind: a.className || 'plain', contrast: Math.round((hi + 0.05) / (lo + 0.05) * 10) / 10 };
      });
      return { links, accent: lum(px(under)) };
    }, { w: W, text: TEXT, light });
    await page.locator('#peek-body .chat-bubble').screenshot({ path: info.outputPath('bubble.png') });
    expect(links.map((l: any) => l.text).join(' | ')).toContain('decomp-app');
    // The light accent is dark and the dark theme's is bright: proves which theme was measured.
    expect(accent < 0.3, `bubble luminance ${accent}`).toBe(light);
    expect(links.length, JSON.stringify(links)).toBeGreaterThanOrEqual(3);
    for (const l of links) expect(l.contrast, `${l.kind}: ${l.text}`).toBeGreaterThanOrEqual(4.5);
  });
}
