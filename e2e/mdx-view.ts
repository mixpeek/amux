// Switch the markdown view the way a person would at this width. A phone
// (600px and below) has the switch as one select in the file header row
// (owner, 2026-12-02: "make the top header on file view one row"); wider
// screens keep the segmented Preview / Edit / Diff / History bar.
import { expect, type Page } from '@playwright/test';

export const mdxNarrow = (page: Page) => (page.viewportSize()?.width || 1280) <= 600;

export async function mdxView(page: Page, m: string) {
  if (mdxNarrow(page)) await page.locator('#mdx-mode-sel').selectOption(m);
  else await page.locator('#mdx-mode [data-m="' + m + '"]').click();
}

export async function expectMdxView(page: Page, m: string) {
  if (mdxNarrow(page)) await expect(page.locator('#mdx-mode-sel')).toHaveValue(m);
  else await expect(page.locator('#mdx-mode [data-m="' + m + '"]')).toHaveClass(/active/);
}
