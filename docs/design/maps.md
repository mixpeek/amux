# Maps: the tab, and what it took from Google Maps

2026-12-26. The owner: "Reverse engineer Google Maps and refactor amux maps accordingly
adhere to amux-platform and vision.md" (MSG-168788). Pins and their storage: `map-pins.md`.
Location history: `location-history.md`.

## What Google Maps does

Seen signed out in a browser at 1280x800 and at phone size on 2026-12-26. Only the public page was
used: its layout, controls and addresses. No private Google endpoint was read or is called.

| Google Maps | amux before | amux now |
|---|---|---|
| One search box over the panel | Two: one for pins, one for places | One. Typing filters what you saved; Enter searches the map |
| A 400 px panel shows one thing: results, a place or directions | Pop-ups on the map and an editor dialog | The same, plus saved places and location history |
| Category chips over the map | None | Nine categories |
| Results as a list with matching markers, filters, "Search this area" | A dropdown of six | The same. Filters run on what came back |
| A place: photo, rating, Directions, Save, Nearby, Share, then facts | A small pop-up | The same, with your status, stars, groups, notes and visits |
| Save asks which list | Saved with no status | Want to go, Favorite, Been, or no status |
| Directions by mode, with alternatives and steps | None | Drive, walk and bike. Transit and live traffic link to Google Maps |
| Layers button on the map | A select in a bottom toolbar | The same button. The toolbar is gone |
| The address names the place or search, so Back and links work | Neither | `&at=` through `_navSubs.map` |
| The last view is remembered | Only with Save View | Per device. The saved view is for new devices |

The right-click menu (coordinates, directions from and to, what is here, nearby, measure) follows
Google's from general knowledge: the menu did not open in the automated browser. On the phone the panel is
a sheet with three heights, as in Google's phone app; the phone web page was what was looked at.

## How it is built

- **Its own module.** `static/map.js` and `map.css` load when the tab first opens, through the shared
  `_lazyLib`. `app.js` keeps only `_mapEnter` and the address hook. This is the platform plan's "one module per
  surface, loaded when opened, on the same public API apps use".
- **One API.** Search, photos, address lookup and directions are `api/map_geo.rs` under `/api/map`. The page,
  `amux map search`, `amux map route` and any worker call the same routes (A15).
- **The Google key stays on the server** (A22). `GET /api/map` used to send it to every browser, and photo
  addresses carried it. `/api/map/photo` now answers with the picture's own short-lived address.
- **Artifacts.** Pins are not artifacts yet: the shared `authorize` and table store have not landed. When
  they do, pins become a table and a saved list a view of it (A18). Nothing here adds a second grant system.

## What costs money

Google bills place search and photos.

- Typing no longer searches by itself unless nothing saved matches, and then once after a pause.
- The map picture beside each search result (one billed image per row) is gone.
- A search asks only for fields in the tier it was already in. A test refuses the dearer ones.
- Saving a result keeps its hours, phone and Google link, so it needs no later lookup.

Address lookup (Nominatim) and directions (OSRM run by FOSSGIS) are free. The routing host allows one
request a second, and the server keeps to that. `AMUX_ROUTING_BASE` points at another OSRM server.

**Privacy.** Directions send the two ends to the routing host, only when someone asks for directions. The
server log has counts and verdicts, never a coordinate or a search. Your own position is left out of the address bar.

## Tests

`map_geo.rs` unit tests, and `e2e/map-surface.spec.ts` on desktop, mobile and iOS Safari with every outside
answer faked.
