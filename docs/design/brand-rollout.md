# Brand rollout: amux.io and the app (2026-12-12)

The system is on [amux.io/brand](https://amux.io/brand/), with the working proposal in
`docs/design/brand-proposal/index.html`: graphite neutrals, one teal signal (#14FFEC dark,
#0D7377 light), IBM Plex Sans and Plex Mono, Lucide icons, the dot wordmark.

## amux.io (site/, landed 51dbf328a)

Every page was catalogued and checked. 496 HTML files: 27 are redirects, 469 render.

| Section | Pages |
| --- | --- |
| guides | 133 |
| compare | 92 |
| for | 46 |
| blog | 44 |
| demos | 44 |
| glossary | 29 |
| solutions | 24 |
| use-cases | 22 |
| features, lists | 7 each |
| start | 4 |
| one page each: home, brand, concierge, pricing, docs, cloud, press, security, privacy, terms, faq, changelog, release-notes, problems, own-your-data, walkthrough, tools | 17 |

How each page was checked: a Playwright crawl of all 469, dark and light at 1280px and dark
at iPhone width (1,407 loads). Final run:

| Check | Result |
| --- | --- |
| Body and h1 in IBM Plex Sans | 469 / 469 in every mode |
| Text contrast (WCAG, against the real background) | 0 failures over about 91,500 text elements per mode |
| Horizontal overflow at 375px | 0 pages |
| Missing files | 0 |
| Console errors | only /start/welcome and /start/delete, which ask the checkout API for a session that does not exist locally |
| Emoji in page text | only inside one release note's text (changelog, release-notes) |
| Header and footer drift (`node scripts/site-header.mjs`) | 0 of 496 |

Left as they are, on purpose:

- Seven pages draw comparison charts with their own series colors (amber, purple, orange):
  changelog, debug-ai-coding-agents, agent-fleet-operations, best-ai-model-for-coding-2026,
  agent-config-files-compared, ai-agent-memory-management, claude-code-hooks-cookbook. A chart
  needs distinct hues and these are neither status nor action colors.
- Glyphs that are content: Claude Code's `❯` prompt and symbols inside code samples.

Still to do:

- The homepage's product screenshots and videos show the old app colors. Re-capture them now
  that the app has moved.
- The 461 social cards in `site/og/` are PNGs in the old palette (`scripts/og-cards.py`).
- `tests/site-funnel.e2e.mjs` fails three checks and times out on a "Board" filter button that
  is now "Board & schedule". The same happens on origin/main before this change.

## The app (dashboard, Mac, iPhone)

| Surface | What changed | Checked by |
| --- | --- | --- |
| Theme engine (`app.js`) | amux Dark / amux Light are the brand palettes. Every other theme sets ground, surfaces, accent, categorical and terminal colors; amux keeps text, lines and status (`THEME_KEPT`). Missing tokens fall back to amux, not GitHub. | `e2e/themes.spec.ts` (new: kept colors), `e2e/design-tokens.test.mjs` |
| Uploaded themes | The editor does not offer kept fields; an import that sets them is told they are not used | themes.spec.ts editor and import tests |
| Branding color | Overrides the accent only when someone set it, never --green | code review in the land gate |
| Type | Plex Sans default; Plex Mono bundled for code and terminals | `e2e/ui-font.spec.ts` |
| Icons | `_icon()` (Lucide) for status dots: connection, outbox, dictation, debug | screenshots |
| App icon | assets/, dashboard favicon and PWA, iOS 1024, Mac .icns (built from assets/icon-512.png) | rendered and viewed |
| Mac app | connect page, window and settings colors | `desktop/build-desktop.sh` compiled (not installed) |
| iPhone app | backgrounds, AccentColor asset | `swiftc -parse`; dashboard at iPhone width in ios-safari e2e |

Theme, font, component-guide and modal specs pass on desktop, mobile and ios-safari (60/60).

Left as they are, on purpose: the toolbar symbols, which are the owner's (`docs/ui-style-guide.md`),
and terminal glyphs the code matches against Claude Code's output.

Still to do: about 219 other emoji in app.js and index.html, for example file-type marks, mail
folder labels, command-palette marks and button labels such as "⬇ Download". Move each one to
`_icon()` where it is not a toolbar symbol. The iPhone app needs a signed build to see the new
icon on a device.
