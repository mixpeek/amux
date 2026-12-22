// Use case 8: a to-do she asks for is a card on her own board, listed as a to-do.
import { test, expect } from '@playwright/test';
import { seed, openHome, ask, reply, until } from './lib';

test('a to-do is a card on her board, listed as a to-do', async ({ page, request }, info) => {
  test.skip(!!process.env.AMUX_INTENT_URL, 'the stand-in helper files the card; a live run is a persona run');
  await seed(request, info);
  const what = `renew the passport ${info.project.name}`;
  await openHome(page);
  await ask(page, `Add ${what} to my to-dos`);
  await reply(page, /added/i);
  const todos = await until(async () => (await (await request.get('/api/intent/todos')).json()).todos || [],
    (v) => v.some((t: { title: string }) => t.title.includes(what)));
  const todo = todos.find((t: { title: string }) => t.title.includes(what));
  expect(todo, 'listed').toBeTruthy();
  const card = await (await request.get('/api/board/' + encodeURIComponent(todo.id))).json();
  expect(card.session || '', 'on her own board, not a helper\'s').toBe('');
  expect(card.owner_type, 'hers, so nothing dispatches it').toBe('human');
  // An old link to the Goals tab lands in Home, and nothing there offers goals.
  await page.goto('/#view=goals');
  await expect(page.locator('#home-view')).toBeVisible({ timeout: 20_000 });
  await expect(page.locator('#home-view')).not.toContainText(/\bgoals?\b|\bideas?\b/i);
});
