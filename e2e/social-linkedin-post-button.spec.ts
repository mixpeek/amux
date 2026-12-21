// The LinkedIn publisher clicks the Post button of the composer in view. It took
// the first match, so the caption went into the visible composer and the click
// into a hidden, empty copy the media step leaves behind, and LinkedIn published
// a video with no caption three times (amux-gtm, 2026-11-02). Runs the shipped
// JS from social_browser.rs in a real browser.
import { test, expect } from './fixtures';
import * as fs from 'fs';
import * as path from 'path';

const src = fs.readFileSync(path.join(__dirname, '../crates/amux-server/src/api/social_browser.rs'), 'utf8');
const js = JSON.parse(`"${/const POST_BUTTON_JS: &str = "(.*)";/.exec(src)![1]}"`);

test('Post means the visible composer, and a disabled one is not clicked', async ({ page }) => {
  const pick = async (html: string) => {
    await page.setContent(html);
    return page.evaluate(code => { const b = (0, eval)(code); return b ? b.id : null; }, js);
  };
  expect(await pick('<div style="display:none"><button id="hidden">Post</button></div><button id="shown">Post</button>')).toBe('shown');
  expect(await pick('<div style="visibility:hidden"><button id="hidden">Post</button></div><button id="shown">Post</button>')).toBe('shown');
  expect(await pick('<button id="old">Post</button><button id="new">Post</button>')).toBe('new');
  expect(await pick('<div style="display:none"><button id="hidden">Post</button></div><button id="shown" disabled>Post</button>')).toBe(null);
  expect(await pick('<button id="other">Posts</button>')).toBe(null);
});

// LinkedIn's video editor shows Next only after a while. The publisher clicked
// Next three times in the first six seconds and then only waited for Post, so
// every video post timed out with the editor open (2026-12-21, 16:15). Each
// poll of the shipped MEDIA_STEP_JS now advances the editor when it can.
const step = JSON.parse(`"${/const MEDIA_STEP_JS: &str = "(.*)";/.exec(src)![1]}"`);

test('A Next that shows late in the media editor is clicked, then Post', async ({ page }) => {
  test.setTimeout(60_000);
  await page.setContent(`
    <div id="composer"><button id="post" disabled>Post</button></div>
    <div id="editor"></div>
    <script>
      window.posted = false;
      document.getElementById('post').onclick = () => { window.posted = true; };
      setTimeout(() => {
        const n = document.createElement('button');
        n.textContent = 'Next';
        n.onclick = () => { document.getElementById('editor').remove(); document.getElementById('post').disabled = false; };
        document.getElementById('editor').appendChild(n);
      }, 10_000);
    </script>`);
  // The publisher's loop: poll every 500 ms; on "post", click Post.
  const seen: string[] = [];
  for (let i = 0; i < 60; i++) {
    const r = await page.evaluate(code => (0, eval)(code), step);
    seen.push(r);
    if (r === 'post') break;
    await page.waitForTimeout(500);
  }
  expect(seen.filter(r => r === 'next')).toHaveLength(1);
  expect(seen[seen.length - 1]).toBe('post');
  expect(seen.filter(r => r === 'wait').length, 'it waited for Next to show').toBeGreaterThan(10);
  await page.evaluate(code => { (0, eval)(code)!.click(); }, js);
  expect(await page.evaluate(() => (window as any).posted)).toBe(true);
  // A disabled Next is not clicked.
  await page.setContent('<button disabled>Next</button><button disabled>Post</button>');
  expect(await page.evaluate(code => (0, eval)(code), step)).toBe('wait');
});
