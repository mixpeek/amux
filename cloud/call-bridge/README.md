# Call bridge

Places the calls amux approves and holds the conversation: Twilio dials, the
call audio streams to the bridge over a WebSocket, and xAI's realtime voice
model talks (docs/design/phone-calls.md, which has the contract).

**You do not need to deploy it.** The code is
`crates/amux-server/src/api/calls_bridge.py`, and amux runs its own copy when a
call is dialed, public through Tailscale Funnel. Deploy it to a server only to
keep call audio off this machine's network. This folder holds the tests and the
server deployment.

amux sends no credential, so the bridge's address carries the secret:
`AMUX_CALL_BRIDGE_URL=https://cloud.amux.io/call-bridge/<BRIDGE_SECRET>`.

## Tests

    python3 cloud/call-bridge/test_controls.py     # no keys: a scripted voice and phone line

The other two need `XAI_API_KEY` and talk to xAI for real. Neither needs Twilio: the
test plays the phone line, with a second xAI voice as the restaurant host.

    python3 cloud/call-bridge/test_bridge.py       # the bridge alone, a stand-in amux
    python3 cloud/call-bridge/test_amux_e2e.py     # through a private amux server

## Deploy (cloud host)

    sudo install -D -m 644 ../../crates/amux-server/src/api/calls_bridge.py /opt/amux/call-bridge/bridge.py
    sudo install -m 600 /dev/null /etc/amux/call-bridge.env   # then fill in the keys
    sudo cp call-bridge.service /etc/systemd/system/amux-call-bridge.service
    sudo systemctl enable --now amux-call-bridge
    # add nginx-location.conf to the cloud.amux.io server block, then
    sudo nginx -t && sudo systemctl reload nginx

Needs `python3-aiohttp`. Logs: `/var/log/amux-call-bridge.log`, every call line
starts with `verdict=`.

On the Mac, set `AMUX_CALL_BRIDGE_URL` in `~/.amux/server.env`. A first real call
goes to the owner's own number.
