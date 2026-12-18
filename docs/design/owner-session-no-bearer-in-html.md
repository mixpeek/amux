# The owner bearer leaves the dashboard HTML

Status: design, 2026-12-17. Owner of the work: the `amux` lane. Asked by
mixpeek-security (its 12-18 host review, ranked first among the code fixes).

## The hole

`static_files::owner_bootstrap_allowed` treats every address of this Mac as
"this machine", and `inject_bootstrap` then writes the owner bearer into the
page as `window._AMUX_AUTH_TOKEN`. So any process on the Mac gets full owner
authority from one uncredentialed `GET /`, from 127.0.0.1 or from the Mac's
own LAN address. No file is read, so boundary-guard never sees it. With that
bearer a worker passes every owner-only check
(`land_approvals::owner_only`, `vault_secrets::owner_only`): it can approve
its own held email, lands, bridge replies and orders. A browser that signed in
remotely with the owner session cookie is also handed the bearer in the page.

## What this closes, and what it does not

It closes the no-file-read path: a browser tool, a prompt-injected worker that
can only fetch, a page in any browser on this Mac. It does not stop code
running as this macOS user from reading the owner token from disk
(`~/.amux/server.env`, the token file). That needs workers under a separate
macOS user (host review item 6).

## Design

1. **The page carries no owner bearer, ever.** `inject_bootstrap` writes
   `_AMUX_AUTH_TOKEN = ""` for every request, local or not.
   `owner_bootstrap_allowed` loses its "every address of this host is local"
   branch.
2. **The owner is a session cookie.** `__Host-amux_owner`: HttpOnly, Secure,
   SameSite=Strict, Path=/. Signing in (bearer once, a front-door or
   Cloudflare Access sign-in, the desktop hand-off) sets it. Today its value is
   a hash of the owner token, so it cannot be revoked one device at a time;
   per-device sessions are GitHub #558, a follow-up.
3. **The API accepts that cookie as the owner** (`auth.rs`, owner-tier: the
   exact diff goes to the owner before it lands). Today a valid cookie without
   the bearer is refused with `owner_session_requires_bootstrap`.
4. **Cross-site requests cannot ride the cookie.** A cookie-authenticated
   request that changes state must carry `Origin` equal to this server's own
   origin (or `Sec-Fetch-Site: same-origin`). SameSite=Strict already keeps
   the cookie off cross-site requests; the Origin check covers same-site
   subdomains and older clients.
5. **`_AMUX_UI_TOKEN` is per session and withheld without owner access.** It
   is the "a human clicked this" proof (session delete, mention grants). It
   becomes an HMAC of the session, so a page that is not signed in gets "".
6. **The CLI and workers are unchanged.** They read the token file and send
   the bearer. Only the browser surfaces move to the cookie.

## Clients to move, and how each is checked

| Client | Today | After |
|---|---|---|
| Dashboard on this Mac (browser) | bearer from the page | cookie; first visit signs in once |
| Mac app windows (WKWebView) | bearer from the page | cookie in the app's WebKit store; native calls keep the bearer from the token file |
| iPhone app / PWA | cookie, then bearer from the page | cookie only |
| `?_token=` URLs (`_authUrl`) | bearer in the query string, so in logs | session cookie; `_token` refused for state-changing requests |
| CLI, workers, schedules | bearer from the token file | unchanged |

`_authUrl` matters on its own: it puts the bearer in URLs (media, downloads,
EventSource), which ends up in logs and history (host review item 10).

## Rollout

Behind `AMUX_OWNER_COOKIE_ONLY`, defaulting on once every client above passes
its check. While it is off, behaviour is today's. A switch that is off logs
`owner_bearer_in_page` each time the page carries the bearer, so a sweep sees
the hole is still open where it is.

## Tests

- An uncredentialed `GET /` from 127.0.0.1 and from this Mac's LAN address:
  `_AMUX_AUTH_TOKEN` and `_AMUX_UI_TOKEN` are both empty.
- With the cookie and a same-origin `Origin`, owner-only POSTs pass; with the
  cookie and a foreign `Origin`, they answer 403; with no cookie and no bearer,
  403.
- e2e: the dashboard signs in and drives every owner action without a bearer
  in the page (desktop, mobile, iOS Safari).
- The Mac app's WebKit windows load signed in, through `desktop/test`.

## Not in this change

Loopback trust defaulting to enforce, front-door peer binding, Seatbelt per
worker, separate macOS users, passkey step-up and a credential broker: host
review items 3, 5, 6, 7 and 8, open on the amux side.
