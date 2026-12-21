# Remote access with Cloudflare Tunnel and Access

Put amux at a public address such as `https://amux.example.com` that any browser can open, with
no VPN app on the device and no open port on your network. Cloudflare Tunnel carries the traffic
to your machine, Cloudflare Access signs you in at the edge, and amux verifies that sign-in before
it treats you as the owner. Once set up, a new phone or laptop signs in with your usual single
sign-on and never needs the amux token.
Other paths: [Reaching amux from your phone and other computers](README.md).

## How it works

```
browser ──https──> Cloudflare edge ──Access sign-in──> tunnel ──> cloudflared ──> https://127.0.0.1:8824 (amux)
```

- `cloudflared` runs on the amux machine and holds an outbound connection to Cloudflare, so
  nothing on your network accepts inbound connections.
- Access stands in front of every path. Only someone your Access policy allows gets past it, and
  Access then adds a signed token (`Cf-Access-Jwt-Assertion`) to each request it forwards.
- amux checks that token's signature against your Cloudflare team's published keys, and that it
  was issued for this Access application, has not expired, and names an email you listed. Only
  then does it set its 30-day owner session cookie and give the browser the owner's dashboard.
  The header alone is never trusted: anything that reaches port 8824 directly can send one.
- Access and amux are two separate locks. Being let in by Access is not enough by itself: the email
  must also be on amux's own list, and an empty list lets nobody in.

## Before you start

- amux running on the machine (`https://localhost:8824` opens).
- A domain on Cloudflare (its DNS managed by Cloudflare).
- A Cloudflare Zero Trust organization (the free plan is enough). Its team domain looks like
  `yourteam.cloudflareaccess.com`.
- `cloudflared` installed on the amux machine (`brew install cloudflared`, or your distribution's
  package).

## 1. Create the tunnel

```bash
cloudflared tunnel login                 # authorizes this machine for your domain
cloudflared tunnel create amux           # prints the tunnel id and writes its credentials file
cloudflared tunnel route dns amux amux.example.com
```

Write `~/.cloudflared/config.yml`:

```yaml
tunnel: <tunnel-id>
credentials-file: /Users/<you>/.cloudflared/<tunnel-id>.json

ingress:
  - hostname: amux.example.com
    # 127.0.0.1, not localhost: cloudflared tries [::1] first and amux listens on IPv4.
    service: https://127.0.0.1:8824
    originRequest:
      # amux's own certificate is self-signed; this hop never leaves the machine.
      noTLSVerify: true
  - service: http_status:404
```

Run it as a service so it survives reboots: `sudo cloudflared service install` (macOS and
Linux), then check with `cloudflared tunnel info amux`.

**Put Access in front before you share the address** (step 2). Without it, anyone who finds the
hostname reaches amux's sign-in: the dashboard shows them as signed out and the API refuses their
calls (a request the tunnel relays is held to the same rule as any remote one), but public links,
the login pages and any weakness in them are open to the internet.

## 2. Put Access in front of it

In the Zero Trust dashboard, go to **Access > Applications > Add an application > Self-hosted**:

- **Application domain:** `amux.example.com`, with no path, so it covers everything.
- **Session duration:** how often Access asks you to sign in again. A month is reasonable for
  your own devices. amux's own session lasts 30 days, but Access's prompt comes first.
- **Policy:** action **Allow**, include **Emails** with your own address. Keep this list to the
  people who should reach the server at all.
- **Identity provider:** One-time PIN (a code by email) works in every browser and app with no
  setup. Google, GitHub and the other providers work in browsers; see [Apps](#apps) for the
  embedded case.

### Public links (`/pub/`)

If you share files or apps with `amux publish`, their links live under `/pub/` and must open for
people who are not signed in. Add a second self-hosted application for `amux.example.com` with
path `pub`, and give it one policy with action **Bypass**, include **Everyone**. Access applies the
more specific path first. amux answers anything under `/pub` that is not a real public link with a
404, never with the dashboard, whatever the capitalization.

Do not add other bypass rules. Access is what keeps the API private on this address.

### Endpoints for a public site (`amux publish --endpoint`)

A static site (a demo on Cloudflare Pages, say) can send usage events and visitor questions to one
worker through an endpoint link. It lives under the same `/pub/` bypass, so it needs no extra
Access rule.

```bash
amux publish --endpoint demo-acme --log --ask --run "Acme demo"
```

That prints the id and URL and saves the key to `~/.amux/endpoint-keys/<id>.key`. The endpoint
answers 404 until the owner approves it in the Apps tab, and again after it is turned off.

- `POST /pub/<id>/log`: a JSON object or array of objects, at most 16 KiB. Each event becomes one
  line of `<worker dir>/.amux-endpoint/<id>/log/<UTC date>.jsonl`. Over the daily cap
  (`AMUX_ENDPOINT_LOG_DAILY_BYTES`, default 50 MB): 429.
- `POST /pub/<id>/ask`: `{"text": "...", "context": {...}}`, text up to 4000 characters, context up
  to 8 KiB. Returns `{"ask_id"}` and wakes the worker with one message per burst, which tells it
  the question is untrusted input and to answer only by writing `<ask_id>.answer.json`. Over
  `AMUX_ENDPOINT_ASKS_PER_HOUR` (30) or `AMUX_ENDPOINT_ASKS_PER_DAY` (200): 429 with `retry_after`.
- `GET /pub/<id>/answer/<ask_id>`: 200 `{"text"}` once answered, 202 `{"pending": true}` before.
- `POST /pub/<id>/run` (`--run`): `{"workflow": "<name>", "input": {...}}`, name of lowercase letters,
  digits, `-` and `_`, input up to 8 KiB, under the same rate limit as asks. Returns `{"run_id"}`. The
  worker writes its JSON result to `<run_id>.result.json` (at most 64 KiB) and runs only workflows
  it already has for this endpoint.
- `GET /pub/<id>/result/<run_id>`: 200 `{"result": <the worker's JSON>}`, or 202 `{"pending": true}`.

Every call sends the key as `X-Amux-Endpoint-Key`; without it the answer is 401. The key goes in a
server-side relay, never in the page, because anyone can read a page's source. A minimal
Cloudflare Worker relay:

```js
export default {
  async fetch(req, env) {
    const url = new URL(req.url);
    if (!/^\/(log|ask|run|(answer|result)\/[0-9A-Z]{26})$/.test(url.pathname)) return new Response('not found', { status: 404 });
    return fetch(env.AMUX_ENDPOINT_URL + url.pathname.slice(1), {
      method: req.method,
      headers: { 'content-type': 'application/json', 'x-amux-endpoint-key': env.AMUX_ENDPOINT_KEY },
      body: req.method === 'POST' ? await req.text() : undefined,
    });
  },
};
```

Set `AMUX_ENDPOINT_URL` to the printed URL (ending in `/`) and `AMUX_ENDPOINT_KEY` with
`wrangler secret put AMUX_ENDPOINT_KEY < ~/.amux/endpoint-keys/<id>.key`. A leaked key is replaced
with `POST /api/page-links/<id>/app-token` (owner, or the worker that made it); the old key stops
working at once.

## 3. Tell amux to trust the sign-in

amux needs your team domain and the application's AUD tag. Both are public values. The quickest
way to read them is the sign-in redirect Access now sends:

```bash
curl -s -o /dev/null -D - https://amux.example.com/ | grep -i '^location'
# location: https://yourteam.cloudflareaccess.com/cdn-cgi/access/login/amux.example.com?kid=<AUD tag>&...
```

The host is your team domain and `kid=` is the AUD tag. In the dashboard the tag is under the
application's **Overview** as "Application Audience (AUD) Tag". Add to `~/.amux/server.env`:

```bash
AMUX_CF_ACCESS_TEAM_DOMAIN=yourteam.cloudflareaccess.com
AMUX_CF_ACCESS_AUD=<AUD tag>
AMUX_CF_ACCESS_EMAILS=you@example.com          # required; comma-separate several addresses
```

Restart amux: `launchctl kickstart -k gui/$(id -u)/com.amux.server-rs` (macOS) or
`systemctl --user restart amux-server` (Linux).

Use the address Access signs you in as. With One-time PIN that is the address you type; with
Google or GitHub it is that account's email. If it does not match, amux logs the address it saw
(below), so you can copy it from there.

## 4. Check it

Open `https://amux.example.com` in a browser. Access asks you to sign in, then the dashboard opens
signed in, with no "Not signed in" bar. On the server:

```bash
grep -a cf_access ~/.amux/logs/server-rs.log | tail -3
```

`verdict="owner_shell_session_established" via="cloudflare_access" who="you@example.com"` means it worked. After that
the browser carries amux's own session cookie, and loads show `owner_session="valid"`.

## Phones

Open the address in the phone's browser, sign in through Access, then choose **Install app** or
**Add to Home Screen**. The installed app keeps both sign-ins. When Access's session runs out,
the app opens Access's login page the next time it starts, then returns to where you were. An app
that was installed while signed out starts signed in on its first launch after you sign in.

Access's session lasts 24 hours unless you change it, so a phone is asked again each day. Set
**Session Duration** on the Access application (for example 1 month) to be asked less often.
amux's own session lasts 30 days. Each sign-in logs `verdict="cf_access_verified"` with
`access_session_h`, the length Access actually gave it, so the log shows the setting in effect.

## Apps

- **Browsers and the installed web app** (Android, iPhone, desktop): fully supported.
- **Mac app:** set its server to your Access address; no token is needed. When it reaches Access's
  login it signs in through your default browser, with your password manager and existing
  sign-ins. The app shows a six-digit code, and the page (`/desktop/handoff`) asks you to
  confirm handing the sign-in to the app only if it shows the same code: another program
  starting its own sign-in has another code. The
  browser returns amux's session and Access's token to the app, sealed to a one-time key the app
  made, and the app's windows and native calls (menu bar count, Dock badge, pins, workspaces,
  Computer Use, recorder uploads) use them. Cancel it and the login runs in the app's window
  instead (the email code works there; Google refuses embedded sign-in). The server logs
  `desktop_handoff_issued` or `desktop_handoff_refused reason=`; the app logs
  `browser_signin_started`, `browser_signin_returned` or `browser_signin_failed why=`, and
  `native_api_proxy_login` while Access is turning its calls away.
- **iPhone and iPad app:** not yet tested through Access; use Tailscale.
- **`amux` CLI, `amux-remote`, hooks and scripts on another machine:** Access refuses them (they
  would need Access service tokens, which amux does not send). Use Tailscale or SSH, or run them on
  the server.

## Troubleshooting

Each refusal is logged as `verdict="cf_access_rejected" reason="..."` with a `fix` field:

| Reason | Meaning and fix |
|---|---|
| `no_owner_emails` | `AMUX_CF_ACCESS_EMAILS` is empty, so nobody qualifies. The log line names the verified address; add it. |
| `email_not_allowed` | The verified address (named in the log) is not on the list. Add it if it is you. |
| `wrong_audience` | `AMUX_CF_ACCESS_AUD` does not match this Access application. Re-read the `kid=` value. |
| `wrong_issuer` | `AMUX_CF_ACCESS_TEAM_DOMAIN` is not the team that signed the token. |
| `expired` | The Access token expired; signing in again fixes it. Repeated: check the server clock. |
| `no_person` | A service token, which has no email, reached the dashboard. Only people become the owner. |
| `unknown_key`, `bad_signature`, `malformed`, `wrong_algorithm` | Not a token Cloudflare signed for your team, such as a forged header sent to port 8824 directly. Nothing to fix unless it is you. |

Other lines:

- `cf_access_unconfigured`: Access is signing requests but the two settings are unset. It is
  logged once and names the issuer and AUD the token claimed, which are the values to set.
- `cf_access_certs_unreadable`: amux could not fetch `https://<team>/cdn-cgi/access/certs`.
  Check the team domain and the machine's outbound network.
- The app or the browser opens a saved copy of amux where nothing loads and no login appears:
  that copy predates the fix that opens Access's login page by itself (December 2026). Open
  `https://<your address>/api/_clear_sw` in the phone's browser, sign in, and it clears the
  saved copy and loads amux fresh. Then reopen the installed app. Needed once per device.
- A `502` or `530` from the address: the tunnel or amux is down. Run `cloudflared tunnel info amux`
  and check `https://localhost:8824/health`.

The settings themselves are listed in [`docs/credentials.md`](../credentials.md#local-browser-owner-bootstrap).
