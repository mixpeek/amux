# Wix and Kong, studied for Apps

Asked by the owner on 2026-12-25 (MSG-167429): sign up for both, work out how they work, and
build the page builder into Apps and the API management into the API section of Apps.

## What was looked at, and how

| | Account | Read from | Not used |
|---|---|---|---|
| Wix | Free account, a blank site opened in the editor | The editor's visible controls and public help pages | Its code, private APIs, templates and assets |
| Kong | Konnect trial, no card | The console's first screens and the public plugin and entity reference | Kong's source |

Wix's Developer terms bar reverse engineering its developer tools. Its general terms did not
load in full, so their wording is unchecked. Everything here is written from scratch from
behavior a user can see. Kong Gateway's repository is Apache-2.0.

Limits of the study: the Wix editor refuses windows under 820 px and the browser used here was
narrower, so it was read as a list of controls and not seen at full size. No gateway was
created in Konnect, so its plugin forms were read from the reference.

## Wix: what carries over

| In Wix | In amux |
|---|---|
| A page is a stack of full-width sections | `studio.json`: pages, each a list of sections |
| Each section has its own bar: move up, move down, more | The same bar on the canvas, plus duplicate, add below and delete |
| Click text on the page and type | The same |
| Add Section, by category | 14 section types in four groups |
| Page and section breadcrumb, Layers | The section list, and the panel for the one picked |
| Undo, redo, autosave, Publish | The same; a draft never changes the live page |
| Aria, asked about the picked section | "Ask the worker to change it", which goes to the app's own worker |
| Site colors and text styles | Six themes, four colors, two typefaces, corners |
| CMS collection shown by a repeater | A list section over one of the app's tables |
| Forms keep submissions in a table | A form section that makes its own table |
| Not available under 820 px | Works on a phone |

## Kong: what carries over

| In Kong | In amux |
|---|---|
| Service, Route | A route in `routes.json` with handler `proxy` and its `upstream` |
| Consumer | An API key of the app |
| Plugin on a consumer, route, service or globally; the most specific one runs | A policy for a key on a route, a key, a route, or every route |
| `rate-limiting`, `proxy-cache`, `ip-restriction`, `request-termination`, `request-transformer`, `response-transformer`, `correlation-id` | The same names and jobs, with fewer fields |
| Upstream targets with weights, passive health checks, retries | The same: five failures in a row rest a target for 30 s |
| `RateLimit-*`, `Retry-After`, `X-Cache-Status` | The same headers |
| Analytics | The Logs and Metrics tabs that were there |

Two differences on purpose. A cached answer is kept per caller, because these routes answer
from the signed-in user's rows. Policies fail closed: one that cannot be read refuses the call.

## How they join

A form section makes its table, its route and a rate limit on that route. A list section makes
a route a cache policy can sit on. The app's worker edits the same `studio.json` and
`routes.json` the owner does, through the same calls.

## Left out

- **Free placement and per-width layouts.** Sections adapt by themselves. Dragging anything
  anywhere is what makes a page need fixing at each width.
- **Shops, bookings, members.** Bookings and app users exist in amux already.
- **Encrypted credentials for a proxied service.** A key can only be added by a "Change the
  request" policy, which keeps it as plain text in `routes.json`.
- **Counts that survive a restart, or are shared by several servers.** Limits, cached answers
  and target health are in memory.
- **OpenID Connect, a developer portal, plugins in other languages.**

## Safety rules the code keeps

- A proxied route reaches public addresses only. The owner can name a private `host:port` in
  `AMUX_GATEWAY_PRIVATE_UPSTREAMS` in `server.env`.
- The caller's amux key, sign-in and cookies are never sent to a proxied service.
- A page cannot name amux's own tables (`users`, `api_keys` and the rest) in a list or form.
- Publishing over HTML written by hand needs a yes, and the old page is kept in Versions.

Code: `crates/amux-server/src/api/page_studio.rs`, `page_gateway.rs`,
`crates/amux-dashboard/static/apps-studio.js`, `apps-manage.js`. Proof:
`e2e/apps-studio-gateway.spec.ts` and the tests beside each module.
