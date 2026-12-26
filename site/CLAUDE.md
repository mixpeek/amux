<!-- rules: parent=../CLAUDE.md owner=amux-homepage enforces=A4,A8 -->
# site

amux.io, served as static files. `scripts/site-header.mjs` keeps every page's header, footer and figure
in step: run it with `--fix` after adding or copying a page.

## Every figure is an animated vector people can play with (A8)

The owner's rule, 2026-12-26, for the homepage, guides, comparisons, solutions, Concierge and every
other page:

- **A figure is a scene**, `<figure class="vx" data-scene="..." data-topic="...">`. Never build a
  picture of the product out of HTML boxes, and never ship a still where a scene can go. Screen
  recordings of the real product stay videos. The one exception is the small working amux in the
  homepage hero (`site/home/mini.js`, asked for by the owner the same day): it is an app people use, so it
  is HTML. It runs only in the browser, says its workers are simulated, and sends nothing anywhere.
- **It is drawn in an amux Craft app.** The scenes are VectorCraft documents in `assets/scenes/`, each
  with a wide and a phone artboard. `node assets/scenes/draw.mjs` draws and exports them;
  `--export` keeps edits made by hand in VectorCraft. Do not hand-edit `site/ix/art/`.
- **It moves and it answers.** A scene plays once by itself, then a visitor can drag, tap or swipe it,
  use the arrow keys, and press Replay. The caption says what to try. It honors reduced motion.
- **It works on a phone.** The phone artboard is its own layout with text of 10px or more. Only the
  part being dragged stops the page from scrolling.
- **It fits the page.** `scripts/site-scenes.mjs` picks a scene and topic from the page's address, and
  `--fix` places it after the opening answer. To choose your own, put `figure(scene, topic)` from that
  file in the page and it is left alone. Words live in `site/ix/topics.js`, are made up, and never name
  a customer.
- **A comparison page never uses `versus`.** Beside another product's name it reads as a claim about it.

A new scene needs an entry in `draw.mjs`, `scenes.js` and `site-scenes.mjs`. After changing art, words
or behavior, bump `SCENE_V` in `scripts/site-scenes.mjs` and run `--fix`, or the CDN serves the old file.

## Proof (A4)

`node --test tests/site-header.test.mjs` (it runs `tests/site-scenes.test.mjs` too) fails a page without a figure, a
scene with no art, and art missing a part the player moves. Then open the page at 390px and 1280px and
play it.
