// Releases: reach the responsible worker from the card (owner, 2026-12-26, MSG-167587: "i want
// the ability to chat or sidecar or terminal with the responsible workers here with default Q to
// send what's the status of message id x"). Each upcoming release card carries Ask, Sidecar and
// Terminal for its worker; Ask opens the send sheet holding "What's the status of MSG-<id>?" with
// the card's cited message, or the inferred one when none is cited. The releases API is a stub.
import { test, expect } from './fixtures';

const NOW = () => Math.floor(Date.now() / 1000);

function release(id: string, subject: string, worker: string, sha: string, extra: Record<string, unknown>) {
  return {
    id, subject, worker, sha, repo: 'acme/reach', state: 'active', stage: 'build', status: 'On track', since: NOW() - 300,
    total_s: 300, estimate: { secs: null, why: 'too few' }, tries: 1, stuck: false, groups: [],
    track: ['queued', 'checked', 'reviewed', 'merging', 'deploying', 'live'].map((name, i) => ({ name, state: i < 4 ? 'done' : i === 4 ? 'active' : 'todo', secs: 30 })),
    stages: [], requests: [], messages: [], ...extra,
  };
}

test('a release card reaches its worker, and Ask prefills the status question with the card\'s message id', async ({ page }) => {
  const inferred = release('land-inferred', 'feat: inferred one', 'rw-cicd', 'aaaaaaaaa1111', {
    messages: [{ id: 'MSG-167443', inferred: true, text: 'please fix the deploy', from: 'owner', to: 'rw-cicd', at: NOW() - 900 }],
  });
  const cited = release('land-cited', 'fix: cited one', 'rw-other', 'bbbbbbbbb2222', {
    requests: ['MSG-4242'], messages: [{ id: 'MSG-4242', text: 'do the thing', from: 'owner', to: 'rw-other', at: NOW() - 600 }],
  });
  const bare = release('land-bare', 'chore: no message', 'rw-bare', 'ccccccccc3333', {});
  await page.route(/\/api\/pipelines\?/, r => r.fulfill({ json: { measured: true, n_considered: 3, truncated: false, lands: [inferred, cited, bare], bottleneck: null } }));
  await page.addInitScript(() => { localStorage.setItem('amux_walkthrough_done', '1'); localStorage.removeItem('amux_pipelines_last'); localStorage.removeItem('amux_pipelines'); });
  await page.goto('/');
  await page.waitForFunction(() => typeof (window as any)._pipeEnter === 'function', { timeout: 20000 });
  const tab = page.locator('#tab-pipelines');
  await tab.scrollIntoViewIfNeeded();
  await tab.click();
  const body = page.locator('#pipelines-body');
  await expect(body.locator('.pipe-relbar h3')).toContainText('Upcoming releases', { timeout: 30_000 });
  const card = (text: string) => body.locator('.pipe-rl[data-land]:not(.pipe-rl-head)', { hasText: text });
  const one = card('feat: inferred one');
  await expect(one).toContainText('No message cited');

  // Three ways to the worker on every card, each inside the screen and big enough to tap.
  const width = page.viewportSize()!.width;
  for (const [how, name] of [['chat', 'Ask rw-cicd for the status'], ['sidecar', 'Open rw-cicd in a sidecar'], ['terminal', 'Open rw-cicd\'s terminal']]) {
    const b = one.locator(`.pipe-reach-b[data-reach="${how}"]`);
    await expect(b).toBeVisible();
    await expect(b).toHaveAttribute('aria-label', name);
    const box = (await b.boundingBox())!;
    expect(box.x + box.width, `${how} fits the screen`).toBeLessThanOrEqual(width);
    expect(box.height, `${how} can be tapped`).toBeGreaterThanOrEqual(width < 700 ? 44 : 32);
  }

  // Ask on the card with only an inferred message: the question names that message, and a beacon says so.
  const beacon = page.waitForRequest(r => r.url().includes('/api/client-debug') && (r.postData() || '').includes('"reach_chat_opened"'));
  await one.locator('.pipe-reach-b[data-reach="chat"]').click();
  const sheet = page.locator('#pipe-send');
  await expect(sheet).toBeVisible();
  await expect(sheet.locator('#pipe-s-worker')).toHaveValue('rw-cicd');
  await expect(sheet.locator('#pipe-s-for')).toHaveValue('status');
  await expect(sheet.locator('#pipe-s-text')).toHaveValue('What\'s the status of MSG-167443?');
  const sent = JSON.parse((await beacon).postData() || '{}');
  expect(sent).toMatchObject({ kind: 'pipelines-reach', action: 'chat', worker: 'rw-cicd', asks: 'message', measured: true });
  // The question is the owner's to edit before it goes.
  await sheet.locator('#pipe-s-text').fill('What\'s the status of MSG-167443? Is it blocked on CI?');
  await expect(sheet.locator('#pipe-s-text')).toHaveValue(/Is it blocked on CI\?$/);
  await page.screenshot({ path: test.info().outputPath('reach-ask.png') });
  await sheet.locator('.modal-close').first().click();
  await expect(sheet).not.toBeVisible();

  // A cited message wins over an inferred one; with neither, the commit is named.
  await card('fix: cited one').locator('.pipe-reach-b[data-reach="chat"]').click();
  await expect(page.locator('#pipe-s-text')).toHaveValue('What\'s the status of MSG-4242?');
  await page.locator('#pipe-send .modal-close').first().click();
  await card('chore: no message').locator('.pipe-reach-b[data-reach="chat"]').click();
  await expect(page.locator('#pipe-s-text')).toHaveValue('What\'s the status of commit ccccccccc?');
  await page.locator('#pipe-send .modal-close').first().click();

  // Terminal for a worker this server does not run says so and beacons it, rather than opening an empty view.
  const missing = page.waitForRequest(r => r.url().includes('/api/client-debug') && (r.postData() || '').includes('"reach_worker_unknown"'));
  await one.locator('.pipe-reach-b[data-reach="terminal"]').click();
  expect(JSON.parse((await missing).postData() || '{}')).toMatchObject({ action: 'terminal', worker: 'rw-cicd' });
  await expect(page.getByText('No worker is named rw-cicd here.')).toBeVisible();
});
