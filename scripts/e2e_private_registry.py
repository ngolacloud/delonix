#!/usr/bin/env python3
"""A private OCI registry for the E2E battery: one token opens it, nothing else.

    e2e_private_registry.py <port-file> <token>

Listens on 127.0.0.1, writes the port, and answers as ghcr.io does: 401 with a
challenge, a token service that refuses a wrong login with 403, and tags,
manifests and blobs once the bearer is right. Kept in memory, and gone with it.
"""
import base64
import hashlib
import http.server
import json
import re
import sys

PORT_FILE, TOKEN = sys.argv[1:3]
BEARER = "bearer-" + hashlib.sha256(TOKEN.encode()).hexdigest()[:16]
BLOBS: dict[str, bytes] = {}
MANIFESTS: dict[tuple[str, str], bytes] = {}


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args):
        pass

    def answer(self, code, body=b"", **headers):
        self.send_response(code)
        for name, value in headers.items():
            self.send_header(name.replace("_", "-"), value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def serve(self):
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        path, _, query = self.path.partition("?")
        if path == "/token":
            login = self.headers.get("Authorization", "").removeprefix("Basic ")
            password = base64.b64decode(login or b"").decode().partition(":")[2]
            if password != TOKEN:
                return self.answer(403)
            return self.answer(200, json.dumps({"token": BEARER}).encode())
        if self.headers.get("Authorization") != f"Bearer {BEARER}":
            host = self.headers["Host"]
            return self.answer(401, WWW_Authenticate=f'Bearer realm="http://{host}/token",service="e2e"')
        if m := re.fullmatch(r"/v2/(.+)/tags/list", path):
            tags = [tag for repo, tag in MANIFESTS if repo == m[1]]
            return self.answer(200 if tags else 404, json.dumps({"tags": tags}).encode())
        if m := re.fullmatch(r"/v2/(.+)/manifests/(.+)", path):
            if self.command == "PUT":
                MANIFESTS[m[1], m[2]] = body
                return self.answer(201)
            found = MANIFESTS.get((m[1], m[2]))
            kind = "application/vnd.oci.image.manifest.v1+json"
            return self.answer(200, found, Content_Type=kind) if found else self.answer(404)
        if path.endswith("/blobs/uploads/"):
            return self.answer(202, Location=path + "1")
        if "/blobs/uploads/" in path:
            BLOBS[re.search(r"digest=([^&]+)", query)[1].replace("%3A", ":")] = body
            return self.answer(201)
        found = BLOBS.get(path.rpartition("/")[2])
        return self.answer(404) if found is None else self.answer(200, found)

    do_GET = do_HEAD = do_PUT = do_POST = do_PATCH = serve


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
with open(PORT_FILE, "w") as out:
    out.write(str(server.server_address[1]))
server.serve_forever()
