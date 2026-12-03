# Post-quantum crypto audit

2026-12-03. Every use of quantum-vulnerable cryptography in amux (RSA, ECC, DH, plus SHA-1, MD5
and AES-128): where it is, what it does, and what to replace it with, highest priority first.
Prompted by a post the owner shared
(https://x.com/mert_gulsun/status/2128354526059266526). Read from `origin/main`: the Rust
crates, the dashboard, the Mac and iOS apps, `cloud/`, `scripts/` and the `amux` CLI.

## How to read the priority

A quantum computer large enough to break RSA and elliptic curves does not exist yet. The risk
splits by what an attacker can do before it does:

- **Encryption in transit can be recorded now and decrypted later** ("harvest now, decrypt
  later"). This is the only class with exposure today, so it comes first.
- **Signatures that must stay trustworthy for years** can be forged once such a machine
  exists, which undermines old evidence.
- **Short-lived authentication** (a token valid for an hour, a TLS handshake) needs a live
  quantum attacker at the moment of use. It is last, and most of it is set by another party's
  protocol.
- **SHA-1, MD5 and AES-128** are not broken by quantum computers in practice. Grover's
  algorithm halves AES-128's margin and does nothing useful to a hash used as a cache key.
  They are listed because the prompt asks, and most are not security uses.

## 1. Fix first: key exchange in transit

| # | Where | What it does | Today | Replace with |
|---|---|---|---|---|
| 1 | `crates/amux-server/src/lib.rs:339`, `crates/amux-server/src/tls.rs:179` | TLS for the dashboard, the phone and Mac apps, and every peer reaching the server | rustls with the `ring` provider: X25519 or P-256 ECDHE key exchange | Hybrid **X25519MLKEM768** (ML-KEM-768 plus X25519) via rustls's `aws-lc-rs` provider, which offers it; `ring` does not |
| 2 | `Cargo.toml` `reqwest` (`rustls-tls`), used across `amux-server` and `amux-cli` | Every outbound call: model providers, Google, Stripe, GitHub, connectors | The same classical ECDHE | The same provider switch; it covers outbound calls too, because the process installs one default provider |
| 3 | `crates/amux-server/src/push/mod.rs:148`, `:173` | Web Push payload encryption to phones and browsers | P-256 ECDH plus AES-128-GCM, fixed by RFC 8291 | No post-quantum Web Push exists. **Put nothing sensitive in the payload:** send an id and "open amux", and fetch the content over TLS (row 1) |

Rows 1 and 2 are one change: enable rustls's `aws-lc-rs` feature, install its provider in place
of `ring` at both call sites, and confirm the negotiated group is `X25519MLKEM768`. The other
side must support it. Chrome, Safari 18+, Cloudflare and Google do; anything else falls back to
X25519. Cost: aws-lc-rs builds C code, so the Linux, Mac and cloud build images need cmake and
a C compiler. Check the current rustls release notes for the exact feature name before you
change it.

## 2. Next: long-lived signatures

| # | Where | What it does | Today | Replace with |
|---|---|---|---|---|
| 4 | `crates/amux-server/src/api/ledger_checkpoint.rs:191-270`, verified by the CLI at `amux:2276` | Signs audit-ledger checkpoints that are exported to write-once storage as evidence | Ed25519 | **ML-DSA-65**, signed alongside Ed25519 in a `v2` checkpoint, with verification requiring both. Old checkpoints stay verifiable under v1. Re-anchor the chain with a v2 checkpoint once it ships, since evidence is the reason these exist |

## 3. Later: short-lived authentication, mostly set by another party

| # | Where | What it does | Today | Replace with |
|---|---|---|---|---|
| 5 | `crates/amux-server/src/tls.rs:40`, `crates/amux-server/src/integrations/browser.rs:1709`, `:8028` | The server's self-signed certificate and the amux browser's local certificate | ECDSA P-256 via rcgen | ML-DSA certificates once browsers accept them; none do today |
| 6 | `crates/amux-server/src/api/sso.rs:292` | Verifies SSO identity tokens from the customer's identity provider | RS256 or ES256, whatever the provider signs | Accept ML-DSA JOSE tokens when providers offer them |
| 7 | `crates/amux-server/src/api/google_sa.rs:196`, `cloud/start/worker.mjs:176` | Google service-account sign-in (Gmail send, Workspace) | RS256 JWT, required by Google | Nothing to do until Google offers a replacement |
| 8 | `cloud/start/worker.mjs:863` | Verifies Sign in with Apple tokens | RS256, required by Apple | Nothing to do until Apple offers a replacement |
| 9 | `cloud/desktop/bootstrap.sh:795` | Deploy keys for cloud machines | Ed25519 SSH keys | OpenSSH has no post-quantum signatures yet. Its key exchange is already hybrid (`mlkem768x25519-sha256` or `sntrup761x25519-sha512`) on current versions: confirm the cloud images run OpenSSH 9.9 or later |
| 10 | `scripts/create-codesign-identity.sh:46` | A local code-signing identity for development builds | RSA-2048 | Apple's codesign has no post-quantum option; local use only |

**SSH clients on the owner's Mac, measured 2026-12-03.** A widely shared warning says macOS's
`/etc/ssh/crypto.conf` lists classical ECDH first, so `ssh` skips post-quantum key exchange.
That file does not exist on this Mac (macOS 26.2), and Apple's `/usr/bin/ssh` is OpenSSH 10.0.
`ssh -v <host> true 2>&1 | grep "kex: algorithm"` showed `mlkem768x25519-sha256` with
github.com (every git push) and `sntrup761x25519-sha512@openssh.com` with the remote build host.
Both are hybrid post-quantum, so nothing needed changing. If a Mac does show
`ecdh-sha2-nistp256`, put `KexAlgorithms ^mlkem768x25519-sha256,sntrup761x25519-sha512@openssh.com`
at the top of `~/.ssh/config`. The `^` moves those two to the front and keeps every other
default, so a server without them still connects.

## 4. SHA-1, MD5 and AES-128 (not a quantum risk in practice)

| # | Where | What it does | Today | Recommendation |
|---|---|---|---|---|
| 11 | `scripts/rust-remote-build.sh:71-87` | Checks that a binary built on another machine arrived intact | MD5 | Switch to `sha256sum`. A one-line change, and the only integrity check here built on a broken hash |
| 12 | `crates/amux-server/src/api/browser_import.rs:734-764` | Decrypts cookies from the Mac's Chrome profile to import sign-ins | PBKDF2-HMAC-SHA1 and AES-128-CBC, which is Chrome's own format | Nothing to do: amux reads Chrome's format and cannot choose it |
| 13 | `crates/amux-server/src/api/mfa.rs:176`, `cloud/desktop/door.py:876` | Two-step sign-in codes (TOTP) | HMAC-SHA1, the RFC 6238 default every authenticator app supports | Keep. HMAC-SHA1 is not affected by SHA-1's collision weakness. A SHA-256 option could be added for authenticators that support it |
| 14 | `crates/amux-server/src/api/file_viewer.rs:1621`, `crates/amux-server/src/api/land_queue.rs:381`, `scripts/land_review.py:115`, `scripts/import-google-timeline.py:68`, `scripts/velocity-invariants-probe.py:155` | Cache keys, lock names and record ids | SHA-1 | Not security uses. Changing them orphans existing caches and ids, so leave them unless they are touched for another reason |

## Already fine

Each of these was checked and needs no change:

- **Stored secrets.** Vault secrets (`api/vault_secrets.rs:367`) and connector grants at rest
  (`integrations/at_rest.rs:184`) use AES-256-GCM, with keys derived by HMAC-SHA256.
- **Signed tokens and webhooks.** Bridge webhooks (`bridge/adapters.rs:117`) and the cloud
  worker's entry links and webhooks (`cloud/start/worker.mjs`) use HMAC-SHA256.
- **Hashing.** The ledger's hash chain, the recorder (`desktop/amux-recorder-core.swift:90`) and
  the dashboard (`app.js` recording uploads) use SHA-256.
- **amux.io in the browser.** Cloudflare terminates TLS and negotiates hybrid post-quantum key
  exchange with current browsers.

## Recommended order

1. Rows 1 and 2: switch the rustls provider. This covers all traffic to and from the server,
   which is the only exposure that exists today.
2. Row 3: strip content from push payloads.
3. Row 4: dual-sign ledger checkpoints with ML-DSA-65 alongside Ed25519.
4. Row 11: replace MD5 with SHA-256 in the remote build check.
5. Watch rows 5 to 10 for support from browsers, identity providers, Google, Apple and OpenSSH.
