import {test,expect} from '../fixtures';
import {boot,checkpoint} from './evidence';
test('LC-BOARD-HEADER: a hidden Verified column opens and its header stays readable on a phone',async({page},info)=>{
 await page.setViewportSize({width:375,height:812});await boot(page);await page.locator('#tab-board').click();
 await page.locator('.board-hidden-col[data-col="verified"] .btn').click();
 const col=page.locator('#board-view .board-col[data-col="verified"]');
 // A live board re-renders when another spec on the shared server adds a card,
 // which can detach the column between locating and scrolling it. Retry the scroll.
 await expect(async()=>{await col.scrollIntoViewIfNeeded({timeout:2000});}).toPass({timeout:15000});
 const label=col.locator('.board-col-label'),count=col.locator('.col-count');
 await expect(label).toHaveText(/verified/i);await expect(count).toHaveText(/^\d+$/);
 for(const item of [label,count]) {
  await expect(item).toBeVisible();expect(await item.evaluate(el=>el.scrollWidth<=el.clientWidth+1&&el.scrollHeight<=el.clientHeight+1)).toBe(true);
 }
 const bounds=await col.locator('.board-col-header').boundingBox();
 for(const item of [label,count,col.locator('.col-more-btn').first(),col.locator('.col-more-btn').last()]) {
  const b=await item.boundingBox();expect(b!.x).toBeGreaterThanOrEqual(bounds!.x-1);expect(b!.x+b!.width).toBeLessThanOrEqual(bounds!.x+bounds!.width+1);
 }
 await checkpoint(page,info,'verified-header-phone');
});

// scratch
