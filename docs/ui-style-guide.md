# amux UI components

Open **Settings → Style guide** for interactive examples of the production components.
The gallery uses `app.css` and the real confirmation dialog. Its controls only modify
example state. **Preview next theme** steps through every theme; yours comes back when
the guide closes.

amux has one design system: semantic tokens in `app.css`, the shared components below
that read them, and a theme engine that rewrites the color tokens. A component never
names a color, size, radius, shadow or font; it names a token.

## Shared source

- `crates/amux-dashboard/static/app.css`: theme tokens and component classes.
- `crates/amux-dashboard/static/app.js`: `openStyleGuide`, the existing dialog helpers,
  `_modalLayoutCheck`, and `_uiComponentCheck`.
- `e2e/ui-component-guide.spec.ts`: production rendering, focus, keyboard escape,
  theme restoration, example feedback, and a deliberate contrast failure.
- `scripts/lint-design-tokens.mjs`: the token lint (below), run in CI by
  `e2e/design-tokens.test.mjs`.
- `e2e/themes.spec.ts`: every theme reaches every surface, layout never changes with
  a theme, and the create, preview, import and export flows.

Use the existing classes below. Extend a shared component at its source when a
pattern recurs; do not copy a dialog's HTML/CSS and give it another independent theme.
The toolbar's bell, search and settings are line icons (they were emoji until the owner's
2026-12-22 ask for a more serious look).

The brand sets the defaults: cool blue-gray neutrals, one blue accent (Athena-inspired),
Inter for the interface and IBM Plex Mono for code, Lucide icons. amux
Dark and amux Light are those palettes. Any other theme, built in or uploaded,
sets the ground, surfaces, accent, categorical and terminal colors; text, lines
and status colors (`THEME_KEPT` in app.js) always come from amux's palette for
the theme's base, so Failed reads red and text stays readable in every theme.
Draw an icon with `_icon(name, cls, label)` (Lucide paths in `_LUCIDE`, stroke
in the current color, `.ic-ok`/`.ic-warn`/`.ic-err`/`.ic-dim` for status); a
status gets its own shape: circle-check, circle-alert, octagon-x.

**Quiet by default** (owner, 2026-12-22: "way too colorful and playful, it needs to be
more serious"; measured from Athena's web and Mac apps). `e2e/serious-look.spec.ts` holds it.

- One accent. Everything else is text, dim text and hairlines. A worker's status is
  the one coloured tag (`.status-badge`, owner, 2026-12-22): set `--dot` for the state and
  the dot, word and 10% tint follow. Working green, waiting amber, blocked or limited red,
  background and queued blue, review purple, idle grey.
- A label chip is `--bg-inset` with `--dim` text. No coloured fill per kind. A worker
  card is the exception: its group is an accent pill and its model a cyan tag.
- 600 is the heaviest weight. Capitals only on small section headings and a worker card's
  status, model and Isolated tags.
- Every text colour reads at 4.5:1 or better on `--bg`, `--bg-inset` and `--card`, in both
  themes. Never fade text with `opacity`, and never mix a text colour toward black or white:
  use the token. A tint behind its own colour is 14% at most.
- On a worker card the status, groups and model (`.card-key`) are the strongest thing after the
  name (owner, 2026-12-22). An open card is parts with a rule between: the task, what the worker
  is for, then labelled facts (`dl.card-facts`).
- A closed worker card says who, how it is going and on what. The rest is in the open card.
- No emoji as icons, and no counts on the global tabs.

## Tokens

Defined once, at the top of `app.css` between `── Design tokens ──` and
`── end design tokens ──`. Nothing outside that block writes a literal value.

| Purpose | Tokens | Rule |
| --- | --- | --- |
| Surfaces | `--bg`, `--bg-inset`, `--card`, `--border` | Page, sunken wells, raised surfaces and dividers. Follow the theme. |
| Text | `--text`, `--dim` | Main content and supporting labels. |
| Primary action | `--accent`, `--on-accent` | Always pair these for filled primary buttons. |
| On a status fill | `--on-solid` | Text on a solid green, red or purple fill. |
| Status | `--green`, `--yellow`, `--red`, `--cyan`, `--orange` | Include words or an accessible label; color alone is insufficient. |
| Categorical | `--purple`, `--pink`, plus the status colors | Per-name colors (avatars, worker badges) come from `themeCategorical(hash)`. |
| Terminal and code | `--term-bg`, `--term-text`, `--term-dim`, `--term-accent`, `--term-border`, `--term-green`, `--term-red`, `--term-yellow`, `--term-cyan` | The terminal stays dark in light themes; these are its colors there. xterm.js reads them through `themeColor()`. |
| Shadows and scrims | `--shade`, `--shadow-sm/md/lg/xl` | Elevation by size; a scrim is `color-mix(in srgb, var(--shade) N%, transparent)`. |
| Tints | `color-mix(in srgb, var(--token) N%, transparent)` or `… var(--bg))` | A lighter or darker variant is a mix of tokens, never a new hex. |
| Type | `--fs-4xs` … `--fs-8xl` (0.6 to 3rem), `--font-ui`, `--font-mono` | One scale for every size. `em` and `%` stay relative. |
| Spacing | `--space-0-5` … `--space-20` | A 2px grid: 2, 4, 6, 8, 10, 12, 14, 16, 20, 24, 32, 40, 48, 64, 80 pixels. |
| Corners | `--radius-xs/sm/md/lg/xl/2xl/3xl`, `--radius-pill`, `--radius-round` | 2 to 16 pixels; `--radius-control` (8) and `--radius-dialog` (12) for controls and dialogs. |
| Controls | `--control-height`, `--control-font` | 40 pixels on desktop; 44 pixels and 16-pixel input text at ≤600 pixels. |
| Layer | `--layer-dialog`, `--layer-confirmation` | Standard dialogs cover the app tab strip; confirmation overlays sit above their parent dialog. |
| Focus | `--focus-ring` | Visible focus plus an outline; do not remove keyboard focus indication. |

### Adding a token

Add it to the token block (and to `body.light` when it differs in light mode). A color
token must also be in `THEME_TOKENS` in `app.js`, so a theme can set it:
`e2e/design-tokens.test.mjs` fails on a color token no theme can reach.

## Themes

**Settings → General → Appearance → Theme** picks a theme; **Themes…** opens the
manager. Built in: Amux Dark (the default, which takes Settings → Branding's color as
its accent), Amux Light, GitHub Dark, GitHub Light, GitHub Dark Dimmed, One Dark Pro,
Dracula, Atom One Light, Ayu Dark, Ayu Mirage and Ayu Light.

The manager previews a theme across the whole app (closing it restores yours), uses it,
copies a built-in to edit, creates a theme with a live preview, imports a `.json`
file, exports any theme, and deletes your own. A theme is validated before it can be
saved or used: the schema and version, the base, hex colors, and contrast (text on
the background and surface and terminal text at 4.5:1 or more; secondary text and
accent below 3:1 are warnings). Themes are kept on the device and on the server
(`ui_themes`, `ui_theme` prefs), so another device gets them; a change made offline
is retried until the server has it. Other open pages (split panes, Mac app tabs)
follow a change at once.

A theme sets colors only. Layout, spacing, type and behavior do not change with a
theme; `e2e/themes.spec.ts` compares every element's box under four themes.

### Theme file (schema `amux-theme`, version 1)

```json
{
  "schema": "amux-theme",
  "version": 1,
  "name": "Dracula",
  "base": "dark",
  "colors": {
    "bg": "#282a36", "card": "#21222c", "border": "#44475a",
    "text": "#f8f8f2", "dim": "#8b93b8", "accent": "#bd93f9",
    "green": "#50fa7b", "red": "#ff5555", "yellow": "#f1fa8c"
  }
}
```

`bg`, `card`, `border`, `text`, `dim` and `accent` are required; every other token in
`THEME_TOKENS` is optional and falls back to the base (`dark` or `light`). A dark
theme's terminal uses its own colors unless it names `term*` ones. Keys are camelCase
(`bgInset` for `--bg-inset`). An unknown key is a warning, not an error. A later
version of the schema needs a newer amux.

## Enforcement

`node scripts/lint-design-tokens.mjs` reports, in `app.css`, `app.js`, `index.html`
and `state/feedback.css`:

- a color literal (hex, `rgb()`, `hsl()`) outside the token block and the built-in
  theme palettes;
- a font size, radius or spacing in px/rem instead of a token;
- a font stack instead of `--font-ui` / `--font-mono`;
- a `var(--name)` that nothing defines (with no fallback).

A value that must be literal carries `design-tokens: allow (<reason>)` on its line:
a hex-only consumer (Excel cells, ink saved in drawings, `<input type=color>`, the
browser's `theme-color`), stored data (the brand color), or a program's own
256-color terminal output. `business/` is a separately built bundle and is out of
scope.

Regressions are caught three ways: the lint, the theme spec's probe (every token set
to an unused color; any element that keeps its old color is reported by name), and the
layout comparison across themes.

## Components and states

| Component | Production classes/helpers | Contract |
| --- | --- | --- |
| Primary button | `.btn.primary` | One primary action per group; contrasting text; meaningful verb. |
| Secondary button | `.btn` | Normal action, Cancel, or Close; wraps with its action group. |
| Switch | `.btn` with `role="switch"` and `aria-checked` (`true`, `false`, `mixed`) | A setting that is on or off. Draws a track and knob from `aria-checked` with On/Off beside it; never a filled `.primary` button. |
| Destructive button | `.btn.danger` | Explicit action label; confirmation when real data would be irreversibly affected. |
| Unavailable/loading | `disabled`, `aria-busy="true"` | Prevent dispatch and explain the state. Do not disguise a failed request as loading forever. |
| Press feedback | automatic: `state/feedback.mjs` (`.press-busy`, `.press-done`, `.press-failed`) | Every press whose handler makes a request is busy (disabled, `aria-busy`, a bar on its bottom edge) until it settles, refuses a second press, then shows the outcome; a failure always reaches a toast. Write plain handlers and do not hand-roll busy code. Opt a rapid-repeat control out with `data-repeatable`. Inventory: `docs/ux/button-feedback-audit.md` (`node scripts/button-audit.mjs`). |
| Background work | `runOp()`, `data-op="<kind>:<key>"` (`state/ops.mjs`; `.op-row`) | Work that goes on after the press. Notifications, the bell and any `data-op` element show its progress, Cancel, failure and Retry on every device. Never a poller or a "still running" toast of your own. How to add one: `docs/design/background-operations.md`. |
| Input/select/textarea | `.input`, `.ui-field`, `.ui-help` | Persistent label, consistent border/height/type size; native mobile selectors. |
| Invalid field | `aria-invalid="true"`, `.ui-error` | Explain the correction beside the field; connect it with `aria-describedby`. |
| Status | `.status-badge.active/.waiting/.idle` | Shared semantic treatment with a readable label. A worker shows one of five states from `_workerState`, never a raw status: `docs/reference/worker-states.md`. |
| Where a worker stands | `_standDotHtml(kind)`, `_stageStripHtml(steps, n)`, `_workerJourneyHtml(s)` | The dot says what it is doing; the strip says how far its work has got, for any number of steps. Home rows, worker cards and the worker-details header all draw these. |
| Icon control | Existing glyph + accessible button label | Keep 🔔 and ⚙ in the toolbar. At least 44×44 pixels on mobile. |
| Confirmation | `showConfirm` / `showAlert` / `showPrompt` | Use the established helpers; surface the outcome and preserve an unsent draft on cancellation. |
| Standard dialog | `.modal-overlay > .modal` | Heading and Close, scrollable `.modal-body`, reachable `.modal-footer`. |
| Flat dialog | `.modal-overlay > .modal.amux-modal`, buttons in `.amux-modal-foot` | A title (`h3`), fields and a button row, with no header band. |
| Menu | Existing menu/trigger pair | Anchor to the trigger, fit the viewport, and remain dismissible. |
| Folder listing | `_feCrumbsHtml`, `_feBuildRow`, `_feParentRow`, `_feEmptyRow`, `_feStatusText`; `.fe-breadcrumb`, `.fe-scroll`, `.fe-col-headers`, `.fe-status` | Every folder view (Files, the Split file panel, Home) renders through these, so rows, icons, sort, parent row and status match. Pass `openDir`/`openFile` to `_feBuildRow` for view-specific opening; never build a second table. |

A screen or pane that is loading shows the amux loader, `_amuxLoader()` in `app.js` (`sm` 18px beside text, default 28px for a pane, `lg` 40px for a whole screen), with a few words that say what is loading. A button or a row keeps its small spinner.

### One dialog

`_dialogFrame` in `app.js` puts `.amux-dialog` on every dialog's backdrop and `.amux-dialog-box` on its box,
and adds a Close when the markup has none. `app.css` (DIALOGS AND MENUS) draws the backdrop, ground, border,
corner, title, Close and button row from those two classes and nowhere else. A dialog sets its width and its
contents. The button row is right-aligned with the main action last; a confirm has no Close, its buttons are
the answers. Full-screen places (a file, a card, a node, a video) are listed in `_DIALOG_PLACES` and side
drawers are `.cx-drawer`; both keep their own header.

`scripts/lint-components.mjs` refuses an overlay that styles itself and, in the other scripts, a raw `<dialog>`, `_modalLayoutCheck()` reports a title that
cannot be read on its box, and `e2e/standard-dialog.spec.ts` opens every dialog in light and dark. Add a new
dialog to that list.

Terminal output, source editors, maps, and media have specialized content layouts.
Their surrounding buttons, labels, menus and dialogs follow this contract. Terminal
ANSI content can retain its dark surface in the light theme; that is a content requirement,
not a second general-purpose theme.

### A Settings pane

Every pane, in the browser, on a phone and in the Mac app's Settings window, is the same parts
(`app.css`, SETTINGS PANES): `.settings-title`, then a `.settings-section` per subject holding an
`h3.settings-section-label` and one `.settings-card` of `.settings-row`s. A row is
`.settings-row-text` (a `b` and one `.ui-help` line) and its control. Several controls go in
`.settings-actions`; a field that needs the width makes the row `.settings-stack`. A longer
explanation is a `details.settings-more` under the row, and what few people touch is a
`details.settings-fold`. `e2e/settings-layout.spec.ts` measures it.

### A full-screen detail view on a phone

A view that fills a phone's screen (an email, a card, a file, a schedule, a record drawer) folds its
header the way the worker page does: a grip under the header, dragged up or tapped, swaps it for a slim
bar with the name, Show controls and Close. Add one entry to `_DETAIL_HEADS` in `app.js` (its root, the
last header element, its title, its close) and name what folds in `app.css`, DETAIL HEADERS. A drawer
built as `.cx-drawer-wrap` calls `_detailHeadDrawer(el)`. `e2e/detail-focus-mobile.spec.ts` holds it.

## Verification and diagnostics

Run the guide and existing modal/header regressions on phone and desktop widths,
in both themes. Check loading, empty, long-content, error, disabled, focus, and
keyboard-open states. Confirm actual click/type/dismiss outcomes in the native iOS
Simulator; a dispatched gesture alone does not prove its target received it.

`_uiComponentCheck()` reports `measured`, `n_considered`, and issues for visible shared controls: undersized phone controls, plus contrast
for enabled primary buttons with opaque backgrounds. The dialog observer emits
`ui-component-drift` to `/api/client-debug` when an issue appears. It records identifiers
and counts, never field values. A transparent-background control or a disabled control
is outside that contrast measurement; zero considered is not a full-page contrast audit.
`_modalLayoutCheck()` continues to diagnose clipping, missing dismissal controls, and
selected surface contrast problems.

The gallery is the maintained reference for shared components, not proof that every
historical screen override conforms. Keep surface-specific regression cases when
migrating a custom widget. Use the native modal inventory and retained screenshots to
check the real app rather than relying solely on the gallery.
