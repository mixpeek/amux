# Analytics

What people do on your sites and apps, in the Analytics tab (in Craft until 2026-12-25). The owner
asked on 2026-12-24 for PostHog's job done inside amux.

## What it does

- **Web:** visitors, views, visits, visit length and bounce rate against the period before, with
  pages, sources, devices, browsers and campaigns. A row filters the page.
- **Insights:** trends, funnels, retention, paths, stickiness and lifecycle. Save them, put them on
  dashboards, export CSV.
- **Activity, People and SQL:** single events, everything one person did, and read-only SQL.
- **Feature flags:** groups by property, a percentage, versions and a payload.

## Sending events

`/pub/t/a.js` is a small script with no cookies. PostHog's libraries also work with their host set
to `<amux address>/pub/t`: the capture, batch and flags calls are answered in their format. Session
recordings are dropped.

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
- **A flag that is on changes for a person only.** Workers can ask questions and save charts.
- One question reads at most 500,000 events, and says so when it hits that.
- Events older than the project's limit (730 days unless changed) are dropped.

Log verdicts: `analytics_unknown_key`, `analytics_pruned`, `analytics_failed`.

## Not built

Session replay, heatmaps, surveys, experiments with statistics, cohorts, error tracking, and
importing history from PostHog.
