# Security Policy

## Reporting a vulnerability

Please report security issues **privately** — do not open a public issue.

Email **info@mixpeek.com** (or open a [GitHub security advisory](https://github.com/mixpeek/amux/security/advisories/new)) with:

- what the issue is and where (file / endpoint),
- steps to reproduce or a proof of concept,
- the impact you think it has.

We'll acknowledge within a few business days and keep you posted on the fix.

## Scope notes

amux is designed to run on your own machine. A new install answers on that machine only and asks
every program on it for a credential. `amux lan on` opens it to your networks (phone, tablet,
Tailscale), where each device has to sign in. Installs made before December 27, 2026 keep the
settings they had: open to the local network, with callers on the same machine trusted. To close
one, run `amux lan off` and set `AMUX_LOOPBACK_TRUST=enforce` in `~/.amux/server.env`. A few things
are intentional, not bugs:

- **One owner token** (`~/.amux/auth_token`) opens everything. Protect it like a password, and
  never expose the server port (8824; plus the retired 8822 while its compatibility bind
  survives) to the internet. See [remote access](docs/remote-access/README.md).
- **Anything exposed via the tunnel is public** — the URL is unguessable, not
  authenticated.

Reports about these are still welcome if you've found a way they fail worse than
documented.
