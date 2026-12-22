# The page system

One frame and one page pattern for every tab. Owner, 2026-12-22, handing over
`Amux-UI-References` (20 screens from Linear, Paperclip, HubSpot, Inngest, Cursor and
others): "figure out which parts make sense for amux and create a cohesive consistent
[look] ... across every tab every page ... be respectful of themes ... modals, inputs,
screens, icons, spacing, coloring, not being overwhelming, real estate respectfulness,
mobile optimized."

The rules live in one section at the end of `app.css` ("THE PAGE SYSTEM") and use theme
tokens only, so all built-in and saved themes get them. `e2e/page-system.spec.ts` holds
them on every tab at six widths.

## What we took, and from where

| Part | Rule in amux | Reference |
|---|---|---|
| Frame | From 1100px the tabs stand at the side, in the owner's order, with his hidden tabs hidden. It folds to icons. Narrower, they are the row on top. | 01, 02, 12 |
| Page title | The top bar names the page, once. A page draws no second title. | 02, 12, 15 |
| Toolbar | One row, controls one height, the single blue button last. | 12, 17 |
| Filters | Quiet text that fills grey when on. Blue means "do this", never "this is on". | 02, 05, 17 |
| Switches | One tray, the chosen part raised. | 11, 12 |
| Lists | Rows with a hairline between, on the page's own ground. A box is for one thing alone. | 04, 12, 14, 17 |
| Selection | A grey fill and a 2px accent edge. | 01, 04 |
| Numbers | A strip with hairlines, no boxes. | 05 |
| Decisions | Needs input is a queue beside the selected item. One line says what the main button will do. The same question asked many times is one row with a count. | 03, 04, 09, 16 |
| Outputs | The Artifacts tab is named Outputs: everything workers made, findable without knowing which worker made it. | 02 |
| Dialogs and menus | On a phone they rise from the bottom edge with the page still visible. | 19, 20 |
| Status | A coloured tag always has its word. | all |

Worker cards stay cards: the owner chose that layout the same day.

## What we left out

Mascot avatars, gradients, a workflow canvas and an org chart: decoration, or a second way
to see what Groups and Factories already show. A timeline of handoffs (05) and choosing
which step to rerun (06) need run data amux does not keep per step.

## Adding a page

1. Give it a tab label. The top bar takes its title from there.
2. One toolbar row: search, filters, switches, then the one primary button.
3. Rows, unless each thing needs its own picture.
4. Say what is empty and what to do about it in one sentence.
5. Look at it at 360, 390, 768, 1100, 1440 and 1920, in light and dark.
