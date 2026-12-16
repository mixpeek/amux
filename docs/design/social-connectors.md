# Social connectors: every action on every platform, from a worker

Owner, 2026-11-30 (MSG-121175): "I want to be able to do all social media posting
using amux workers. So configure our connectors to support that I want to be able to
do posts, dms, comments, etc. across ig, tiktok, linkedin, twitter, and anything else.
Each connector in amux should also understand how to use the full set of apis so I can
do stuff like analytics to understand performance using the connectors apis. Once its
done and verified tell @social-media."

## What exists today

`/api/social` (api/social.rs) publishes and measures posts:

| Platform | Post | Metrics | Route |
|---|---|---|---|
| YouTube | built | built | `google-youtube` connector (API) |
| dev.to | built | built | `devto` connector (API key) |
| LinkedIn | built | page posts, 14 days | the signed-in `owner` browser profile |
| X | built | none | the signed-in `owner` browser profile |
| Instagram | not built | not built | |
| TikTok | not built | not built | |

There is no comment, reply, DM, like or follow action on any platform, and no
account-level analytics.

## The shape

One verb set, the same on every platform, at `/api/social/{platform}/...` and
`amux social <platform> <verb>`:

| Verb | What it does |
|---|---|
| `post` | publish text, an image or a video (exists as `POST /api/social/posts`) |
| `comment` | comment on a post by URL or id |
| `reply` | reply to a comment or a DM thread |
| `dm` | send a direct message to a person |
| `like`, `follow` | the low-risk actions |
| `inbox` | read DMs and comments on our posts |
| `analytics` | account-level and per-post numbers for a window |
| `api` | any other call to the platform's API with the connector's credential, which the worker never sees |

Each platform has two backends, chosen per call:

1. **API**, when the connector has credentials: reliable, and the only way to read full
   analytics.
2. **Browser**, through the signed-in profile (the route the LinkedIn and X publishers
   already use), when the API is gated or not connected.

The reply says which backend ran.

**Guards.**
- Every outward action (post, comment, reply, DM) goes through the existing approval
  rules: `AMUX_SOCIAL_PUBLIC=1`, and the per-account sign-off for the owner's own profiles.
- Likes, follows and reads run without approval, as `AMUX_CRM_AUTO_ACTIONS` does for CRM
  touches.

**What workers know about each API.** Each connector carries an API guide: the
endpoints, scopes, rate limits and analytics fields for that platform. Workers read it
from `GET /api/connectors/{id}/guide`, so a worker can do anything the platform's API
allows through the `api` verb, without amux wrapping each endpoint.

## Platforms

| Platform | API route | What it needs | Browser fallback |
|---|---|---|---|
| Instagram | Instagram API with Instagram Login: publishing, comments, DMs (Messaging), insights | a Meta developer app; @amux_io as a Business or Creator account; app review for messaging and insights | post, comment, DM |
| Facebook Page | Graph API: publishing, comments, Messenger, page insights | the same Meta app, plus a Page token | post, comment |
| Threads | Threads API: publishing, replies, insights | the same Meta app with Threads scopes | post, reply |
| TikTok | Content Posting API and Display API (videos and their stats). No public comment or DM API | a TikTok developer app; posts stay private until TikTok audits the app | comment, DM |
| X | API v2: posts, replies, DMs, likes, follows, metrics | paid API access (Basic or above) and an app's keys | post, reply, DM, like, follow |
| LinkedIn | Posts API (own profile, self-serve); Community Management API for page posts, comments and page analytics | a LinkedIn app; Community Management access is an application LinkedIn approves. No DM API | DM, comment |
| Bluesky | AT Protocol: everything, free | an app password | not needed |
| Reddit | Reddit API: posts, comments, DMs, free tier | a script app's client id and secret | not needed |
| YouTube | Data API: comments, replies, analytics (exists for uploads and metrics) | the `google-youtube` connector | not needed |

## What needs the owner

The API routes need accounts and keys only the owner can create or pay for:

- a Meta developer app (covers Instagram, Facebook and Threads), with @amux_io moved to a Business account;
- a TikTok developer app;
- X API paid access;
- a LinkedIn developer app, and the Community Management application;
- a Bluesky app password;
- a Reddit script app.

Until each one is connected, that platform runs on the browser backend, so nothing waits
on these.

## Build order

1. Connector rows for every platform: credentials, setup notes and the API guide.
   Expose `GET /api/connectors/{id}/guide` and the `api` pass-through verb.
2. Browser actions on X, LinkedIn, Instagram and TikTok: comment, reply, DM, like and
   follow, each with the same guards as the publishers.
3. API backends as each connector is connected. Bluesky and Reddit come first, since
   they are free and need only a key.
4. Analytics: account-level and per-post on every platform, through the API where
   connected and the browser otherwise, stored like the existing 24h, 72h and 7d
   windows.
5. Verify each verb live on each platform, record the proof in this doc, then tell
   social-media.

## Connecting X, LinkedIn and Instagram by browser grant

The native publishers (api/social_native.rs) read one token per platform from
server.env: `X_ACCESS_TOKEN`, `LINKEDIN_ACCESS_TOKEN`, `INSTAGRAM_ACCESS_TOKEN`, or
`<KEY>_<ACCOUNT>` for a named account. A pasted token still works. The browser grant
(api/social_oauth.rs) is the other way to set the same key, Buffer-style: approve once in
the browser and amux stores the token.

Register these redirect URIs on each provider's app (8824 is the canonical port;
`AMUX_OAUTH_ORIGIN` replaces the origin on a server reached at a domain):

| Platform | Redirect URI | Client keys in server.env |
|---|---|---|
| X | `https://localhost:8824/api/connectors/x/callback` | `X_CLIENT_ID`, `X_CLIENT_SECRET` (confidential client) |
| LinkedIn | `https://localhost:8824/api/connectors/linkedin/callback` | `LINKEDIN_CLIENT_ID`, `LINKEDIN_CLIENT_SECRET` |
| Instagram | `https://localhost:8824/api/connectors/instagram/callback` | `INSTAGRAM_APP_ID`, `INSTAGRAM_APP_SECRET` |

Steps:

1. Set the two client keys (Connectors tab, or `POST /api/connectors/<id>/credentials`).
2. Start the grant: `curl -sk -X POST "$(amux url)/api/connectors/x/auth?account=amux"`.
   Leave out `account` to set the default key. The reply carries `authorize_url`.
3. Open `authorize_url` in the browser signed in to that account and approve.
4. The callback stores the token and shows which keys it wrote. The token itself is
   never shown or returned.

What each grant asks for and stores (`_<ACCOUNT>` is appended when an account is named):

| Platform | Scopes | Stored |
|---|---|---|
| X | `tweet.read tweet.write users.read media.write offline.access`, PKCE S256 | `X_ACCESS_TOKEN`, `X_REFRESH_TOKEN`, `X_TOKEN_EXPIRES_AT` |
| LinkedIn | `openid profile w_member_social`, plus `w_organization_social r_organization_social` when `AMUX_LINKEDIN_ORG_SCOPES=1` | `LINKEDIN_ACCESS_TOKEN`, `LINKEDIN_TOKEN_EXPIRES_AT`, `LINKEDIN_REFRESH_TOKEN` only if LinkedIn returns one |
| Instagram | `instagram_business_basic,instagram_business_content_publish,instagram_business_manage_insights` | `INSTAGRAM_ACCESS_TOKEN` (the 60-day token from the `ig_exchange_token` exchange), `INSTAGRAM_TOKEN_EXPIRES_AT` |

Refresh: before a publish or a metrics read, a granted token close to expiry is
refreshed and written back. X tokens last 2 hours and refresh when under 5 minutes
remain; X rotates the refresh token, and the new one is stored. Instagram refreshes
through `ig_refresh_token` when under 7 days remain. LinkedIn refreshes only when it
issued a refresh token. A pasted token has no expiry key and is never refreshed.

Log verdicts: `social_oauth_started`, `social_oauth_connected`,
`social_oauth_exchange_failed`, `social_oauth_refreshed`, `social_oauth_refresh_failed`.
Tests point the hosts at a fake through `AMUX_X_OAUTH_BASE`, `AMUX_LINKEDIN_OAUTH_BASE`
and `AMUX_INSTAGRAM_OAUTH_BASE`.
