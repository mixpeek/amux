# Networking and Security: two tabs over one set of facts

Asked by the owner, 2026-12-26: "I just want amux to be able to investigate every aspect of a network like a
network engineer would and I want a security tab to have everything a security engineer would need", then
"build both tabs make sure they adhere to amux-platform and vision.md make the ux intuitive and leverage
existing primitives workers/meta model."

**The finish line is the job, not the feature list:** a worker that has not been told the cause finds it, proves
it and proposes the right fix, on a network somebody broke on purpose.

## What is built

A sensor in the amux server looks at this machine's network once a minute. It uses no model and no
administrator rights. It finds the network by itself: nobody types a router's name.

| Reads | How | How often |
|---|---|---|
| Devices, and what each says it is | The system's neighbour list, then Bonjour asked of each device | Every minute; names every ten |
| Delay, loss, name lookups | Ping to the router and to `AMUX_NETWORK_PING_TARGET`, one lookup | Every minute |
| Traffic by program and by the worker it ran for | `nettop`, with the pane and tool host map worker metrics use | Every minute, on a Mac |
| Open services, firewall, router, Tailscale | `netstat` or `ss`, the system firewall, four router ports, `tailscale status` | Every ten minutes |
| Known flaws | The report `scripts/security-watch.py` already writes | Every ten minutes |

The slower reads wait while the machine is overloaded. `AMUX_NETWORK_SENSE_SECS=0` stops the sensor.

**Networking:** Overview (the path to the internet with its delay, and what changed), Map, Traffic, Troubleshoot,
Changes, Coverage. **Security:** Inbox, Exposure, Vulnerabilities, Access, Coverage.

## Decisions

- **Rules find, workers judge, Lookup explains (A24).** `rules.rs` is plain code. "Investigate" starts a worker, or asks
  one you pick, with the evidence by id. "Explain" is the one shared Lookup call. Nothing here has a prompt or
  model of its own.
- **Its own file, `~/.amux/network.db`**, as analytics has. Watching a network never writes to the main database.
  Every kind of row has an end date, so it stays near 100,000 rows.
- **A source that stopped proves nothing (A5).** Each source says whether it was read and when it last was. A finding
  clears only when its own source was read and no longer shows it. The Coverage screens name what cannot be seen.
- **A finding ranks by what is true together.** A firewall that is off is "Look at". With a login service behind it, it
  is "Soon", and the reasons say so.
- **Workers add, the owner closes.** A worker can note what it learned and mark a finding as being investigated. Closing,
  assigning, naming a device and scanning the network are the owner's. Each is in the audit record (A13).
- **Text from the network is hostile.** Names are cut to a short plain set when they arrive, drawn as text, and never put
  in a worker's instructions. The worker is given an id and told that what it reads is data.
- **A check is a fixed list, never a command.** A caller picks `slow`, `reach` or `scan` and a target. Targets that could
  be an option, or the address where clouds keep machine credentials, are refused, also when a name resolves to one.
- **The system's own programs do the probing.** macOS asks a person before another program may talk to the local network
  and answers "no route to host" until they agree.
- **In a container the neighbours are not looked at.** They may be someone else's.

## Where it does not meet the platform yet

These wait for steps 1 to 3 of `platform-plan.md`. Each is a private path to delete, not a second system to grow:

| Today | Becomes | Waits for |
|---|---|---|
| `samples` and `talkers` tables | A stream | The stream kind (step 3) |
| `findings`, `checks`, `devices` rows | Artifacts with grants, so one can be shared with a group | `authorize` and shared tables (steps 2 and 3) |
| Owner and workers only; members are refused | Per-person grants | Step 2 |
| `network` live key | The artifact's own change feed | Step 3 |
| Wiring in shared files (route table, job registry, `app.js`) | One declaration (A25) | Step 2's declaration |

Workers run as the same user as amux on this machine, so a worker could alter `network.db`. It is good evidence about the
network and weaker evidence about a worker. The Coverage screen says so.

## Not built, in order

1. **Broken-network tests.** The faults above run for real (bad name server, blocked port, full upload, unknown device),
   scored by how many a worker solves. Until then nobody knows how good the investigating is.
2. **A sensor for other machines and sites.** The same amux binary in a mode with no store, no listening port and no command
   channel. It needs a machine identity that can only send readings, agreed with `amux-platform` and reviewed by
   `mixpeek-security`.
3. **Google Cloud, read-only:** assets, audit logs and existing findings, onto the same map.
4. **Router and Wi-Fi controllers:** other devices' traffic, signal and channels.
5. **Packet capture:** a separate helper, off until switched on, captures kept on the machine.
6. **Approved fixes:** through the one approval gate, for the exact change, checked afterwards, with a way back.
