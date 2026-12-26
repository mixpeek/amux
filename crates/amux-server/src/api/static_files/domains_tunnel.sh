#!/usr/bin/env bash
# Keep this machine's Cloudflare Tunnel running, so amux domains reach it (domains_connection.rs).
#   domains_tunnel.sh TOKEN_FILE    install or update it
#   domains_tunnel.sh status | remove
# It is a service of its own, not a child of the amux server, so a deploy never drops a visitor.
set -euo pipefail
L=com.amux.domains-tunnel; PLIST="$HOME/Library/LaunchAgents/$L.plist"; UNIT="$HOME/.config/systemd/user/amux-domains-tunnel.service"
LOG="$HOME/.amux/logs/domains-tunnel.log"; mac() { [[ "$(uname)" == Darwin ]]; }
case "${1:-}" in
  status) if mac; then launchctl print "gui/$UID/$L" | grep -E "state|pid" ; else systemctl --user status amux-domains-tunnel --no-pager; fi; exit ;;
  remove) if mac; then launchctl bootout "gui/$UID/$L" || true; rm -f "$PLIST"; else systemctl --user disable --now amux-domains-tunnel; rm -f "$UNIT"; fi; exit ;;
esac
TOKEN="${1:?usage: tunnel.sh TOKEN_FILE | status | remove}"; TOKEN="$(cd "$(dirname "$TOKEN")" && pwd)/$(basename "$TOKEN")"; [[ -s "$TOKEN" ]] || { echo "FATAL: $TOKEN is empty" >&2; exit 1; }
BIN="$(command -v cloudflared || true)"; [[ -n "$BIN" ]] || { echo "FATAL: install cloudflared first (brew install cloudflared, or pkg.cloudflare.com)" >&2; exit 1; }
mkdir -p "$(dirname "$LOG")"; touch "$LOG"; WAS=$(($(wc -c < "$LOG") + 1))   # only what this start says counts
if mac; then
  mkdir -p "$(dirname "$PLIST")"
  cat > "$PLIST" <<XML
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>Label</key><string>$L</string>
<key>ProgramArguments</key><array><string>$BIN</string><string>tunnel</string><string>--no-autoupdate</string><string>run</string><string>--token-file</string><string>$TOKEN</string></array>
<key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>ThrottleInterval</key><integer>10</integer>
<key>StandardOutPath</key><string>$LOG</string><key>StandardErrorPath</key><string>$LOG</string></dict></plist>
XML
  launchctl bootout "gui/$UID/$L" 2>/dev/null || true; sleep 1; launchctl bootstrap "gui/$UID" "$PLIST"
else
  mkdir -p "$(dirname "$UNIT")"
  printf '[Unit]\nDescription=amux domains tunnel\nAfter=network-online.target\n[Service]\nExecStart=%s tunnel --no-autoupdate run --token-file %s\nRestart=always\nRestartSec=5\n[Install]\nWantedBy=default.target\n' "$BIN" "$TOKEN" > "$UNIT"
  systemctl --user daemon-reload; systemctl --user enable --now amux-domains-tunnel; systemctl --user restart amux-domains-tunnel
fi
for _ in $(seq 20); do tail -c "+$WAS" "$LOG" | grep "Registered tunnel connection" >/dev/null && { echo "tunnel connected"; exit 0; }; mac || { systemctl --user is-active -q amux-domains-tunnel && { echo "tunnel running"; exit 0; }; }; sleep 1; done
echo "the tunnel did not connect in 20 s; see $LOG" >&2; exit 1
