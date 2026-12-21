#!/usr/bin/env python3
"""`amux import` on a 401: a refusal by amux behind the sign-in door is not called a wrong password.
Called by scripts/test-amux-box.sh with the path of the amux CLI."""
import http.server
import json
import os
import subprocess
import sys
import tempfile
import threading

CLI = sys.argv[1] if len(sys.argv) > 1 else os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "amux")


def run(body):
    seen = []

    class H(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            seen.append(self.path)
            self.rfile.read(int(self.headers.get("Content-Length") or 0))
            self.send_response(401)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *a):
            pass

    srv = http.server.HTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    with tempfile.NamedTemporaryFile("w", suffix=".amuxmove") as f:
        json.dump({"format": "amuxmove"}, f)
        f.flush()
        r = subprocess.run(["bash", CLI, "import", f.name, "--to", f"http://127.0.0.1:{srv.server_port}", "--user",
                            "o@example.test", "--yes"], capture_output=True, text=True, timeout=50,
                           env={**os.environ, "AMUX_IMPORT_PASSWORD": "seeded"})
    srv.shutdown()
    assert seen and seen[0].startswith("/api/move/import"), f"the import never reached the server: {r.stderr}"
    assert r.returncode != 0, "a refused import must fail"
    return r.stdout + r.stderr


amux = run(json.dumps({"error": "unauthorized", "reason": "member_session_ended"}).encode())
assert "member_session_ended" in amux and "Check --user" not in amux, amux
door = run(b'{"error":"sign in required"}')
assert "Check --user and the password" in door, door
print("PASS 2 checks (amux's own reason is shown; a wrong password still says so)")
