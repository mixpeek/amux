# Computer use (CUA sandboxes)

There are two surfaces (AMUX-5300; owner, 2026-12-24: "just computer and browser use"):

1. **The browser**: `amux browser route`, on a saved profile, for any web page.
2. **The computer**: a disposable Linux desktop with a real browser window, driven by screenshots, clicks and keystrokes. For what the browser cannot do: a bot check, a page that needs a real window, a native file dialog.

`amux browser route advance '{"reason":"..."}'` moves the page the browser has open to the computer. A page that opens on a bot check moves by itself, once, if the computer is already running and nothing was typed or clicked yet; the reply says `moved`, or `bot_check.not_moved` with the reason. A sign-in code texted to the owner is `amux code <site> --wait`. A CAPTCHA, a password or any other 2-step prompt stays the owner's on both.

An app on the owner's Mac is `amux computer mac`, for the apps the owner allows.

`amux help computer` prints the verbs plus the live context: limits, and which saved profile holds cookies for which sites (a cookie is not proof of a login; the screenshot is).

## Verbs

| CLI | API (`X-Amux-Session` required) |
|---|---|
| `amux computer start` | `POST /api/computer/start` |
| `amux computer status` | `GET /api/computer/status` (fleet-wide) |
| `amux computer context` | `GET /api/computer/context` |
| `amux computer screenshot` | `POST /api/computer/screenshot` returns `{path}`; Read it |
| `amux computer click X Y` | `POST /api/computer/click {x,y}` |
| `amux computer double-click X Y` | `POST /api/computer/double_click {x,y}` |
| `amux computer move X Y` | `POST /api/computer/move {x,y}` |
| `amux computer type TEXT` | `POST /api/computer/type {text}` |
| `amux computer key KEY` | `POST /api/computer/key {key}` (`enter`, `ctrl+l`) |
| `amux computer scroll DX DY` | `POST /api/computer/scroll {dx,dy}` (dy > 0 scrolls down) |
| `amux computer open URL [--profile NAME]` | `POST /api/computer/open {url, profile?}` |
| `amux computer stop` | `POST /api/computer/stop` |

The working loop: screenshot, read coordinates off the image, act, screenshot again to confirm.

## How it works

- **Image.** `trycua/cua-ubuntu` (CUA's Kasm Ubuntu desktop, published for arm64) with a small local layer on top: Playwright's Chromium (Google Chrome has no linux/arm64 build) and a startup script that skips upstream's per-boot `pip install --upgrade`. The layer is built on the first `start` and tagged `amux-computer:<hash of the recipe>`, so a recipe change rebuilds automatically. Recipe: `crates/amux-server/src/integrations/computer/Dockerfile`.
- **Driver.** The container runs CUA's `computer-server`. amux posts `{"command","params"}` to its `/cmd` HTTP endpoint from Rust. No Python on the host: the `cua-computer` SDK is a client of that same endpoint.
- **Ports.** computer-server, noVNC and a DevTools relay are published on `127.0.0.1` only, on Docker-chosen ports. `status` lists each sandbox's `vnc_url` if a human wants to watch.
- **State.** Docker is the registry: every container carries `amux-computer=<lane>`. The idle clock is a file per container under `~/.amux/computer/activity/`, so a server restart loses nothing.

## Signed-in Chromium (`open --profile`)

amux profiles are macOS Google Chrome user-data-dirs. Chrome encrypts cookie values with a key from the macOS keychain, which Linux Chromium cannot decrypt, so copying or mounting a profile would arrive signed out. Instead, `open --profile NAME` reads the decrypted cookies through the amux browser's CDP (`Storage.getCookies`), using the browser already running on that profile or a headless one started for the read and stopped after it. It then writes them into the sandbox Chromium with `Storage.setCookies`. The source profile is only read.

Cookies carry over. localStorage and IndexedDB do not, so a site that keeps its session there will still ask for a login.

## Limits and lifecycle

| Setting | Default | Scope |
|---|---|---|
| `AMUX_COMPUTER_MAX` | 2 running sandboxes fleet-wide | server.env |
| `AMUX_COMPUTER_MEMORY` | `4g` (swap capped at the same) | server.env |
| `AMUX_COMPUTER_CPUS` | `2` | server.env |
| `AMUX_COMPUTER_IDLE_S` | `900`; `0` disables idle stop | server.env |
| `AMUX_COMPUTER_BASE_IMAGE` | `trycua/cua-ubuntu:latest` | server.env |
| `AMUX_COMPUTER` | on; `0` refuses `start` | worker > group > global |
| `AMUX_COMPUTER_COLIMA_AUTOSTART` | on for the sandbox's own VM (`amux-computer`), off for any other profile; `1` or `0` decides | worker > group > global |
| `AMUX_COMPUTER_COLIMA_PROFILE` | `amux-computer`, created at 2 CPUs, 6 GB and 30 GB disk on the first start | server.env |
| `AMUX_COMPUTER_DOCKER_CONTEXT` | `colima-<profile>`; any docker context, such as `desktop-linux` | server.env |

The sandbox's docker commands use that context and ignore the server's own `DOCKER_CONTEXT` and `DOCKER_HOST`, which are set for workers. Before 2026-12-22 the sandbox followed them, and a `DOCKER_CONTEXT` naming a colima profile that did not exist stopped `amux computer start` for every worker.

The `computer-sandbox-reaper` job runs every 60s (`AMUX_COMPUTER_REAP_TICK_S`) and removes, by label only: idle sandboxes, exited ones, a second sandbox for one lane (keeps the newest), and any whose label names no lane. It never starts Docker. Screenshots keep the newest 30 per lane; the response reports how many were pruned.

Every start, reuse, refusal, stop and reap logs one `[computer] verdict=...` line in `~/.amux/logs/server-rs.log`. The mac cleanup tick prints a `computer sandboxes:` line beside the lima disk report.
