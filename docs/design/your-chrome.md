# Your own Chrome, with amux on another machine

Status: plan, 2026-12-26. Nothing here is built.

The owner, 2026-12-26 (MSG-168406): when amux runs on a server, a person on another machine should be able to
do their work in their own Chrome, and have the server's browser reflect it. "Maybe they need to be in the
same network via VPN, Tailscale, or something."

## The recommendation

**Let the person's Chrome be one of the places a worker's browser can live.** A small Chrome extension on their
machine connects out to amux. A worker then works in a tab of that Chrome, in a tab group named amux, and the person
sees it happen and can click in it at any time. There is one page, so there is nothing to keep in step.

The server's own browser stays the default for work that must go on while the laptop is closed. A page can be
moved between the two: "Continue in my Chrome" and "Send to amux".

A shared network is not needed. The extension calls the server over https, the way the dashboard does. A server
with no public address needs one the laptop can reach, and Tailscale is the easiest way to give it one.

## What a person does

1. In amux: **Browser > Use my Chrome**. It gives a link to the extension and a code that works once.
2. In Chrome: add the extension, enter the code. The Browser tab now shows "Ann's Chrome, connected".
3. A worker that needs a site only Ann is signed in to asks: "Open github.com in your Chrome?" Allow once, always
   for this site, or no.
4. The page opens in Ann's amux tab group. She can watch, take over by clicking in it, or press Stop.
5. When she closes the laptop, the worker goes on in the server's browser, on the same address.

## What was compared

| Way | Sign-ins, passkeys, home address | Laptop closed | What it exposes | Verdict |
|---|---|---|---|---|
| **A. Extension connects out** (recommended) | All work, it is their Chrome | Goes on in the server's browser | Only tabs in the amux group, on allowed sites | Build |
| **B. Live view of the server's browser** (built: `browser_live.rs`) | Sign in once on the server | Goes on | Nothing on the laptop | Keep, as the default |
| **C. Copy sign-ins to the server** (built for one machine: `browser_login_sync.rs`) | Cookies only. Fails where a site ties the session to a device | Goes on | Live sign-ins leave the laptop | Offer per site, with a yes |
| **D. Chrome's own remote debugging, through a tunnel** (`amux cdp relay` does it on one Mac) | All work | Stops | Every tab, cookie and saved session in the profile | Use to try the idea, do not ship |
| **E. Two browsers mirroring each other** | Two sessions on every site | Goes on | Live sign-ins leave the laptop | Reject |
| **F. Remote desktop of the laptop** | All work | Stops | The whole screen | Reject |

**Why not mirror (E).** It is the closest reading of the request and the worst result. A click repeated in two browsers
buys twice, sends twice and posts twice. Two pages with the same address differ as soon as either one is typed in.
Many sites end one session when the other appears. A handoff gives what is wanted, the same work seen in both places,
with one page doing it.

**Why not copy sign-ins everywhere (C).** Chrome is moving sites to sessions tied to the device: a short cookie that is
renewed with a key the machine's hardware will not give out. It is on by default for Google Workspace on Windows
since May 2026, with the Mac to follow. A copied cookie should stop working when it is next renewed (our reading; Google's page does not
describe the case). Copying is a convenience for some sites and will cover fewer over time.

**Why not Chrome's debugging port (D).** Since Chrome 136 the port is refused on a person's normal profile. Since Chrome
144 the switch at `chrome://inspect` works there, and asks for permission in a dialog. It hands over the whole profile.

## How it fits what we have

```
 laptop                                           amux server
 +------------------------------+                 +------------------------------------------+
 | Chrome                       |   wss, opened   | /api/browser/link                        |
 |  amux tab group              |   by the laptop |   |                                      |
 |   tab <- chrome.debugger <-- extension ------> | linked browser: 127.0.0.1:<port>         |
 |  every other tab: not seen   |                 |   answers as a Chrome does               |
 +------------------------------+                 |   |                                      |
                                                  | live view, take over, state, pop-ups,    |
                                                  | overrides, trace: the same code          |
                                                  +------------------------------------------+
```

The Hyperbrowser plug-in (`integrations/hosted_browser.rs`) already puts a remote browser behind a local DevTools
address, so that everything above it needs no change. The linked browser is a second user of that part, with the
extension at the far end in place of the service. A profile that lives there is marked in its folder, as a hosted one
is.

**Checked: the extension can carry what amux sends.** Of the 44 DevTools commands and events in our browser code, the
page ones (`Runtime`, `Input`, `Page`, `Emulation`, `DOM`) are in the set Chrome allows an extension. Fourteen are about
tabs and windows (`Target.*`, `Browser.*`) and are answered with `chrome.tabs` and `chrome.windows`. Three read or
write cookies, and the extension refuses those.

**It stays connected.** An extension's socket keeps it awake since Chrome 116 if a message passes within 30 s. We send
one every 20 s, and connect again after sleep.

**Speed.** A step costs one round trip to the laptop. Hyperbrowser measured 340 ms a step from here on 2026-12-26, and a
laptop near its server should be well under that. `batch` already sends up to 25 steps in one trip.

## Safety

This reaches into someone's real, signed-in browser, so the limits are kept **by the extension on the laptop**. A server that
is broken into must not become a way into every laptop connected to it.

- **Only the amux group.** The extension lists, reads and drives tabs in that group and no others. A person puts a tab in by
  dragging it there or pressing the button. The rest are not named to the server, not even a count.
- **Allowed sites.** Each new site asks on the laptop. Banks, password managers, account-security pages and `chrome://` are
  refused until the person adds them by hand.
- **A short list of commands.** The extension passes the commands amux uses and refuses the rest. No cookies, no saved
  passwords, no download folder, no other extensions.
- **One person, their workers.** The link belongs to the person who paired it. Their workers may use it if the
  browser scope lets them; another person's never can.
- **Pairing.** A code that works once and ends in five minutes. The laptop makes a key pair that cannot be exported, and signs in
  with it each time. Removing the device in Settings ends the link at once.
- **Always visible, one press to stop.** Chrome shows its own bar on every window while a page is driven. The extension's
  button stops everything and works with the server unreachable.
- **The rules on sending stay.** The outbound hold and the submit check run on the server, as for every browser.
- **The network is not the lock.** Being on the tailnet gives an address, and pairing is still required.

## The network

| Server | Address the laptop uses |
|---|---|
| amux Cloud | Its https address. Nothing to set up |
| Your own server with a domain | The same https address as the dashboard |
| Your own server, private | Tailscale on both, and `tailscale serve` for an https name. Any VPN with a trusted certificate does the same |

The laptop opens the connection, so it needs no open port and no firewall change.

## Who gets the page

A worker's start picks in this order, and a person or a scope can name one:

1. A profile on the server that is signed in to the site.
2. The person's Chrome, when it is connected and the site is allowed there.
3. Hyperbrowser, where it is the choice, for a site nobody is signed in to.
4. The server's own browser.

## When the laptop closes

The owner, 2026-12-26: "server should continue, if a clients browser closes thats the point". So the work moves to
the server's browser by itself and goes on there, sending and changing things included, under the same outbound hold
as always.

- **The page opens again at its last address.** What was typed and not sent is lost with the tab, so the worker is told,
  reads the page and fills it in again.
- **A step that was under way is never run again by itself.** It may have happened: the worker is told that, and looks
  before it acts. That rule is in the route driver already.
- **A site only the person is signed in to** opens signed out on the server. The worker uses that site's sign-in if the
  person allowed a copy, and otherwise goes on with the rest and keeps that one part for when the laptop is back.
- **When the laptop is back** the page stays where it is. The person can press "Continue in my Chrome".

## Passkeys on the server's browser

Chrome has an interface made for remote desktops (`chrome.webAuthenticationProxy`) that passes a passkey request from
a remote browser to the person's machine. With it, someone could sign in to the *server's* browser with the Touch ID
on their laptop. One developer reports that the website then rejects the key for coming from the wrong address, so this is an
experiment for later and nothing above depends on it.

## Order of work

Each step is useful alone and has a test that can fail.

1. **Try the idea with no extension.** Run the existing relay on a laptop against a separate test Chrome profile, and let a server
   on the tailnet use it. *Passes when* a worker finishes a three-page task there, and the time per step is written down.
2. **The linked browser on the server.** Take the shared part out of `hosted_browser.rs`; add `/api/browser/link` and pairing.
   *Passes when* the hosted browser's checks still pass, and pass again with a stand-in for the extension.
3. **The extension.** Group, allowed sites, short command list, Stop. *Passes when* a server that sends forbidden commands gets
   refusals for each one, and never learns the address of a tab outside the group.
4. **Handoff.** "Continue in my Chrome" opens the same address there. "Send to amux" opens it on the server, and offers to copy
   that one site's sign-in, with a yes each time. *Passes when* a half-filled form is never submitted by a handoff.
5. **When the laptop closes.** The work goes on in the server's browser. *Passes when* closing the lid in the middle of a
   three-page task still finishes it, and closing it in the middle of a click produces no second click.
6. **Give it to people.** In the Chrome Web Store as "amux", published by Mixpeek, and by company policy for a team. The
   same day, link it from the README (Apps) and the amux.io homepage. The links go in once the listing answers, never before.
7. **Later.** Passkeys for the server's browser; video in place of pictures for the live view on slow links.

Step 2 waits for the Hyperbrowser plug-in to land, since it is built from it.

## Decided by the owner (2026-12-26)

- When the laptop closes, the server goes on.
- The listing is named amux, under Mixpeek's name, and is linked from the README and the homepage.

Still needs the owner: the Web Store developer account (its sign-up, fee and terms), and pressing Publish on the listing.

## Sources

- What an extension may drive, and the bar it shows: https://developer.chrome.com/docs/extensions/reference/api/debugger
- Keeping an extension's socket open: https://developer.chrome.com/docs/extensions/how-to/web-platform/websockets
- The debugging port on a normal profile (Chrome 136): https://developer.chrome.com/blog/remote-debugging-port
- Connecting to a running Chrome (Chrome 144): https://developer.chrome.com/docs/devtools/agents/use-cases/auto-connect
- Sessions tied to a device: https://developer.chrome.com/docs/web-platform/device-bound-session-credentials and
  https://workspaceupdates.googleblog.com/2026/05/prevent-account-takeovers-with-DBSC-now-generally-available-in-the-Chrome-browser-for-Windows.html
- Passkeys for remote desktops: https://developer.chrome.com/docs/extensions/reference/api/webAuthenticationProxy
- The same extension idea elsewhere: https://github.com/microsoft/playwright-mcp (the person picks the tab)
- Copying sign-ins to a cloud browser elsewhere: https://docs.browser-use.com/cloud/browser/sticky-identity.md
- A live view over WebRTC: https://www.kernel.sh/docs/browsers/live-view.md
- Why an extension with this permission needs tight limits: https://arxiv.org/abs/2305.11506
