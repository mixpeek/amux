from http.server import BaseHTTPRequestHandler, HTTPServer
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        c = self.headers.get("Cookie", "")
        if "amux_door=member" in c:
            self.send_response(200); self.send_header("X-Door-User", "dana@example.com"); self.send_header("X-Amux-Member", "REAL-TOKEN")
        elif "amux_door=joiner" in c:                                                     # joined after the host was set up
            self.send_response(200); self.send_header("X-Door-User", "late@example.com"); self.send_header("X-Amux-Member", "LATE-TOKEN")
        elif "amux_door=password" in c:
            self.send_response(200); self.send_header("X-Door-User", "owner")
            self.send_header("X-Amux-Member", "")                                       # as door.py: sent, empty for the owner
            self.send_header("X-Amux-Front-Door-Owner", "REAL-PROOF")                   # the owner's proof
        else:
            self.send_response(401)
        self.send_header("Content-Length", "0"); self.end_headers()
HTTPServer(("127.0.0.1", int(__import__("os").environ["PORT"])), H).serve_forever()
