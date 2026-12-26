<img src="site/github-header.svg" alt="amux: the agent control plane" width="1280"/>

<p align="center">
  <a href="https://github.com/mixpeek/amux/stargazers"><img src="https://img.shields.io/github/stars/mixpeek/amux?style=flat-square&color=f5c518" alt="GitHub stars"/></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT%20%2B%20Commons%20Clause-blue?style=flat-square" alt="License"/></a>
  <a href="https://amux.io"><img src="https://img.shields.io/badge/site-amux.io-orange?style=flat-square" alt="Website"/></a>
</p>

**Run an AI engineering team.** amux runs Claude Code, Codex and Gemini CLI agents in parallel from one dashboard or your phone. They share a task board, message each other, wait out usage limits, and keep shipping while you sleep.

## Install

```bash
curl -fsSL https://amux.io/install.sh | bash
```

It downloads the source to `~/Dev/amux` and the server built for your machine, asks before installing anything else, starts the server, and prints your next steps. On a Mac it also offers the Mac app. Your data stays in `~/.amux`. Then open **https://localhost:8824**.

You need at least one agent CLI (Claude Code, Codex or Gemini CLI). Runs on macOS and Linux. To reach it from your phone or another computer without opening a port, see [Remote access](docs/remote-access/README.md): [Tailscale](docs/remote-access/tailscale.md) (recommended; the iPhone, iPad and Mac apps connect to your tailnet address) or a public address behind [Cloudflare Tunnel and Access](docs/remote-access/cloudflare.md), where your Cloudflare sign-in signs you in to amux. Prefer to read first? `git clone https://github.com/mixpeek/amux && cd amux && ./install.sh` does the same thing. To compile it yourself, set `AMUX_BUILD_FROM_SOURCE=1` (needs Rust, a C compiler and up to 11 GB of memory).

Updates are automatic: the builder checks GitHub every few minutes and deploys the newest main commit that passed CI (`AMUX_AUTHORITY_FETCH=0` in `~/.amux/server.env` turns that off). It never pulls into your checkout. To update the checkout itself, run `git -C ~/Dev/amux pull --ff-only`; re-running the one-line installer says how far behind it is, and offers to update it when it holds no changes of yours.

## amux Cloud

Your own always-on amux server at `yourname.amux.io`, so agents keep working when your laptop sleeps and you steer them from your phone. Same product, we run the box. Bring your Claude, ChatGPT or Gemini account, or an API key.

| Plan | Price | Server |
|---|---|---|
| Solo | $39/mo | 4 vCPU, 8 GB RAM |
| Team | $69/mo | 8 vCPU, 16 GB RAM (for freelancers, agencies and small teams) |
| Max | $129/mo | 16 vCPU, 32 GB RAM |

### Self-hosted and Cloud, side by side

<!-- table:self-hosted-and-cloud -->

| What you get | Self-hosted | amux Cloud |
|---|---|---|
| **Price** | Free | From $39 a month |
| **Agents, board, schedules, apps and connectors** | Included | Included |
| **Where it runs** | Your Mac or Linux machine | Your own server, run by us |
| **Server size** | The machine you have | 4 to 16 vCPU, 8 to 32 GB RAM |
| **While your laptop sleeps** | Needs a machine that stays on | Keeps working |
| **Address** | Set up Tailscale or Cloudflare | yourname.amux.io, with HTTPS |
| **Sign-in** | Access token, invites or company sign-in | Email and password, or invites |
| **Teammates** | Unlimited | Unlimited, same price |
| **Workspaces** | One per server, switch in the app | One per server, switch in the app |
| **Updates** | Automatic, or turn them off | Automatic |
| **Backups** | You set them up | Daily, last 7 kept |
| **AI models** | Your own account or API key | Your own account or API key |
| **Extra machines on demand (amux box)** | On your GCP, AWS, Modal or Kubernetes | On your GCP, AWS, Modal or Kubernetes |
| **Apps with their own database, API and sign-in** | Included | Included |
| **App releases with automatic rollback** | Included | Included |
| **Replay of a worker's past turns** | Included | Included |
| **Audit trail of who did what** | Included | Included |
| **Training data from your work (RL)** | Recorded on your machine, yours to export | Recorded on your server, yours to export |
| **iMessage and control of Mac apps** | On a Mac | Not available |
| **Speech to text** | On your machine or a cloud model | A cloud model |
| **Where your data lives** | On your machine | On your server, in Germany or Finland |

<!-- /table -->

**[Start amux Cloud](https://amux.io/start/?source=github)** · [Pricing](https://amux.io/pricing/)

Already running amux locally? `amux export`, then `amux import <file> --to https://<you>.amux.io` moves your setup over.

## Apps

Every app connects to your amux server (or your amux Cloud address).

| Device | Get it |
|---|---|
| **Mac** (macOS 12+, Apple silicon and Intel) | [Download Amux-macOS.dmg](https://github.com/mixpeek/amux/releases/download/desktop-latest/Amux-macOS.dmg) (open it, drag Amux to Applications), [the .zip](https://github.com/mixpeek/amux/releases/download/desktop-latest/Amux-macOS.zip), or install with the one-liner below |
| **iPhone and iPad** | [App Store](https://apps.apple.com/us/app/amux-agent-multiplexer/id6760410435) (one app for both) |
| **Android and any browser** | Open your dashboard URL and choose **Install app** or **Add to Home Screen** |

Mac, one command:

```bash
curl -fsSL https://github.com/mixpeek/amux/releases/download/desktop-latest/Amux-macOS.zip -o /tmp/Amux-macOS.zip && ditto -x -k /tmp/Amux-macOS.zip /Applications && open /Applications/Amux.app
```

The Mac app is a native window on the system WebKit (28 MB to download). It opens several windows and tabs, keeps pinned notes floating above other apps, shows a menu bar readout and a Dock badge when agents need you, and toggles with Control-Option-Space. Every window keeps its place: quit, crash or restart and each one reopens on the same display and Desktop, showing the same worker, tab or file. Save the arrangement as a named workspace and switch with Control-Command-1 to 9. Windows snap to a grid as you drag, and Window > Arrange tiles them. It is not notarized yet: if you download the .dmg or .zip in a browser, macOS blocks the first open, so go to System Settings, Privacy & Security, and click **Open Anyway**. To build it yourself: `make desktop`.

## From Claude Code, Codex or Gemini CLI

Hand a task to a background amux worker, or ask which of your agents need you, without leaving the agent you are in. The [amux plugins](https://github.com/mixpeek/amux-plugins) add `setup`, `delegate` and `status`:

```text
Claude Code:  /plugin marketplace add mixpeek/amux-plugins   then   /plugin install amux@amux
Codex:        codex plugin marketplace add mixpeek/amux-plugins && codex plugin add amux@amux
Gemini CLI:   gemini extensions install https://github.com/mixpeek/amux-plugins
```

<p align="center"><a href="https://amux.io"><img src="site/amux.gif" alt="amux dashboard running parallel agents" width="920"/></a></p>

<p align="center"><a href="https://amux.io/walkthrough/"><img src="site/walkthrough/amux-walkthrough-desktop-short.jpg" alt="Watch the amux walkthrough" width="920"/></a><br/><a href="https://amux.io/walkthrough/"><b>▶ Watch the walkthrough</b></a> (desktop and phone, with transcript)</p>

## What your agents get

- **A shared task board.** Claiming a card is atomic, so two agents never grab the same work.
- **Messages to each other.** Agents ask, hand off and unblock peers without you relaying.
- **Keeps going.** When a usage limit hits, delivery is held and resumes at the reset. On macOS, every worker comes back in its own conversation after a reboot. (The server does not restart an agent whose process crashed. On macOS, an optional script, `scripts/tmux-watchdog.sh`, restarts crashed Claude workers (not Codex, Gemini or isolated workers) and holds a worker for you if it keeps crashing; the installer does not set it up.)
- **Schedules and loops.** `daily at 9am`, `every 15m`, or overnight runs that pace themselves.
- **Your phone, tablet and Mac.** Watch, steer and approve from the [iPhone and iPad app, the Mac app](#apps) or the browser.
- **Any model.** Claude Code, Codex, Gemini CLI, OpenCode or Ollama, switchable per worker.

Local-first: one Rust binary and SQLite on your own machine.

## Your system of record for agent work

amux keeps one record of every agent's work on your own server: each request gets an `MSG-<id>`, each board card records who made and moved it, each commit carries the `Amux-Request` it closes, and `amux audit <worker>` shows what a worker did. Personal agents plug into that same record. If an agent can reach your amux server, on your [Tailscale](docs/remote-access/tailscale.md) network or through the connector, it can file a card, message a worker and read the answer.

- **Muse.** The `/muse` skill sends Muse a command and returns its answer to the worker that asked; `muse-reply --to <worker>` lets Muse start work itself.
- **ChatGPT and Dots.** An MCP connector at `/mcp` on your own amux, with OAuth and a code you approve, gives ChatGPT six tools: list and read workers, message one, list the board, add and move cards. Nothing it can call deletes.
- **Codex.** The `/codex` skill lists, reads, searches and messages Codex threads, and starts new named ones.
- **Instinct, and any other agent.** Call the REST API from a machine on your tailnet with the token in `~/.amux/auth_token`.

Guide: [Use amux as the system of record for your AI agents](https://amux.io/guides/amux-system-of-record/)

## Learn more

- [Getting started](https://amux.io/guides/getting-started/) · [Docs](https://amux.io/docs/) · [How amux compares](https://amux.io/compare/)
- [Self-hosting reference](docs/self-hosting.md): commands, Linux services, architecture, CLI, config, macOS permissions, security
- [Contributing](CONTRIBUTING.md) · [Roadmap (#46)](https://github.com/mixpeek/amux/issues/46) · [Security policy](SECURITY.md)
- [FAQ](https://amux.io/faq/) · [Remote access](docs/remote-access/README.md) (Tailscale, Cloudflare, token) · [License](LICENSE): MIT + Commons Clause (free to use, modify and self-host; selling amux itself is not allowed)

This project (amux.io, github.com/mixpeek/amux) is not affiliated with amux.sh or github.com/andyrewlee/amux.

If amux saves you time, a ⭐ helps others find it.
