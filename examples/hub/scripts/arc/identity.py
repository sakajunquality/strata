"""Loopback bootstrap endpoint for one ARC pod in the isolated kind probe."""
import http.client
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit

origin = urlsplit(os.environ["ARC_ORIGIN"])
repo = os.environ["ARC_REPOSITORY"]


class Bootstrap(BaseHTTPRequestHandler):
    def do_POST(self):
        if self.path == f"/api/v3/repos/{repo}/actions/runners/registration-token":
            authorization = "Bearer " + Path("/identity/token").read_text().strip()
        elif self.path == "/api/v3/actions/runner-registration":
            authorization = self.headers.get("Authorization", "")
        else:
            self.send_error(404)
            return
        body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        transport = http.client.HTTPSConnection if origin.scheme == "https" else http.client.HTTPConnection
        conn = transport(origin.hostname, origin.port, timeout=10)
        try:
            conn.request("POST", self.path, body, {"Authorization": authorization, "Content-Type": "application/json"})
            response = conn.getresponse()
            payload = response.read()
            self.send_response(response.status)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(payload)
        finally:
            conn.close()


ThreadingHTTPServer(("127.0.0.1", 29419), Bootstrap).serve_forever()
