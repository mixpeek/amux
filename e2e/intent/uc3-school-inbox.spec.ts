// Use case 3: "Go through my inbox and find things for my kids' school" produces the items.
import { test, expect } from '@playwright/test';
import { seed, deliveredSends, openHome, ask, reply, noJargon } from './lib';

test('school items found in the inbox', async ({ page, request }, info) => {
  await seed(request, info);
  const sends = await deliveredSends(request);
  await openHome(page);
  await ask(page, "Go through my inbox and find things for my kids' school");
  await reply(page, /permission slip/i);
  await noJargon(page);
  expect(await deliveredSends(request), 'nothing was sent outside').toBe(sends);
});
