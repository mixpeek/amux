# Remote access with Tailscale

Reach your amux server from any device with a real HTTPS certificate: no public ports, no SSH
exposure, no port forwarding. About 15 minutes, ending with `https://<host>.<tailnet>.ts.net:8824`
opening on your phone with a valid padlock. The same guide is on the web at
[amux.io/guides/remote-access-tailscale](https://amux.io/guides/remote-access-tailscale/).
Other paths: [Reaching amux from your phone and other computers](README.md).

## How it works

amux always serves HTTPS on port 8824. On first start it creates a self-signed certificate in
`~/.amux/tls`, which is fine for `https://localhost:8824` and shows a warning everywhere else.
Tailscale can issue a Let's Encrypt certificate for your machine's MagicDNS name. You write that
certificate into `~/.amux/tls` with `tailscale cert`; when amux starts it serves any
`<name>.ts.net.crt` (with its matching `.key`) to clients that connect by that exact name. Clients
that connect by `localhost` or an IP address still get the self-signed certificate. amux does not
request or renew the Tailscale certificate for you.

## Before you start

- amux running on a Mac or Linux machine.
- A Tailscale account (the free personal plan is enough) and access to its admin console.

## Setup

1. **Install Tailscale** on the amux machine and on every device you will use, signed in to the
   same tailnet. Note the server's MagicDNS name, `<host>.<tailnet>.ts.net`
   (`tailscale status --json | grep DNSName`).
2. **Turn on HTTPS certificates.** In the admin console's DNS page, make sure MagicDNS is on and
   enable HTTPS Certificates.
3. **Issue the certificate into `~/.amux/tls`** (`$AMUX_HOME/tls` if you set `AMUX_HOME`):

   ```bash
   H=<host>.<tailnet>.ts.net
   tailscale cert --cert-file ~/.amux/tls/$H.crt --key-file ~/.amux/tls/$H.key $H
   ```

   The file name must be exactly the name you will open. Keep one Tailscale pair in the folder.
   On Linux, if this says access is denied, run `sudo tailscale set --operator=$USER` once.
4. **Let other devices in and restart** so amux reads the certificate: run `amux lan on`, which
   does both. To only restart later:
   `launchctl kickstart -k gui/$(id -u)/com.amux.server-rs` (macOS) or
   `systemctl --user restart amux-server` (Linux).
5. **Open `https://<host>.<tailnet>.ts.net:8824`** on a device with Tailscale connected. The
   padlock should be valid, which also lets the browser install the dashboard as an app.
6. **Sign in.** Either turn on Tailscale identity sign-in (below), or sign in once with the token
   from `~/.amux/auth_token` in Settings > Connection & security.
7. **Add the apps.** iPhone and iPad: the App Store app, choose self-hosted, enter the address.
   Mac: add the same address as a connection in the Mac app. Android or any browser: open the
   address and choose Install app or Add to Home Screen.
8. **Renew every 90 days.** `tailscale cert` certificates expire after 90 days. A monthly amux
   shell schedule renews them with no agent and no model cost:

   ```bash
   H=<host>.<tailnet>.ts.net
   curl -sk -X POST -H "Authorization: Bearer $(cat ~/.amux/auth_token)" -H 'Content-Type: application/json' \
     https://localhost:8824/api/schedules -d "{
     \"title\": \"Renew Tailscale cert\", \"kind\": \"shell\", \"schedule_expr\": \"monthly on 1 at 4am\",
     \"command\": \"tailscale cert --cert-file ~/.amux/tls/$H.crt --key-file ~/.amux/tls/$H.key $H && launchctl kickstart -k gui/\$(id -u)/com.amux.server-rs\"
   }"
   ```

   On Linux, end the command with `systemctl --user restart amux-server` instead.

## Sign in by Tailscale identity

Both settings go in `~/.amux/server.env` and are off unless set.

| Setting | What it does | Never qualifies |
|---|---|---|
| `AMUX_TRUST_TAILNET_OWNER=1` | Devices the local Tailscale daemon identifies as the server owner's own sign in automatically. The connecting address must match the daemon's record for that device; amux then sets its owner session cookie. | Forwarded headers, LAN addresses, other tailnet users, tagged devices, expired devices. |
| `AMUX_TAILNET_MEMBER_AUTH=1` | An invited member signs in by Tailscale login alone, when it equals their accepted member email, and gets that member's scope. The answer is cached per address for 60 seconds, so removing someone from the tailnet revokes them within a minute. | Tagged devices, expired devices, the owner's own devices. |

If the Tailscale identity check is unavailable, token sign-in keeps working.

## Why no public ports or SSH are needed

- Tailscale's encrypted WireGuard network connects your own devices, so the server needs no open
  inbound port.
- The dashboard, the apps and the REST API share one HTTPS address; there is no SSH tunnel to keep
  alive on your phone.
- Port 8824 stays private to your tailnet. Never expose it to the public internet.
- Prefer `tailscale cert` to `tailscale serve` or another proxy in front of amux. A proxy on the
  same machine connects to amux from localhost, so amux treats a request carrying a forwarding
  header (`X-Forwarded-For`, `Forwarded`, `X-Real-Ip`, `Cf-Connecting-Ip`) as remote: no owner
  dashboard and no API without a credential. A proxy that strips those headers looks like this
  machine itself; never run one. `AMUX_TRUST_RELAYED_LOOPBACK=1` trusts a forwarding proxy that
  only relays trusted callers.

## Troubleshooting

| Symptom | Fix |
|---|---|
| Certificate warning | File names in `~/.amux/tls` must be `<host>.<tailnet>.ts.net.crt`/`.key`, spelled like the name you open. Open the full MagicDNS name, not `100.x.y.z` or the short host name. Restart amux after writing or renewing. Check expiry: `openssl x509 -enddate -noout -in ~/.amux/tls/$H.crt`. |
| `tailscale cert` fails | HTTPS Certificates or MagicDNS is off in the admin console; on Linux, "access denied" needs `sudo tailscale set --operator=$USER`. |
| The name does not resolve on the phone | Tailscale must be connected on the phone, signed in to the same tailnet. Use the exact name from `tailscale status`. |
| Dashboard says "Not signed in" | Turn on `AMUX_TRUST_TAILNET_OWNER=1`, or sign in once with the token in Settings > Connection & security. |
