#!/usr/bin/env python3
"""Send aq-server's source exchange requests over its private aq-git socket."""
import argparse
import hashlib
import http.client
import json
import socket
import sys
from pathlib import Path


class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__("aq-git")
        self.path = path

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.connect(self.path)


def oid(hex_oid):
    return {"algorithm": "sha1", "hex": hex_oid}


def stream_verified(response, output, size, digest):
    sha256 = hashlib.sha256()
    with output.open("xb") as file:
        try:
            remaining = size
            while remaining:
                chunk = response.read(min(remaining, 65536))
                if not chunk:
                    raise ValueError("truncated body")
                file.write(chunk)
                sha256.update(chunk)
                remaining -= len(chunk)
            if response.read(1) or sha256.hexdigest() != digest:
                raise ValueError("body differs from the granted SHA-256 or length")
        except BaseException:
            output.unlink()
            raise


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("socket", "repository", "attempt", "base", "task-ref", "operation"):
        parser.add_argument("--" + arg, required=True)
    parser.add_argument("--generation", required=True, type=int)
    parser.add_argument("--try-ref")
    sub = parser.add_subparsers(dest="action", required=True)
    candidate = sub.add_parser("candidate")
    candidate.add_argument("artifact_handle")
    candidate.add_argument("source")
    upload = sub.add_parser("upload")
    upload.add_argument("source")
    upload.add_argument("sha256")
    upload.add_argument("input", type=Path)
    read = sub.add_parser("read")
    read.add_argument("revision")
    read.add_argument("retention_handle")
    read.add_argument("inventory_sha256")
    read.add_argument("sha256")
    read.add_argument("size", type=int)
    read.add_argument("output", type=Path)
    for operation in ("inspect", "lfs-manifest"):
        metadata = sub.add_parser(operation)
        metadata.add_argument("revision")
        metadata.add_argument("retention_handle")
        metadata.add_argument("--repository-identity", required=True)
    args = parser.parse_args()

    headers = {
        "AQ-Repository": args.repository,
        "AQ-Attempt": args.attempt,
        "AQ-Binding-Generation": str(args.generation),
        "AQ-Base": args.base,
        "AQ-Task-Ref": args.task_ref,
        "AQ-Operation": args.operation,
        "AQ-Max-Push-Bytes": str(10 * 1024**3),
    }
    if args.try_ref:
        headers["AQ-Try-Ref"] = args.try_ref
    prefix = f"/{args.repository}/aq-lfs"
    conn = UnixHTTP(args.socket)
    if args.action == "upload":
        length = str(args.input.stat().st_size)
        headers.update({
            "Content-Type": "application/octet-stream", "Content-Length": length,
            "AQ-LFS-Size": length, "AQ-LFS-Source": args.source,
        })
        with args.input.open("rb") as file:
            conn.request("PUT", f"{prefix}/objects/{args.sha256}", file, headers)
    else:
        headers["Content-Type"] = "application/json"
        if args.action == "candidate":
            body = {"artifact_handle": args.artifact_handle, "source": oid(args.source)}
        else:
            body = {"commit": oid(args.revision), "retention_handle": args.retention_handle}
            headers.update({"AQ-Source-Commit": args.revision,
                            "AQ-Source-Retention-Handle": args.retention_handle})
            if args.action == "read":
                body.update(inventory_sha256=args.inventory_sha256, sha256=args.sha256,
                            size=args.size)
        conn.request("POST", f"{prefix}/{args.action}", json.dumps(body), headers)

    with conn.getresponse() as response:
        if args.action == "read" and response.status == 200:
            expected = {
                "AQ-Attempt": args.attempt, "AQ-Repository": args.repository,
                "AQ-Binding-Generation": str(args.generation), "AQ-LFS-Source": args.revision,
                "AQ-LFS-Inventory": args.inventory_sha256, "AQ-LFS-SHA256": args.sha256,
                "Content-Length": str(args.size),
            }
            if any(response.getheader(key) != value for key, value in expected.items()):
                raise SystemExit("response differs from the authorized read")
            stream_verified(response, args.output, args.size, args.sha256)
            print(json.dumps(expected))
        elif args.action in ("inspect", "lfs-manifest") and response.status == 200:
            data = response.read(8 * 1024 * 1024 + 1)
            if (len(data) > 8 * 1024 * 1024
                    or response.getheader("Content-Length") != str(len(data))
                    or response.getheader("AQ-Manifest-SHA256") != hashlib.sha256(data).hexdigest()):
                raise SystemExit("metadata differs from the advertised digest or length")
            result = json.loads(data)
            expected = {"attempt_id": args.attempt, "repository_id": args.repository,
                        "repository_identity": args.repository_identity,
                        "binding_generation": args.generation, "commit": oid(args.revision),
                        "retention_handle": args.retention_handle}
            if any(result.get(key) != value for key, value in expected.items()):
                raise SystemExit("metadata differs from the authorized source")
            sys.stdout.buffer.write(data)
        else:
            print(response.read().decode())
        # 409 with a missing list is a pending operation and can be retried.
        return 0 if response.status == 200 else 2 if response.status == 409 else 1


if __name__ == "__main__":
    raise SystemExit(main())
