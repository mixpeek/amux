# Social in amux: what is first class, what reuses primitives, what workers own

Owner, 2026-12-15: "We need all of our social media connections and scheduling and
posting and analytics to be much more robust ... We removed Buffer a long time ago and we
still don't have Instagram posting, trial reels and regular posts."

Supersedes the "what exists" tables in `social-connectors.md` and `buffer-parity.md`.

## What went wrong

The Instagram publisher has been in the code since 95f8cab30 (feed image, carousel, reel,
and trial reel via `trial_params` since ed022a34e). It never posted, and nothing said so.
Measured 2026-12-15, every link in the chain was broken at once:

| Link | State found | Fixed by |
|---|---|---|
| Instagram token | none stored for any account; @mixpeekai posted 9 times outside amux | browser grant, 12-15 |
| App ID | `INSTAGRAM_APP_ID` held the Facebook App ID, so consent said "Invalid platform app" | correct Instagram app ID; the grant now refuses a Facebook App ID by name |
| Redirect URI | not registered on the Meta app | added under Instagram business login |
| Tester role | Meta app in Development mode and no Instagram testers, so the token was refused on every call | @mixpeekai added and accepted |
| Media host | `AMUX_SOCIAL_MEDIA_BUCKET` unset, so every post was refused before upload | set to `gs://mixpeek-gtm-assets` |
| URL signing | `gcloud storage sign-url` needs pyOpenSSL in gcloud's Python and crashed | signs in-process with the uploader's service-account key |

Each link was "built" and had a unit test. None was exercised against the real platform,
and no check reported the chain as unusable. The status table said `built`. That is the
defect to fix, more than any single link.

## The split

**First class in amux (server code).** Things that must be correct every time, hold
credentials, or talk to a platform API. A worker should never re-implement these.

- **Connections.** Per-account tokens for every platform, browser grants, refresh before
  expiry, re-auth alerts, and the Connectors page listing each account with Connect or
  Reconnect. In place as of 12-15.
- **Publishers.** One per platform over its official API: validation, media staging,
  format conversion, upload, and the uncertain-vs-retry distinction. In place for X,
  LinkedIn, Instagram, YouTube and dev.to.
- **Queue, slots, pacing, retries.** `social_queue`, `social_slots`, `outbound_pace`.
  In place.
- **Metrics.** Per-post windows and per-account daily snapshots. In place.
- **Readiness.** New. A per-account check that proves the whole chain without posting:
  token valid, scopes present, media host signs and serves, and for Instagram a media
  container created and checked to `FINISHED` without `media_publish`. It runs daily and
  before a queued post's slot. A failure is an alert naming the broken link and its
  fix. The status table reads `ready`, `blocked: <link>` or `unmeasured`, never a bare
  `built`.

**Existing primitives.** No new subsystem.

- **Scheduler**: recurring content jobs ("make a reel every weekday", the daily analytics
  read). A `when` gate keeps a quiet day free.
- **Board**: the content pipeline per piece (idea, draft, rendered, queued, posted). The
  board card carries the queue row id.
- **Files**: media and captions live in the repo the content belongs to. The queue points at
  paths.
- **Outbound approvals**: replies and DMs to people. Scheduled brand posts are not held
  (owner, 12-13 and 12-15).

**Workers and markdown.** Judgment that gets better with the model.

- What to post, the caption, the voice, the hook, which video becomes a trial reel.
- Reading analytics and deciding what to change.
- A skill file (`skills/social.md`) that names the CLI verbs and the per-platform rules, so
  every worker posts the same way.

## Build order

1. **Instagram posts for real.** In-process URL signing (this change), the media bucket
   set, and a live posting run on @mixpeekai of a feed image, a reel and a trial reel.
   Then connect the amux Instagram account the same way.
2. **Readiness check** as described above, wired into the Connectors page and the Social
   tab. This is the change that stops this from recurring.
3. **CLI and dashboard reach the features that exist.** `amux social post --files a,b`
   (carousel), `--trial [manual|ss_performance]`, `--story`; a compose sheet in the Social
   tab with the trial-reel switch and approve or reject on held rows.
4. **Media conversion.** PNG and WebP become JPEG and a video is transcoded to
   Instagram's spec before upload, instead of being refused.
5. **Instagram stories**, then **TikTok** (Content Posting API, needs TikTok's app
   audit) and **LinkedIn pages** (Community Management API, needs LinkedIn's approval).
   Both applications are the owner's to file.
