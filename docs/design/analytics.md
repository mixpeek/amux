# Analytics

What people do on your sites and apps, in the Analytics tab (in Craft until 2026-12-25). The owner
asked on 2026-12-24 for PostHog's job done inside amux.

## What it does

- **Web:** visitors, views, visits, visit length and bounce rate against the period before, with
  pages, sources, devices, browsers and campaigns. A row filters the page.
- **Insights:** trends, funnels, retention, paths, stickiness and lifecycle. Save them, put them on
  dashboards, export CSV.
- **Activity, People and SQL:** single events, everything one person did, and read-only SQL. Its tables hold the chosen site; `main.events` is every site.
- **Heatmaps:** where people click on a page, per screen size, over the live page; angry clicks
  (three quick ones on one spot) and how far people scroll.
- **Channels:** which channel, source, campaign or landing page brings the people who reach a goal,
  with five ways to share the credit. See "Attribution".
- **Outreach and posts:** each sequence and social post beside the visits and goals it brought.
- **A/B tests:** a flag with versions, a goal, and people who reached it after seeing each version.
  The goal can be doing it at all, how many times, or a total such as revenue. It gives the likely
  range, the chance a version is better, and how many people are needed to find the change you care
  about. Other events can be watched so a win does not hide a loss. When people were not split the
  way the flag asked (p < 0.001 from 100 people), it says not to trust the result.
- **Groups:** people who did something, did not, have a property, or are on a list. A group works as a
  filter on any question (`$cohort`) and in a flag's groups. `person.plan` filters or splits by a
  person's property.
- **Recordings, errors, speed and surveys.** See "What the page sends".
- **Notes:** a line on the chart for a launch or a release. A change to a live flag or survey adds one.
- **Its own address:** Settings > Domains, or Setup. The script is then `https://e.example.com/a.js`.
- **Feature flags:** groups by property, a percentage, versions and a payload.

## How it is laid out

After PostHog's own screens (owner, 2026-12-26: "mirror posthog ux"), in amux's colors and icons. A
menu on the left groups the sections; on a narrow screen it is one picker. Every section opens
with its name, one line about it and its main action. Lists are tables you can search. Web analytics
shows each number against the period before, and its chart opens as an insight. The insight editor has
the name and description on top, folding panels on the left and the answer on the right. An event
opens in place. Sections drawn by `analytics-growth.js` get the same title row from `analytics.js`.

## Sending events

`/pub/t/a.js` is a small script with no cookies. PostHog's libraries also work with their host set
to `<amux address>/pub/t`: the capture, batch and flags calls are answered in their format. On a page
that already runs PostHog, `data-mirror="posthog"` takes the events it sends and who it identifies, so
nothing is written twice while both run. It also uses PostHog's id for the browser, so a sign-up that
PostHog hears from an app or a server joins the visit that led to it.

## What the page sends

Page views, clicks and heatmaps, and since 2026-12-26:

- **Errors** (`$exception`, in PostHog's shape), ten a page at most. Two are the same problem when the
  type and the place match; a new build's file name is the same place. One marked fixed is "back" if
  it happens again. Minified code stays minified: source maps are not read.
- **Speed** (`$web_vitals`): judged at the 75th percentile against Google's limits.
- **Angry clicks and clicks that did nothing** (`$rageclick`, `$dead_click`).
- **Recordings**, made with rrweb (MIT), off until a project's `replay` percent is above 0. A visit is in or
  out as a whole. Every input is masked in the browser. `data-amux-off` hides a part of a page and
  `data-amux-mask` its words. A browser that sends Global Privacy Control is never recorded. Kept
  `replay_days` (30), at most 40 MB a visit and `AMUX_REPLAY_MB_DAY` (1024) a day for a project.
- **Surveys** you turn on, shown in the page.
- **Nothing is lost while amux is away.** Up to 200 events wait in the browser and go with the next
  page. Recordings do not wait.
- **One person across your sites.** Opening a link to another of your own sites carries the visitor's id
  in the address for two minutes. `data-domains` names sites that are not subdomains.
- `?amux_ignore=1` on the site once stops counting that browser. Use it for your own visits.

## Attribution

Every page view that came from outside is stamped on arrival with `$channel`, `$source`, `$medium` and
`$campaign`. The channel rules are Google Analytics 4's default channel group, AI Assistant included,
plus **Outbound** for messages amux sent. A page cannot set these itself.

A **goal** is an event with a worth. Credit goes to the visits a person made in the window before it (90
days unless changed). Direct gets credit only when it is all there was. The models are last, first,
linear, decay (halves every quarter of the window) and position (40/20/40). A goal whose person was
never seen arriving is counted as "not known" and never guessed.

**Links are tracked by themselves.** A link to a connected, confirmed site in a sequence step, a direct
touch, a person's own copy or a social post gets `?amx=<token>` when the words are written, so an
approval reads what will be sent (A19). `tracked_links` in amux's database says what the token means: the
touch, the person, the sequence and step, or the post. The address itself names nobody. There is no
redirect and no open pixel. A visit counts when the page's script runs, so mail scanners do not count. A
visit is "from the link sent to" a person and never signs them in, because links get forwarded. It goes
on their CRM timeline as a `visit`, which is not a reply and does not stop a sequence. A link that would
push a post past its platform's limit goes out as written (`social_link_untracked_too_long`).
`AMUX_LINK_TRACKING=0` turns it off. For anywhere else: Links, or `amux analytics link`.

## Workers

`amux analytics help` lists everything the tab does. Workers also run flags, tests and surveys (owner,
2026-12-26: "make sure its all accessible via workers"); each change is logged and noted on the charts
with who made it (`analytics_visitors_see_change`). Deleting a project and changing how long data is kept
are for a person.

An alert is a schedule: `amux analytics check <site> signed_up days=1 min=1` exits 1 outside its limits, so
`kind: "shell"` pages without a model turn (A1).

`POST /api/analytics/{p}/saved` takes `{kind, body}`:

| kind | body |
|---|---|
| goal | `{name, step: {event, filters}, value, value_prop}` |
| cohort | `{name, any, rules: [{kind: did or did_not, step, times, days} or {kind: is, filter: {key, op, value}}], people}` |
| survey | `{name, on, questions: [{kind: rating, choice, many or text, ask, choices, low, high}], path, after, delay, percent, device, wait_days}` |
| flag | `{key, on, groups: [{filters, percent}], variants: [{key, percent}], payload, test: {goal, more, mde}}` |
| note | `{at, text}` |

## History from PostHog

`scripts/analytics-import-posthog.py --posthog <id> --key amx_... --days 90`. Each event keeps its PostHog
uuid, so running it again adds nothing twice. With `--hours 3 --not-host <site>` on a schedule it brings
what the site's own snippet does not see: sign-ups in an app, and payments from a server. An app that
holds customers' sessions and keys gets its events this way rather than by loading `a.js`.

## Apps are counted by themselves

Every HTML app has a project of its own, made when Analytics is opened or the app is first visited
(`analytics_app_added`). Its public page gets the script as `amuxAnalytics`, because `window.amux` is
the app's own database there: `amuxAnalytics.capture('photo_sent')`. Events go to the app's own
address, `<app>/_amux/t/`, so they arrive on its domain and through a server's sign-in, and only for
that app's key. Views inside amux are not counted. An app's Settings turns counting off.

## Connecting a website

A project can name its website (`POST /api/analytics/sites`: `site`, and optionally `name` and
`repo`). "Check my site" reads the home page and looks for this project's own key in the snippet, or
in `/.well-known/amux-site.txt` when a tag manager adds the snippet later. Once it is found, events
from other websites' pages are refused (`analytics_other_site`). Events with no `Origin`, from a
server or an app, are still taken, so this does not stop somebody who forges the header. The repo is
kept for the pipeline; analytics does not read it.

## Around a release

`GET /api/analytics/release?key=<project key>&at=<time>&minutes=60` gives events, views and visitors
`after` a release, the same length of time `before` it, and `week_before`. While the window is open
(`complete: false`) all three are cut to the time that has passed. `measured: false` means nothing
was being counted yet. `errors` is null unless the project reports `$exception`.

The script sends a page's own errors: the message, the file and the line, five a page at most. `data-errors="off"` on the
script turns it off. Everything a person does after a flag is read carries `$feature/<flag>`, PostHog's name for it, so
`&flag=<key>` adds `by_version`: people, views, errors and people who met one, for each version. Someone shown two versions
counts in neither.

## Shared links are counted too

A shared file or folder, and an app that runs its own server (`amux publish <port>`), get the same
script in every whole HTML page they send, in a project named `link:<first name>`, so a rename keeps
the numbers. Left alone: HTML fragments, pages over 4 MB, compressed answers and a page that already
has the script. A person turns it off in Apps, or with `{"analytics": false}` on the link.

Under `/pub/<id>/` a page has no storage (its origin is opaque), so somebody who comes back counts as
a new visitor there. On a domain or origin of its own, they count as the same one.

## Rules

- **Its own file**, `~/.amux/analytics.db`, so a busy site never waits on amux's database.
- **The project key can only add events** and read flag values. It is in every page's source.
- **An event sent twice is kept once** (by `uuid`). A sender's wrong clock is corrected by `sent_at`.
- **Signing in joins** what that browser did before to the person.
- **A rollout only adds people** as its percentage rises: a person's place is a hash of the flag and
  their id.
- **Asking for a version is seeing it.** `amux.flag()` records it once a page, so ask only where the
  version shows. Someone who saw two versions counts in neither.
- **The heatmap frames only a web page that is not amux's.** Its address comes from events, which
  anyone can send.
- **What destroys data is for a person.** Everything else a worker can do too.
- One question reads at most 500,000 events, and says so when it hits that.
- Events older than the project's limit (730 days unless changed) are dropped.

Log verdicts: `analytics_unknown_key`, `analytics_pruned`, `analytics_failed`, `analytics_links_tagged`,
`analytics_links_untagged`, `analytics_replay_full`, `analytics_visitors_see_change`.

## Not built

Source maps for errors, Google Ads and Search Console imports, revenue read from Stripe, and
sequential testing.
