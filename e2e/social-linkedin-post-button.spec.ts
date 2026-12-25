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

// LinkedIn's editor dropped a file handed over before it listened, and kept
// saying "Select files to begin" while the publisher waited three minutes for
// an upload (queue posts 230 and 261, 2026-12-24). The publisher now hands it
// over again, to each file box in turn, until that screen is gone.
const box = JSON.parse(`"${/const FILE_BOX_JS: &str = "(.*)";/.exec(src)![1]}"`);
const empty = JSON.parse(`"${/const EDITOR_EMPTY_JS: &str = "(.*)";/.exec(src)![1]}"`);
const tries = Number(/const ATTACH_TRIES: usize = (\d+);/.exec(src)![1]);

test('The file is handed over again until the media editor takes it', async ({ page }) => {
  const run = async (html: string) => {
    await page.setContent(html);
    for (let k = 0; k < tries; k++) {
      const n = await page.evaluate(code => (0, eval)(code), box.replace('K', String(k)));
      if (n) await page.setInputFiles('[data-amux-file]', { name: 'v.mp4', mimeType: 'video/mp4', buffer: Buffer.from('x') });
      for (let i = 0; i < 4; i++) {
        if (!await page.evaluate(code => (0, eval)(code), empty)) return k + 1;
        await page.waitForTimeout(100);
      }
    }
    return 0;
  };
  const screen = '<div id="ed"><h2>Select files to begin</h2><button>Upload from computer</button></div>';
  const takes = (id: string) => `document.getElementById('${id}').addEventListener('change', e => { if (e.target.files.length) document.getElementById('ed').remove(); })`;
  // It starts listening late: the first hand-over is dropped.
  expect(await run(`${screen}<input type="file" id="f"><script>setTimeout(() => { ${takes('f')} }, 700)</script>`)).toBeGreaterThan(1);
  // The newest box is not the one that listens.
  expect(await run(`<input type="file" id="real">${screen}<input type="file" id="dead"><script>${takes('real')}</script>`)).toBe(2);
  // Taken at once, and an editor with no such screen, need one hand-over.
  expect(await run(`${screen}<input type="file" id="f"><script>${takes('f')}</script>`)).toBe(1);
  expect(await run('<input type="file" id="f"><div>Uploading</div>')).toBe(1);
  // One that never takes it is given up on.
  expect(await run(`${screen}<input type="file" id="f">`)).toBe(0);
  // A hidden copy of the empty screen does not count.
  await page.setContent(`<div style="display:none">${screen}</div>`);
  expect(await page.evaluate(code => (0, eval)(code), empty)).toBe(false);
});

// Queue post 80 (2026-12-25): the page's own advert, listed beside its posts,
// was new since the click, so it was taken for the post and the post was
// reported as published without its caption.
const link = JSON.parse(`"${/const POST_LINK_JS: &str = "(.*)";/.exec(src)![1]}"`).replace('__HEAD__', JSON.stringify('Most video archives'));

test('the published post is a post, never an advert in the list', async ({ page }) => {
  const ad = '<div data-urn="urn:li:inAppPromotedContent:(urn:li:inAppPromotion:23649,urn:li:organization:1)">Focus on hiring</div>';
  const find = async (html: string, seen: string[] | null) => {
    await page.setContent(html);
    return page.evaluate(([code, s]) => { (window as any).__amuxSeenUrns = s; return (0, eval)(code as string); }, [link, seen] as const);
  };
  const old = '<div data-urn="urn:li:activity:1">An older post</div>', mine = '<div data-urn="urn:li:activity:2">Most video archives are searched</div>';
  expect(await find(ad + old, ['urn:li:activity:1']), 'still processing: keep looking').toBe('');
  expect(await find(ad + mine + old, ['urn:li:activity:1'])).toBe('https://www.linkedin.com/feed/update/urn:li:activity:2/');
  expect(await find(ad + '<div data-urn="urn:li:ugcPost:3">no words</div>' + old, ['urn:li:activity:1']), 'a new one with no caption').toBe('https://www.linkedin.com/feed/update/urn:li:ugcPost:3/');
  expect(await find('<div role="alert"><a href="https://www.linkedin.com/feed/update/urn:li:share:9/">View post</a></div>' + ad, null)).toContain('urn:li:share:9');
});
