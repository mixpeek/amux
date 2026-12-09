// A tap on any button presses it (owner, 2026-12-07: "iOS app is occasionally
// buggy with pressing buttons"). iOS drops the click of a tap that races a
// re-render, so app.js clicks a button whose still, short tap got no click
// within 450ms, and logs a `tap-recovered` beacon each time.
//
// The touches are dispatched in the page (a dropped click cannot be produced
// on purpose through the browser's own tap), against the real dashboard and
// its real rescue code. Every case asserts the press count, which is the
// thing the owner sees.
import { test, expect, Page } from './fixtures';

async function setup(page: Page) {
  const beacons: any[] = [];
  page.on('request', r => {
    if (!r.url().includes('/api/client-debug') || r.method() !== 'POST') return;
    try { const d = JSON.parse(r.postData() || '{}'); if (d.kind === 'tap-recovered') beacons.push(d); } catch { /* not json */ }
  });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any).showToast === 'function');
  await page.evaluate(() => {
    const w = window as any;
    w.__presses = 0;
    w.__press = () => { w.__presses++; };
    const box = document.createElement('div');
    box.id = 'tap-rescue-box';
    box.style.cssText = 'position:fixed;left:20px;top:200px;z-index:99999;';
    box.innerHTML = '<button id="tr-btn" onclick="__press()" style="width:120px;height:48px">Press</button>';
    document.body.appendChild(box);
    // A touch the way WebKit delivers one, minus the click iOS may drop.
    w.__touch = (type: string, el: Element, x: number, y: number, prevent = false) => {
      const ev = new Event(type, { bubbles: true, cancelable: true });
      const pt = [{ clientX: x, clientY: y, target: el }];
      Object.defineProperty(ev, 'touches', { value: type === 'touchend' ? [] : pt });
      Object.defineProperty(ev, 'changedTouches', { value: pt });
      if (prevent) el.addEventListener(type, e => e.preventDefault(), { once: true });
      el.dispatchEvent(ev);
    };
  });
  return beacons;
}

const center = async (page: Page, sel: string) => page.locator(sel).evaluate(el => { const r = el.getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]; });

test('a tap whose click iOS dropped still presses the button, once', async ({ page }) => {
  const beacons = await setup(page);
  const touch = await page.evaluate(() => 'ontouchstart' in window);
  if (!touch) {
    // No touch screen: nothing is installed, and a click is a click.
    await page.locator('#tr-btn').click();
    await expect.poll(() => page.evaluate(() => (window as any).__presses)).toBe(1);
    expect(beacons).toEqual([]);
    return;
  }
  const [x, y] = await center(page, '#tr-btn');
  const tap = (opts: { prevent?: boolean } = {}) => page.evaluate(([x, y, prevent]) => {
    const w = window as any, el = document.getElementById('tr-btn')!;
    w.__touch('touchstart', el, x, y); w.__touch('touchend', el, x, y, prevent);
  }, [x, y, !!opts.prevent] as const);
  const presses = () => page.evaluate(() => (window as any).__presses);

  // 1. The click never came: the rescue presses it, and says so.
  await tap();
  await expect.poll(presses).toBe(1);
  await expect.poll(() => beacons.filter(b => b.verdict === 'tap_recovered').length).toBe(1);
  expect(beacons[0].target).toContain('tr-btn');

  // 1b. Tapping again right after a rescue presses again: the swallow
  // window for the rescued tap's late click ends at the next touch.
  // (A trusted click is needed for the swallow path, so this goes through
  // the browser's own tap.)
  await page.locator('#tr-btn').tap();
  await expect.poll(presses).toBe(2);

  // 2. The click came: no second press.
  await page.waitForTimeout(1100);
  await page.evaluate(([x, y]) => {
    const w = window as any, el = document.getElementById('tr-btn')!;
    w.__touch('touchstart', el, x, y); w.__touch('touchend', el, x, y); (el as HTMLButtonElement).click();
  }, [x, y] as const);
  await page.waitForTimeout(700);
  expect(await presses()).toBe(3);

  // 3. A handler took the touch (preventDefault): the rescue stays out.
  await tap({ prevent: true });
  await page.waitForTimeout(700);
  expect(await presses()).toBe(3);

  // 4. A tap that stopped a fling presses nothing...
  await page.evaluate(([x, y]) => {
    const w = window as any, b = document.body;
    w.__touch('touchstart', b, x, y + 200); w.__touch('touchmove', b, x, y + 60); w.__touch('touchend', b, x, y + 60);
    document.dispatchEvent(new Event('scroll'));
  }, [x, y] as const);
  await tap();
  await page.waitForTimeout(700);
  expect(await presses()).toBe(3);

  // ...but a scroll the page made itself (the peek following a streaming
  // worker) does not cost the tap.
  await page.waitForTimeout(3100);
  await page.evaluate(() => document.dispatchEvent(new Event('scroll')));
  await tap();
  await expect.poll(presses).toBe(4);

  // 5. A re-render replaced the button mid-tap: its replacement is pressed.
  await page.waitForTimeout(1100);
  await page.evaluate(([x, y]) => {
    const w = window as any, old = document.getElementById('tr-btn')!;
    w.__touch('touchstart', old, x, y);
    document.getElementById('tap-rescue-box')!.innerHTML = '<button id="tr-btn" onclick="__press()" style="width:120px;height:48px">Press</button>';
    w.__touch('touchend', old, x, y);
  }, [x, y] as const);
  await expect.poll(presses).toBe(5);
  await expect.poll(() => beacons.filter(b => b.verdict === 'tap_recovered' && b.detached === true).length).toBe(1);

  // 6. A button known by neither handler nor id is not swapped for whatever is under the finger.
  await page.evaluate(([x, y]) => {
    const w = window as any, box = document.getElementById('tap-rescue-box')!;
    box.innerHTML = '<button style="width:120px;height:48px">Anon</button>';
    const anon = box.querySelector('button')!;
    w.__touch('touchstart', anon, x, y);
    box.innerHTML = '<button id="tr-btn" onclick="__press()" style="width:120px;height:48px">Press</button>';
    w.__touch('touchend', anon, x, y);
  }, [x, y] as const);
  await page.waitForTimeout(700);
  expect(await presses()).toBe(5);
  await expect.poll(() => beacons.filter(b => b.verdict === 'tap_lost_target_gone').length).toBe(1);
});
