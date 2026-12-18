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


def signature(op, oid, expiry):
    return hmac.new(signing_key, f"{op}:{oid}:{expiry}".encode(), hashlib.sha256).hexdigest()


def mode():
    path = root / "lfs-mode"
    return path.read_text().strip() if path.exists() else "available"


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

    def read_body(self, max_bytes=64 * 1024 * 1024):
        if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
            chunks = bytearray()
            while True:
                line = self.rfile.readline(64).strip()
                if not line:
                    break
                size = int(line.split(b";", 1)[0], 16)
                if size == 0:
                    while self.rfile.readline(1024) not in (b"\r\n", b"\n", b""):
                        pass
                    break
                if len(chunks) + size > max_bytes:
                    return None
                chunks.extend(self.rfile.read(size))
                self.rfile.read(2)
            return bytes(chunks)
        length = int(self.headers.get("Content-Length", 0))
        if length < 0 or length > max_bytes:
            return None
        return self.rfile.read(length)

    def drop_connection(self):
        self.close_connection = True
        try:
            self.connection.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass


class Objects(QuietHandler):
    def verify_signed_action(self, expected_op, prefix):
        if self.headers.get("Authorization"):
            event("object_origin_received_authorization")
            self.reply(403)
            return None
        url = urlsplit(self.path)
        if not url.path.startswith(prefix):
            self.reply(404)
            return None
        oid = url.path.removeprefix(prefix)
        if not valid_oid(oid):
            self.reply(404)
            return None
        query = parse_qs(url.query)
        try:
            expiry = int(query["expires"][0])
            signed = query["signature"][0]
            if expected_op != "download" and query.get("op", [""])[0] != expected_op:
                raise KeyError("op")
        except (KeyError, ValueError, IndexError):
            self.reply(403)
            return None
        if expiry <= time.time() or not hmac.compare_digest(signed, signature(expected_op, oid, expiry)):
            event("object_action_denied")
            self.reply(403)
            return None
        return oid

    def do_POST(self):
        url = urlsplit(self.path)
        if url.path == "/batch":
            event("batch_redirect_with_auth" if self.headers.get("Authorization")
                  else "batch_redirect_without_auth")
            self.reply(403)
            return
        if url.path.startswith("/verify/"):
            oid = self.verify_signed_action("verify", "/verify/")
            if oid is None:
                return
            if mode() == "verify-denied":
                event("verify_action_denied")
                self.reply(403)
                return
            body = self.read_body(1_048_576)
            if body is None:
                self.reply(400)
                return
            try:
                payload = json.loads(body)
            except ValueError:
                self.reply(400)
                return
            path = root / "assets" / oid
            if (payload.get("oid") != oid
                    or not isinstance(payload.get("size"), int)
                    or not path.is_file()
                    or path.stat().st_size != payload["size"]
                    or hashlib.sha256(path.read_bytes()).hexdigest() != oid):
                self.reply(422)
                return
            event(f"verified_fixture_verify:{oid}")
            self.reply(200)
            return
        self.reply(404)

    def do_PUT(self):
        oid = self.verify_signed_action("upload", "/objects/")
        if oid is None:
            return
        if mode() == "upload-denied":
            event("upload_action_denied")
            # Consume the upload first so the client reads the 403 instead of a broken pipe.
            self.read_body()
            self.reply(403)
            return
        if mode() == "upload-interrupt":
            target_file = root / "lfs-interrupt-oid"
            target_oid = target_file.read_text().strip() if target_file.exists() else ""
            if not target_oid or target_oid == oid:
                length = int(self.headers.get("Content-Length", 0))
                if length > 0:
                    self.rfile.read(min(length, 4096))
                event(f"upload_interrupted:{oid}")
                self.drop_connection()
                return
        body = self.read_body()
        if body is None:
            self.reply(413)
            return
        if hashlib.sha256(body).hexdigest() != oid:
            self.reply(422)
            return
        assets = root / "assets"
        assets.mkdir(exist_ok=True)
        temp = assets / f".tmp-{oid}-{threading.get_ident()}"
        temp.write_bytes(body)
        os.replace(temp, assets / oid)
        event(f"verified_fixture_upload:{oid}")
        self.reply(200)

    def do_GET(self):
        oid = self.verify_signed_action("download", "/objects/")
        if oid is None:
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


def action(op, oid):
    expiry = int(time.time()) + (60 if mode() != "expired" else -60)
    sig = signature(op, oid, expiry)
    if op == "download":
        return f"https://127.0.0.1:{objects.server_port}/objects/{oid}?expires={expiry}&signature={sig}"
    if op == "upload":
        return f"https://127.0.0.1:{objects.server_port}/objects/{oid}?op=upload&expires={expiry}&signature={sig}"
    if op == "verify":
        return f"https://127.0.0.1:{objects.server_port}/verify/{oid}?op=verify&expires={expiry}&signature={sig}"
    raise ValueError(op)


class Handler(QuietHandler):

    def do_GET(self):
        if self.path.startswith(("/repo.git/info/lfs/redirect/", app_path + "/info/lfs/redirect/")):
            oid = self.path.rsplit("/", 1)[1]
            self.reply(307, headers=(("Location", action("download", oid)),))
        else:
            self.serve_git()

    def do_PUT(self):
        if self.path.startswith(("/repo.git/info/lfs/redirect-upload/", app_path + "/info/lfs/redirect-upload/")):
            oid = self.path.rsplit("/", 1)[1]
            self.reply(307, headers=(("Location", action("upload", oid)),))
        else:
            self.reply(405)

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
        body = self.read_body(1_048_576)
        if not body:
            self.reply(400)
            return
        request = json.loads(body)
        operation = request.get("operation")
        if operation not in ("download", "upload"):
            self.reply(403)
            return
        if operation == "upload" and mode() == "upload-batch-denied":
            self.reply(403)
            return
        if operation == "upload" and mode() == "upload-unauthorized":
            self.reply(401, headers=(("WWW-Authenticate", 'Basic realm="fixture"'),))
            return
        endpoint = (f"https://github.com{app_path}" if self.path.startswith(app_path)
                    else f"https://127.0.0.1:{server.server_port}/repo.git")
        result = []
        for item in request["objects"]:
            oid, size = item["oid"], item["size"]
            if not valid_oid(oid) or not isinstance(size, int) or size < 0:
                self.reply(400)
                return
            entry = {"oid": oid, "size": size}
            path = root / "assets" / oid
            if operation == "download":
                if not path.is_file() or path.stat().st_size != size or mode() == "missing":
                    entry["error"] = {"code": 404, "message": "fixture object unavailable"}
                else:
                    href = action("download", oid)
                    if mode() == "redirect":
                        href = f"{endpoint}/info/lfs/redirect/{oid}"
                    entry.update(authenticated=True, actions={"download": {"href": href}})
            else:
                if mode() == "upload-item-denied":
                    entry["error"] = {"code": 403, "message": "fixture upload denied"}
                elif path.is_file() and path.stat().st_size == size:
                    event(f"upload_already_present:{oid}")
                else:
                    upload_href = action("upload", oid)
                    if mode() == "redirect":
                        upload_href = f"{endpoint}/info/lfs/redirect-upload/{oid}"
                    entry.update(
                        authenticated=True,
                        actions={
                            "upload": {"href": upload_href},
                            "verify": {"href": action("verify", oid)},
                        },
                    )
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
        body = self.read_body()
        if body is None:
            self.reply(413)
            return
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
            "CONTENT_LENGTH": str(len(body)),
            "REMOTE_USER": "fixture",
            "REMOTE_ADDR": "127.0.0.1",
        }
        output = subprocess.run(
            [sys.argv[2], "http-backend"], input=body,
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env, check=True,
        ).stdout
        drop_marker = root / "git-push-drop-response"
        if path.endswith("/git-receive-pack") and drop_marker.exists():
            try:
                drop_marker.unlink()
            except FileNotFoundError:
                pass
            event("git_push_applied_response_dropped")
            self.drop_connection()
            return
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
