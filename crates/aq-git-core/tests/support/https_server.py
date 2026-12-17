"""Loopback HTTPS Git fixture; credentials stay in temporary private files."""
import base64
import hashlib
import hmac
import http.server
import json
import os
import select
import socket
from pathlib import Path
import ssl
import subprocess
import sys
import threading
import time
from urllib.parse import parse_qs, urlsplit

root = Path(sys.argv[1])
signing_key = os.urandom(32)
app_path = "/fixture/authorized.git"


def event(name):
    with (root / "events").open("a") as stream:
        stream.write(name + "\n")


def signature(oid, expiry):
    return hmac.new(signing_key, f"{oid}:{expiry}".encode(), hashlib.sha256).hexdigest()


def mode():
    path = root / "lfs-mode"
    return path.read_text() if path.exists() else "available"


class QuietHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, status, content=b"", headers=()):
        self.send_response(status)
        for key, value in headers:
            self.send_header(key, value)
        self.send_header("Content-Length", str(len(content)))
        self.end_headers()
        self.wfile.write(content)


class Objects(QuietHandler):
    def do_POST(self):
        event("batch_redirect_with_auth" if self.headers.get("Authorization")
              else "batch_redirect_without_auth")
        self.reply(403)

    def do_GET(self):
        if self.headers.get("Authorization"):
            event("object_origin_received_authorization")
            self.reply(403)
            return
        url = urlsplit(self.path)
        oid = url.path.removeprefix("/objects/")
        if not valid_oid(oid):
            self.reply(404)
            return
        query = parse_qs(url.query)
        try:
            expiry = int(query["expires"][0])
            signed = query["signature"][0]
        except (KeyError, ValueError, IndexError):
            self.reply(403)
            return
        if expiry <= time.time() or not hmac.compare_digest(signed, signature(oid, expiry)):
            event("object_action_denied")
            self.reply(403)
            return
        path = root / "assets" / oid
        if not path.is_file():
            self.reply(404)
            return
        if mode() == "corrupt":
            self.reply(200, b"x" * path.stat().st_size)
            return
        event("verified_fixture_action")
        self.reply(200, path.read_bytes())


def valid_oid(value):
    return isinstance(value, str) and len(value) == 64 and all(ch in "0123456789abcdef" for ch in value)


def action(oid):
    expiry = int(time.time()) + (60 if mode() != "expired" else -60)
    return f"https://127.0.0.1:{objects.server_port}/objects/{oid}?expires={expiry}&signature={signature(oid, expiry)}"



class Handler(QuietHandler):

    def do_GET(self):
        if self.path.startswith(("/repo.git/info/lfs/redirect/", app_path + "/info/lfs/redirect/")):
            oid = self.path.rsplit("/", 1)[1]
            self.reply(307, headers=(("Location", action(oid)),))
        else:
            self.serve_git()

    def do_POST(self):
        if self.path in ("/repo.git/info/lfs/objects/batch", app_path + "/info/lfs/objects/batch"):
            self.batch()
        elif self.path.endswith("/objects/batch"):
            self.reply(404)
        else:
            self.serve_git()

    def batch(self):
        if not self.authenticated():
            return
        event("authenticated_batch")
        if mode() == "batch-denied":
            self.reply(403)
            return
        if mode() == "batch-redirect":
            self.reply(307, headers=(("Location", f"https://127.0.0.1:{objects.server_port}/batch"),))
            return
        length = int(self.headers.get("Content-Length", 0))
        if not 0 < length <= 1_048_576:
            self.reply(400)
            return
        request = json.loads(self.rfile.read(length))
        if request["operation"] != "download":
            self.reply(403)
            return
        result = []
        for item in request["objects"]:
            oid, size = item["oid"], item["size"]
            entry = {"oid": oid, "size": size}
            if not valid_oid(oid):
                self.reply(400)
                return
            path = root / "assets" / oid
            if not path.is_file() or path.stat().st_size != size or mode() == "missing":
                entry["error"] = {"code": 404, "message": "fixture object unavailable"}
            else:
                href = action(oid)
                if mode() == "redirect":
                    endpoint = (f"https://github.com{app_path}" if self.path.startswith(app_path)
                                else f"https://127.0.0.1:{server.server_port}/repo.git")
                    href = f"{endpoint}/info/lfs/redirect/{oid}"
                entry.update(authenticated=True, actions={"download": {"href": href}})
            result.append(entry)
        self.reply(200, json.dumps({"transfer": "basic", "objects": result}).encode(),
                   (("Content-Type", "application/vnd.git-lfs+json"),))

    def authenticated(self):
        expected = "Basic " + base64.b64encode(
            b"x-access-token:" + (root / "accepted-token").read_bytes().strip()
        ).decode()
        if self.headers.get("Authorization") != expected:
            self.send_response(401)
            self.send_header("WWW-Authenticate", 'Basic realm="fixture"')
            self.send_header("Content-Length", "0")
            self.end_headers()
            return False
        return True

    def serve_git(self):
        if not self.authenticated():
            return
        path, _, query = self.path.partition("?")
        if path.startswith(app_path + "/"):
            path = "/repo.git" + path[len(app_path):]
        if not path.startswith("/repo.git/"):
            self.reply(404)
            return
        length = int(self.headers.get("Content-Length", 0))
        body = self.rfile.read(length)
        env = {
            "PATH": "/usr/bin:/bin",
            "HOME": "/nonexistent",
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_PROJECT_ROOT": str(root),
            "GIT_HTTP_EXPORT_ALL": "1",
            "PATH_INFO": path,
            "QUERY_STRING": query,
            "REQUEST_METHOD": self.command,
            "CONTENT_TYPE": self.headers.get("Content-Type", ""),
            "CONTENT_LENGTH": str(length),
            "REMOTE_USER": "fixture",
            "REMOTE_ADDR": "127.0.0.1",
        }
        output = subprocess.run(
            [sys.argv[2], "http-backend"], input=body,
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env, check=True,
        ).stdout
        headers, body = output.split(b"\r\n\r\n", 1)
        fields = [line.decode().split(":", 1) for line in headers.split(b"\r\n")]
        status = next((int(value.strip().split()[0]) for key, value in fields if key.lower() == "status"), 200)
        self.send_response(status)
        for key, value in fields:
            if key.lower() != "status":
                self.send_header(key, value.strip())
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class LocalConnect(QuietHandler):
    """Route the canonical App host to the fixture while leaving HTTPS intact."""
    def do_CONNECT(self):
        if self.path != "github.com:443":
            self.reply(403)
            return
        with socket.create_connection(("127.0.0.1", server.server_port)) as peer:
            self.send_response(200)
            self.end_headers()
            sockets = (peer, self.connection)
            while True:
                ready, _, _ = select.select(sockets, (), (), 10)
                if not ready:
                    return
                for source in ready:
                    data = source.recv(64 * 1024)
                    if not data:
                        return
                    destination = peer if source is self.connection else self.connection
                    destination.sendall(data)


def https_server(handler):
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(root / "cert.pem", root / "key.pem")
    server.socket = context.wrap_socket(server.socket, server_side=True)
    return server


objects = https_server(Objects)
threading.Thread(target=objects.serve_forever, daemon=True).start()
server = https_server(Handler)
proxy = http.server.ThreadingHTTPServer(("127.0.0.1", 0), LocalConnect)
threading.Thread(target=proxy.serve_forever, daemon=True).start()
print(server.server_port, proxy.server_port, flush=True)
server.serve_forever()
