# Custom domains for amux apps

An app published from amux can have its own address: a name under the server's domain
(`acme.sandbox.example.com`) or a domain its owner already has (`app.acme.com`). It is set per
app, in **Apps > Manage > Domains**, or asked for with `amux publish ... --domain <host>`.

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
`~/.amux/cloud/domains-<name>.key`. In that server's `~/.amux/server.env`:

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
