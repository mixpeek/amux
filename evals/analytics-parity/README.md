# Does amux Analytics count what PostHog and Google Analytics count?

amux.io and mixpeek.com already report to PostHog, and mixpeek.com to Google
Analytics. So each number amux shows for them has a second opinion.

    python3 evals/analytics-parity/run.py --mode maths --from 2026-12-18 --to 2026-12-24
    python3 evals/analytics-parity/run.py --mode live      # yesterday
    python3 evals/analytics-parity/run.py --check          # the scorer alone, no network

- **maths** counts the same events twice, once in amux and once in PostHog. The
  events are a frozen copy in a project of their own ("Parity eval"), so they
  never mix with the sites' own numbers. A gap is an error in amux's arithmetic.
- **live** compares what each tool collected for itself on finished days.

It scores visitors, views, visits, visit length, bounce rate, and the ten largest
pages, countries, devices and browsers. The limits are in `run.py` and were set
before the first run. A reference that cannot be read is `NOT COMPARED` and the
verdict is `parity_incomplete`, never a pass. Results with real traffic numbers go to
`~/.amux/evals/analytics-parity/`, outside this public repository.

Keys: `POSTHOG_PERSONAL_API_KEY`, and for Google `GA4_PROPERTY_MIXPEEK_COM` (the
numeric property) with a gcloud account that may read it, `GA4_SERVICE_ACCOUNT`.

## maths, the week of 2026-12-18, before the fix it led to

| amux against PostHog | amux.io | mixpeek.com | Limit |
|---|---|---|---|
| Visitors, views | 0% | 0% | 1% |
| Pages, countries, devices, browsers | 0% on all 28 | 0% on all 29 | 5% |
| Visits | +10.7% | +2.7% | 1% |
| Visit length | -31.2% | -18.8% | 10% |
| Bounce rate | +14.8 points | +4.9 points | 3 points |

Three causes, all in `headline()`: a session that only left a page counted as a
visit, a visit's length ignored everything except page views and leaves, and a
click did not stop a visit from being a bounce.

## The same week after the fix, on the running server (build c570f45111a7, 2026-12-27)

`parity_pass`: all 33 numbers for amux.io and all 34 for mixpeek.com are inside their limits.

| amux against PostHog | amux.io | mixpeek.com | Limit |
|---|---|---|---|
| Visitors, views, visits | 0% | 0% | 1% |
| Visit length | 0.0% | -3.4% | 10% |
| Bounce rate | +0.6 points | +0.7 points | 3 points |

## What it does not show

- amux's snippet takes the events the page already sends PostHog, so in live mode
  agreement with PostHog proves delivery. Google is the independent check of
  collection, and it covers mixpeek.com only: amux.io has no Google tag.
- Google estimates visitors who declined its cookies and drops known bots, so its
  limits are wider, and a gap inside them is not evidence that either is right.
- Funnels, retention, attribution, experiments and heatmaps are not scored.
