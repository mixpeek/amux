---
description: Read and run amux Analytics for our sites (amux.io, mixpeek.com) and apps - traffic, channels and attribution, what a sequence or social post brought, funnels, heatmaps, recordings, errors, page speed, surveys, feature flags and A/B tests. Use before reaching for PostHog or Google Analytics, and whenever asked what drives sign-ups, how a page or campaign did, or to test a change on a site.
argument-hint: <the question, and which site>
allowed-tools: Bash, Read, Write, Edit
amux-managed: true
---

# Analytics

The request: **$ARGUMENTS**

`amux analytics` lists the sites. `amux analytics help` lists every command. Add `--json` for a whole
answer. The Analytics tab shows the same numbers. How it works: `docs/design/analytics.md`.

## Which command answers it

| Question | Command |
|---|---|
| How is the site doing | `amux analytics web SITE 7` |
| What brings sign-ups or money | `amux analytics channels SITE 30 by=channel` (then `by=campaign`, `by=page`, `model=first`) |
| Did that sequence or post work | `amux analytics reach SITE 30` |
| Where people drop out | `echo '{"kind":"funnel","days":30,"steps":[{"event":"$pageview"},{"event":"signed_up"}]}' \| amux analytics query SITE` |
| Why a page does badly | `errors`, `speed`, `replays SITE with=angry`, then `replay SITE SESSION` |
| Which version won | `amux analytics test SITE KEY` |
| Anything else | `amux analytics sql SITE "SELECT ..."` (only that site's rows; a property: `json_extract(props,'$.plan')`) |

## Rules

- Say the dates, and how many people an answer is from. `partial: true` means it read only part.
- `not_known` goals have no seen visit. Report them; do not spread them over the channels.
- Visits from outreach are "from the link sent to" somebody. It may be a colleague.
- An A/B test is done when each version has the `needed` people, not at the first good number. If
  `split_p` is under 0.001, the test is broken: say so and stop reading it.
- Turning on a flag, test or survey changes what visitors see, and is noted on the charts with your name.
  Put its goal in first.
- Links to our sites in sequences, touches and posts are tracked by themselves. For anywhere else:
  `amux analytics link URL source=podcast medium=referral campaign=NAME`.
- To be told when something stops: a `kind: "shell"` schedule running `amux analytics check SITE EVENT min=1`.
