# Social app reviews: what each audit needs

Ask from social-media, 2026-12-03: prepare the review packets that gate public
posting on TikTok, YouTube and Meta. Each review takes about a week a round, so
the submissions are the long pole. Companion to `buffer-parity.md`.

## What every packet shares

| Item | Value | State |
|---|---|---|
| Privacy policy | https://amux.io/privacy | live, but has no section on social connectors yet (draft below) |
| Terms | https://amux.io/terms | live |
| App icon | `site/icon-512.png` (the icon amux.io serves as `/icon.png` and `/icon.svg`) | use this file for every app, so the icon matches the site |
| Data deletion URL (Meta) | https://amux.io/privacy#social-connectors | needs the draft section below |
| Screen recording | one per platform: connect, pick account, post, see it live | needs a working grant on each platform first |

## Per platform

**Meta (Instagram, plus Facebook Page reels from the same app).** Permissions:
`instagram_business_basic`, `instagram_business_content_publish`,
`instagram_business_manage_insights`. Meta rejected screenshot montages for
the peer team: the recording must be one continuous capture. State: the app is
not created yet (the create step waits on the owner's Facebook password).

**YouTube (Google API audit).** Until the audit passes, uploads from the
project are locked private (`social.rs` already notes this on each post).
Needs: the OAuth consent screen verified for `youtube.upload` and
`youtube.readonly`, the privacy policy linking Google's policy and the YouTube
Terms, and a recording. State: hello@amux.io needs re-auth.

**TikTok (Content Posting API, Direct Post, public).** No TikTok developer app
and no TikTok publisher in amux yet. The API cannot attach music, so posts
built on a trending sound stay manual. TikTok rejected the peer team once over
an icon that did not match the site.

## Recording script (same for every platform)

1. Dashboard, Connectors tab: click Connect on the platform, approve in the
   platform's own consent screen, come back to the connected state.
2. Social tab: new post, pick the connected account, attach the media, post now.
3. Open the returned permalink and show the post live on the platform.
4. Social tab: show the post's metrics row (Meta and Google both ask to see
   each requested permission used).

## Draft privacy section (owner publishes)

Not live. amux.io is public, so this goes up only after the owner reads it.

> ### Social connectors
>
> When you connect X, LinkedIn, Instagram, TikTok or YouTube to your amux
> server, the access token the platform issues is stored on that server only,
> in its settings file. amux uses it to publish the posts you schedule and to
> read those posts' public metrics. Nothing is sent to an amux service.
>
> YouTube: amux uses YouTube API Services. By connecting YouTube you agree to
> the YouTube Terms of Service (https://www.youtube.com/t/terms), and Google's
> Privacy Policy (https://policies.google.com/privacy) applies. amux's use of
> information received from Google APIs adheres to the Google API Services
> User Data Policy, including the Limited Use requirements. You can revoke
> access at https://myaccount.google.com/permissions.
>
> To delete what amux holds for a platform, disconnect it in Connectors (this
> removes the token from your server) and revoke the app in the platform's own
> settings. Posts already published stay on the platform until you delete them
> there.
