# Reaching amux from your phone and other computers

amux serves its dashboard and API on `https://localhost:8824` on the machine it runs on. To use
it from a phone, a tablet or another computer, pick one of the paths below. Each one says how you
reach the server and how you sign in, because a remote browser never gets the owner's access just
for reaching the address.

**First, let other devices in.** A new install answers on its own computer only. Run `amux lan on`
in a terminal there. (`amux lan off` closes it again. Cloudflare Tunnel connects from the same
computer, so it does not need this.)

| | [Tailscale](tailscale.md) | [Cloudflare Tunnel + Access](cloudflare.md) | Owner token |
|---|---|---|---|
| **Best for** | Most people | A public address with no app on each device | A backup, the CLI and scripts |
| **Each device needs** | The Tailscale app, signed in to your tailnet | A browser | The token pasted once |
| **Address** | `https://<host>.<tailnet>.ts.net:8824` | `https://amux.example.com` | Any of the others |
| **Sign-in** | Your Tailscale identity (`AMUX_TRUST_TAILNET_OWNER=1`) or the token | Your Cloudflare Access sign-in (single sign-on) | `?_token=` once per browser, or Settings > Connection & security |
| **Exposed to the internet** | No | The hostname, behind Cloudflare's sign-in | Depends on the path |
| **iPhone, iPad and Mac apps** | Supported | Mac app and installed web app; iPhone app untested (see [Cloudflare](cloudflare.md#apps)) | Supported |
| **`amux` CLI and API from elsewhere** | Supported | Not through Access; use Tailscale or SSH | Supported |
| **Revoking one device** | Remove it from the tailnet | Remove the person in Access | Rotate the token, which signs out everything |

**Start with Tailscale.** Nothing is exposed to the internet, every amux app supports it, and with
`AMUX_TRUST_TAILNET_OWNER=1` your own devices sign in with no token at all.

**Choose Cloudflare** when you want one public address that works in any browser with no VPN app,
for example on a work laptop or a phone where you would rather not run Tailscale. Cloudflare signs
you in, and amux checks that sign-in again before it treats you as the owner.

**Keep the token as a backup.** It is the one credential every path accepts, and it is what the
`amux` CLI, hooks and scripts send. It is a poor everyday browser sign-in: one permanent secret
shared by every device, and changing it (`rm ~/.amux/auth_token`, then restart) signs out all of
them. When you do use it in a browser, amux exchanges it at once for an HttpOnly session cookie
and takes it out of the address bar.

## How sign-in works underneath

Every path ends in the same place: a Secure, HttpOnly owner session cookie that lasts 30 days.
amux gives it out only when one of these proves you are the owner:

- the owner token (`~/.amux/auth_token`), presented once as `?_token=` or in Settings;
- your own device, as identified by the local Tailscale daemon (`AMUX_TRUST_TAILNET_OWNER=1`);
- a Cloudflare Access sign-in whose signature, application and email amux has verified
  (`AMUX_CF_ACCESS_*`).

A browser on the same machine as the server is the owner already. A request that comes through a
proxy or tunnel is not treated that way, even though the proxy connects from the same machine.
Invited members sign in with their own invite link and get only their scope. The settings are
listed in [`docs/credentials.md`](../credentials.md#local-browser-owner-bootstrap).

## Related

- [amux-remote](../amux-remote-guide.md) ([quick start](../amux-remote-quick-start.md)): drive a
  remote server's workers from your own terminal.
