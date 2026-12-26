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
that app's key. Views inside amux are not counted. An app's Settings turns counting off. An app that
runs its own server (`amux publish <port>`) adds the script itself.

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
