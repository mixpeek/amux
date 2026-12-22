# Athena Browser Profile System: Reverse Engineering

Investigated 2026-12-22 from `/Applications/Athena.app` v0.1.0.

## Architecture

Athena's browser is Electron's built-in Chromium (not a separate browser install). It runs in
a dedicated `BrowserWindow` with its own `browser.html` renderer. The key insight: Athena does
not embed or launch Chrome. It runs its own Chromium instance (via Electron) and **imports
cookies from the user's real Chrome** to carry sign-ins over.

### Components

| Component | Path | Purpose |
|---|---|---|
| Athena Browser.app | Helpers/Athena Browser.app | Launcher helper (registers as http/https handler) |
| athena-browser-launcher | MacOS/athena-browser-launcher | 224 KB Swift binary, launches the browser window |
| athena-chrome-bridge | Resources/athena-chrome-bridge | Native messaging host for Chrome extension |
| athena-keychain.node | Resources/athena-keychain.node | Node native addon, reads macOS Keychain |
| microsandbox/msb | Helpers/microsandbox/msb | Lightweight VM sandbox (libkrunfw) |
| browser.html | Resources/app.asar -> out/renderer/browser.html | Browser UI (React, tabs, toolbar) |

## Cookie Import Flow (One-Shot)

The "Import sign-ins" dialog the user sees:

1. **Discovery**: `discoverImportSources()` scans `~/Library/Application Support/` for all
   Chromium browsers (Chrome, Edge, Brave, Arc, Vivaldi, Comet, Chromium) and Firefox.
   - Reads `Local State` JSON for Chromium profile list (`profile.info_cache`)
   - Reads `profiles.ini` for Firefox
   - Lists each profile with name, account email, and last-used timestamp

2. **Site selection**: User picks which sites to import (not all cookies, just chosen domains).

3. **Cookie decryption** (Chromium):
   - Reads the browser's Safe Storage password from macOS Keychain
     (`athena-keychain.node` calls `readGenericPassword(service)` where service is
     "Chrome Safe Storage", "Brave Safe Storage", etc.)
   - Derives AES key: `pbkdf2Sync(password, "saltysalt", 1003, 16, "sha1")`
   - Copies the Cookies SQLite DB to a temp dir (with WAL/journal)
   - Reads rows from `cookies` table, filters by requested domains
   - Decrypts `encrypted_value` column: strip "v10" prefix, AES-128-CBC with IV of 0x20 bytes
   - For db version >= 24: validates SHA-256 host digest prefix
   - Skips: expired, partitioned, unreadable cookies

4. **Cookie decryption** (Firefox):
   - Reads `cookies.sqlite` directly (no encryption)
   - Filters by `originAttributes = ''` (no containers)

5. **Injection**: Sets cookies into Electron's browser session via `Network.setCookie` CDP.

## Sign-In Sync (Continuous)

The real magic: cookies stay current as the user signs in/out of Chrome.

1. **Chrome Extension**: Athena installs a Chrome Native Messaging Host at
   `~/Library/Application Support/Google/Chrome/NativeMessagingHosts/com.athenaintel.desktop.sign_in_sync.json`.
   The extension (ID: `lfkjfdfecgcbbakflpnnnifhldaogbld`) watches cookie changes.

2. **Unix Socket Bridge**: Athena listens on `athena-sign-in-sync.sock` in the temp dir.
   The `athena-chrome-bridge` binary (started by Chrome as a native messaging host) connects.

3. **Protocol**: Length-prefixed JSON frames over the socket:
   - Extension sends `hello` with protocol version
   - Athena sends `identity` probes (random cookies to verify which Chrome profile)
   - Extension sends `changed` events with cookie data (domain, name, value, path, flags)
   - Rate-limited to 1200 changes/minute

4. **Security**: The bridge binary's code signature is verified (team ID `55KP7UFLHA`).
   Athena checks that the connecting process IS the bridge binary via `realpath` comparison.

## Browser Profiles (Cloud Sync)

Athena also has cloud-synced "browse profiles" via their Agora backend. These store a full
Cookies DB (encrypted with a Linux-compatible fixed key "peanuts") in the cloud, so the same
sign-ins work across devices.

## What amux Already Has

amux's browser system (`browser-methods.toml`, `api/browser.rs`, `api/browser_routing.rs`):
- Saved browser profiles with per-site assignment (`amux browser for <url>`)
- CDP proxy into Chrome (the user's real Chrome, via `amux cdp`)
- Amux backend: manages a tab in the user's Chrome
- CUA backend: computer-use agent
- Profile-based routing (workers use their assigned profile)
- Dashboard Browser tab with live view, screenshots, action bar

## What amux Should Add (Athena Parity)

### 1. Chrome Cookie Import (Priority: High)
Read cookies from Chrome's SQLite DB for specific domains, decrypt them using the
Safe Storage key from macOS Keychain, and inject into amux's browser sessions.

**Implementation path**:
- Already have `security-keychain-access` entitlement? If not, use `security find-generic-password`
- Already copy Chrome cookies via CDP copy (`browser-methods.toml` ladder). The import approach
  is a faster, more reliable alternative that doesn't need Chrome running.
- Store imported cookies in amux's own SQLite table per profile

### 2. Per-Site Cookie Consent (Priority: Medium)
Like Athena's "Choose Sites" dialog: show which domains have cookies in Chrome, let the
owner pick which ones to import for a profile.

### 3. Cookie Freshness (Priority: Medium)
Athena's sign-in sync keeps cookies current. amux's CDP copy already does this when Chrome is
running. For when Chrome isn't running, a periodic re-import from the Cookies DB would work.

### 4. Multi-Browser Support (Priority: Low)
Athena supports Chrome, Edge, Brave, Arc, Vivaldi, Comet, Chromium, Firefox.
amux currently focuses on Chrome. Extending to other Chromium browsers is straightforward
(different data dir and Safe Storage service name).
