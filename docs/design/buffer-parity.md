# Buffer in amux

Owner, 2026-12-02 (MSG-124405): "build the functionality that we have in
buffer ... posting across x, linkedin, instagram, YouTube ... via amux
primitives (schedule, connectors, etc.) using their native APIs inclusive of IG
reels. Test it e2e using amux socials ... for every social account type."

## What is built (on main)

| Buffer feature | amux | Where |
|---|---|---|
| Schedule a post to several networks | `POST /api/social/posts {platforms, scheduled_at}`, one group, each draft on an approval card, published by the social-publish job | `api/social_publish.rs` |
| Posting schedule ("queue") per account | weekly slots per platform and account; `scheduled_at: "next"` takes the next free slot | `api/social_slots.rs`, f8573e0c5 |
| Queue view | dashboard Social tab: posts by day, reschedule, cancel, filters, slots editor; one row of controls at 375px | `app.js` (`_sq*`), f8573e0c5 |
| Analytics | 24h/72h/7d metrics windows per post; `GET /api/social/analytics` totals per account | `api/social.rs`, f8573e0c5 |
| X | native API v2: text, up to 4 images or one video (chunked v2 upload), metrics; browser fallback without a token | `api/social_native.rs`, 26c5aecd9 |
| LinkedIn | Posts API as the member or the company page, image and video uploads, social-actions metrics; browser fallback | `api/social_native.rs` |
| Instagram | Instagram API with Instagram Login: image, carousel, Reels (container, poll FINISHED, publish), insights | `api/social_native.rs` |
| YouTube | Data API upload (video and Short), metrics | `api/social.rs` (google-youtube connector) |
| Connect an account | browser OAuth grant per account: `POST /api/connectors/{x,linkedin,instagram}/auth?account=<name>`, tokens refreshed before use | `api/social_oauth.rs`, 26c5aecd9 |

Nothing goes public unless `AMUX_SOCIAL_PUBLIC=1`; every scheduled post is held
on an approval card first.

## Developer apps (set up 2026-12-02 in the owner's Chrome)

- X: developer account on @ethansteininger, app `amux` (pay-per-use plan),
  OAuth 2.0 confidential client, read and write. Keys in `server.env`
  (`X_CLIENT_ID`, `X_CLIENT_SECRET`, `X_CONSUMER_KEY`, `X_CONSUMER_SECRET`,
  `X_BEARER_TOKEN`). Redirect `https://localhost:8824/api/connectors/x/callback`.
- LinkedIn: app `amux` (266804922), verified for the amux page, Share on
  LinkedIn + Sign In with OpenID Connect; `LINKEDIN_CLIENT_ID` and
  `LINKEDIN_CLIENT_SECRET` in `server.env`. App `amux pages` (266813826),
  verified, for the Community Management API (page posts), which LinkedIn
  grants only on an app with no other product; its request needs a business
  email check (hello@amux.io).
- Instagram: Meta app not created yet (needs the owner's Facebook sign-in).

## Live e2e on amux's accounts

| Type | Status |
|---|---|
| X text, image, video (@amux_io) | waiting: X API credits and @amux_io in the owner's Chrome |
| LinkedIn page (amux) | waiting: Community Management approval. The owner chose page only, no test on a personal profile |
| Instagram image, carousel, Reel (@amux_io) | waiting: Meta app (owner's Facebook sign-in) |
| YouTube video and Short (amux channel) | waiting: hello@amux.io re-auth |

Each test goes through the queue at a scheduled time, is read back through the
API with its link recorded here, and the test post is deleted after the
read-back.
