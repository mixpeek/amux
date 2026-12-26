# Custom domains for amux apps

Anything the public can open can have its own domain: an app, an API, a site, the booking page,
signatures, analytics, or every shared link at once. **Settings > Domains** lists and adds them
all; Scheduling, Analytics and Signatures show the same panel for their own. An app published from amux can have its own address: a name under the server's domain
(`acme.sandbox.example.com`) or a domain its owner already has (`app.acme.com`). It is set
there, in **Apps > Manage > Domains**, or asked for with `amux publish ... --domain <host>`.

## How it works

1. The amux server asks this service for the name. The service is one Cloudflare Worker
   (`worker.mjs`) that holds the Cloudflare token. The amux server never has it: AI workers run
   there, and that token can change every DNS record in the zone.
2. The service adds a [Cloudflare custom hostname](https://developers.cloudflare.com/cloudflare-for-platforms/cloudflare-for-saas/)
   whose origin is that amux server. For a name under the server's own domain it also makes the
   DNS record. For anyone else's domain, the owner adds one CNAME, which Apps shows.
3. Cloudflare issues and renews the certificate, usually within a minute of the DNS record.
4. The request reaches the server's Caddy catch-all (`cloud/desktop/caddy-app-domains.caddy`),
   then amux's apps listener, which picks the app by its hostname
   (`crates/amux-server/src/api/static_files/domains.rs`).

   A booking page's or analytics' domain is not an app's: it is kept in `~/.amux/domains.json`
   and opens only that part's public side (`static_files/shared_domains.rs`).

`https://cal.example.com/ada/30` is a booking page: the name (`ada`) is set with the domain, and
`30` is the event type's link. `https://e.example.com/a.js` is the analytics script. amux puts a
domain in its own links once opening it has reached this server, and keeps it there if a later
look fails.

## A private machine

A laptop, or a server only a tailnet can reach, has no address a visitor can open. A Cloudflare
Tunnel gives it one: the machine dials out, and nothing on it is opened. After that every domain
works as it does on a public server.

```bash
cloud/domains/deploy.sh tunnel desktop =cal.example.com =e.example.com   # `=`: one exact name
```

Then paste the token from `~/.amux/cloud/tunnel-desktop.token` in **Settings > Domains >
Connection** and turn the tunnel on.

The first needs a token with **Account > Cloudflare Tunnel > Edit**. That runs
`cloudflared`, which must be installed, as its own service so a deploy never drops a visitor. A machine that is
asleep answers nobody, so use a server for anything that must always be up. The apps inside amux
(`/app/`) are refused at the tunnel.

## Limits

- **Cost.** Cloudflare's free plan includes 100 custom hostnames per zone and bills after that.
  The service stops at 95 (`MAX_HOSTNAMES`), so it cannot run up a charge.
- **Bare domains.** `acme.com` without a name in front works only where the DNS provider allows
  a CNAME there. Use `www.acme.com` and redirect the bare domain at the provider.
- **Isolation.** Each server's key manages only hostnames whose origin is that server, and only
  its own suffixes. A name that already has a DNS record is never taken over.
- **After removing a domain**, its CNAME should go too, or the name still points here.

## Set it up

```bash
cloud/domains/deploy.sh enroll sandbox sandbox.example.com sandbox.example.com demos.example.com
#                              name    the server           suffixes it may make names under
```

That deploys the Worker at `domains.<zone>` and writes the server's key to
`~/.amux/cloud/domains-<name>.key`. In that amux, **Settings > Domains > Connection**
takes the address, the key and the suffix. The same settings in its `~/.amux/server.env`:

```bash
AMUX_DOMAINS_URL=https://domains.example.com
AMUX_DOMAINS_KEY=<the key>
AMUX_DOMAINS_SUFFIX=sandbox.example.com
```

Its next update adds the Caddy site. `AMUX_DOMAINS_ZONE` picks another zone. Your own amux can
use your own Cloudflare account the same way.

**Without the service**, a domain can still be added. Apps marks it "Your own proxy": send that
host to the apps listener (port 8825) and keep the `Host` header. This is the way to do it on a
private network, such as a Tailscale address behind your own proxy.

## Test

`node cloud/domains/test-worker.mjs` runs the real Worker against an in-memory Cloudflare.
