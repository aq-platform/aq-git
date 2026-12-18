"""Local unit and negative-path tests for scripts/release-bundle (stdlib only)."""

import contextlib
import gzip
import hashlib
import importlib.machinery
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT = REPO_ROOT / "scripts/release-bundle"
loader = importlib.machinery.SourceFileLoader("release_bundle", str(SCRIPT))
spec = importlib.util.spec_from_loader("release_bundle", loader)
release_bundle = importlib.util.module_from_spec(spec)
loader.exec_module(release_bundle)


def find_git():
    for candidate in (
        os.environ.get("AQ_GIT_TEST_GIT"),
        shutil.which("git"),
        "/usr/local/bin/git",
        "/usr/bin/git",
    ):
        if candidate and Path(candidate).is_file():
            return Path(candidate).resolve()
    raise RuntimeError("git executable not found")


FAKE_GIT_LFS_TEMPLATE = """#!/usr/bin/env python3
import hashlib, sys
from pathlib import Path
args = sys.argv[1:]
if args == ["version"]:
    print("git-lfs/{lfs_version} (GitHub; linux amd64; go 1.23.3; git ea47a34b)")
    raise SystemExit(0)
if len(args) == 3 and args[0] == "pointer" and args[1] == "--file":
    data = Path(args[2]).read_bytes()
    digest = hashlib.sha256(data).hexdigest()
    sys.stdout.write(f"version https://git-lfs.github.com/spec/v1\\noid sha256:{{digest}}\\nsize {{len(data)}}\\n")
    raise SystemExit(0)
raise SystemExit(2)
"""


FAKE_AQ_GIT_TEMPLATE = """#!/usr/bin/env python3
import json, sys
from pathlib import Path

CLI_VERSION = {cli_version!r}
WORKSPACE_VERSION = {workspace_version!r}
GIT_VERSION = {git_version!r}
GIT_LFS_VERSION = {git_lfs_version!r}
CAPABILITIES = {capabilities_json}
STRICT_POINTER = {strict_pointer!r}

args = sys.argv[1:]
if args == ["--version"]:
    print(CLI_VERSION)
    raise SystemExit(0)

op = args[-1]
req = json.loads(sys.stdin.read())
if op == "capabilities":
    resp = {{"protocol_version": 1, "request_id": req["request_id"], "ok": True, "result": CAPABILITIES}}
elif op == "lfs.probe":
    resp = {{
        "protocol_version": 1,
        "request_id": req["request_id"],
        "ok": True,
        "result": {{
            "git_version": GIT_VERSION,
            "git_lfs_version": GIT_LFS_VERSION,
            "strict_pointer": STRICT_POINTER,
        }},
    }}
else:
    resp = {{
        "protocol_version": 1,
        "request_id": req["request_id"],
        "ok": False,
        "error": {{"code": "unsupported_feature", "message": "stub", "details": {{}}, "retry": "manual"}},
    }}
print(json.dumps(resp))
raise SystemExit(0 if resp["ok"] else 1)
"""


def make_full_capabilities(workspace_version):
    example = json.loads((REPO_ROOT / "protocol/v1/examples/capabilities.response.json").read_text(encoding="utf-8"))
    ops = [op for op in example["result"]["operations"] if op != "recovery.clear-fence"]
    ops.extend(["service.health", "ref.show"])
    return {
        "protocol_version": 1,
        "state_format_version": 1,
        "artifact_format_version": 1,
        "version": workspace_version,
        "operations": ops,
        "direct_only_operations": ["recovery.clear-fence"],
        "git": {
            "object_formats": ["sha1"],
            "persistent_object_readers": True,
            "checkout_profile": "no_attributes_v1",
            "metadata_attributes": ["whitespace_diagnostics_v1", "lfs_pointers_v1"],
            "feature_profiles": ["no_attributes_v1", "lfs_v1"],
            "lfs": {
                "pointer_discovery": True,
                "smudge": False,
                "fetch": True,
                "read": "verified_raw_v1",
                "push": True,
                "source_exchange": "verified_range_v1",
                "source_inventory": "retained_revision_v1",
            },
            "checkpoint_author": True,
            "direct_submodules": "committed_declarations_v1",
            "gitlink_protection": "authorized_pin_update_v1",
            "historical_child_retention": "authorized_commit_v1",
            "credential_profiles": True,
            "credential_profile_labels": [],
            "credential_profile_config": "available",
        },
        "limits": {
            "request_bytes": 1048576,
            "response_bytes": 8388608,
            "diff_patch_bytes": 4194304,
            "diff_patch_max_paths": 2048,
            "diff_patch_path_bytes": 65536,
            "lfs_inventory_bytes": 4194304,
            "lfs_pointer_bytes": 1024,
        },
        "performance_acceptance": "not_certified",
    }


def rewrite_checksums(bundle_dir, commit, platform="linux-x86_64"):
    names = release_bundle.bundle_filenames(commit, platform)
    core = [names["archive"], names["binary"], names["capabilities"], names["build_record"]]
    pairs = []
    for asset in core:
        digest = release_bundle.sha256_file(bundle_dir / asset)
        (bundle_dir / f"{asset}.sha256").write_text(f"{digest}  {asset}\n", encoding="utf-8")
        pairs.append((asset, digest))
    (bundle_dir / names["checksums"]).write_text(
        "".join(f"{digest}  {name}\n" for name, digest in sorted(pairs)),
        encoding="utf-8",
    )


def update_bundle_json(bundle_dir, commit, filename, mutator, platform="linux-x86_64"):
    names = release_bundle.bundle_filenames(commit, platform)
    target = bundle_dir / filename
    data = json.loads(target.read_text(encoding="utf-8"))
    mutator(data)
    target.write_text(release_bundle.canonical_json(data), encoding="utf-8")
    # Keep cross-manifest references coherent when testing non-checksum failures.
    if filename == names["capabilities"]:
        cap_sha = release_bundle.sha256_file(target)
        rec_path = bundle_dir / names["build_record"]
        rec = json.loads(rec_path.read_text(encoding="utf-8"))
        rec["capability_manifest"]["sha256"] = cap_sha
        rec["capability_manifest"]["size_bytes"] = target.stat().st_size
        rec_path.write_text(release_bundle.canonical_json(rec), encoding="utf-8")
    summary_path = bundle_dir / names["summary"]
    summary = json.loads(summary_path.read_text(encoding="utf-8"))
    for key in (names["archive"], names["binary"], names["capabilities"], names["build_record"]):
        summary["digests"][key] = release_bundle.sha256_file(bundle_dir / key)
    rewrite_checksums(bundle_dir, commit, platform)
    summary["digests"][names["checksums"]] = release_bundle.sha256_file(bundle_dir / names["checksums"])
    summary_path.write_text(release_bundle.canonical_json(summary), encoding="utf-8")


class ReleaseBundleTests(unittest.TestCase):
    def setUp(self):
        self.git = find_git()
        self.temp = tempfile.TemporaryDirectory(prefix="aq-test-release-bundle-", dir="/tmp")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        for rel in (
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            ".gitignore",
            ".github/actions/setup-git-clients/install.sh",
            "scripts/release-manifest",
            "scripts/release-bundle",
        ):
            src = REPO_ROOT / rel
            dst = self.repo / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(src, dst)
        shutil.copytree(REPO_ROOT / "protocol", self.repo / "protocol")
        env = release_bundle.clean_env(release_bundle._git_author_env())
        subprocess.check_call([str(self.git), "init", "-b", "main"], cwd=self.repo, env=env, stdout=subprocess.DEVNULL)
        subprocess.check_call([str(self.git), "add", "."], cwd=self.repo, env=env)
        subprocess.check_call(
            [str(self.git), "commit", "-m", "fixture snapshot"],
            cwd=self.repo,
            env=env,
            stdout=subprocess.DEVNULL,
        )
        self.commit = subprocess.check_output(
            [str(self.git), "rev-parse", "HEAD"], cwd=self.repo, env=env, text=True
        ).strip()
        self.git_version = subprocess.check_output([str(self.git), "--version"], text=True).strip()
        self.workspace_version = release_bundle.parse_cargo_metadata(self.repo)["workspace_version"]
        self.fake_lfs = self._write_fake_lfs("3.6.1")
        self.builder = self._write_builder()

    def _write_fake_lfs(self, version, name="git-lfs"):
        path = self.root / name
        path.write_text(FAKE_GIT_LFS_TEMPLATE.format(lfs_version=version), encoding="utf-8")
        path.chmod(0o755)
        return path

    def _write_builder(self, cli_version=None, capabilities=None, strict_pointer=True, name="builder.py"):
        caps = capabilities if capabilities is not None else make_full_capabilities(self.workspace_version)
        cli_ver = cli_version or f"aq-git {self.workspace_version}"
        stub = FAKE_AQ_GIT_TEMPLATE.format(
            cli_version=cli_ver,
            workspace_version=self.workspace_version,
            git_version=self.git_version,
            git_lfs_version="git-lfs/3.6.1 (GitHub; linux amd64; go 1.23.3; git ea47a34b)",
            capabilities_json=repr(caps),
            strict_pointer=strict_pointer,
        )
        builder_path = self.root / name
        builder_path.write_text(
            "#!/usr/bin/env python3\n"
            "import sys\n"
            "from pathlib import Path\n"
            f"STUB = {stub!r}\n"
            "out = Path(sys.argv[2])\n"
            "out.write_text(STUB, encoding='utf-8')\n"
            "out.chmod(0o755)\n"
            "print('built stub aq-git')\n",
            encoding="utf-8",
        )
        builder_path.chmod(0o755)
        return builder_path

    def run_cli(self, *argv):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = release_bundle.main(list(argv))
        return code, out.getvalue(), err.getvalue()

    def build_valid_bundle(self, subdir="bundle", builder=None, git_lfs=None):
        out_dir = self.root / subdir
        code, stdout, stderr = self.run_cli(
            "build",
            "--source-dir", str(self.repo),
            "--output-dir", str(out_dir),
            "--git-executable", str(self.git),
            "--git-lfs-executable", str(git_lfs or self.fake_lfs),
            "--skip-live-scenarios",
            "--test-builder", str(builder or self.builder),
        )
        self.assertEqual(code, 0, stderr)
        return out_dir, json.loads(stdout)

    def test_clean_build_produces_reproducible_verified_bundle(self):
        bundle_a, summary_a = self.build_valid_bundle("bundle-a")
        bundle_b, summary_b = self.build_valid_bundle("bundle-b")
        names = release_bundle.bundle_filenames(self.commit, "linux-x86_64")

        # Exact deterministic source archive across clean builds of the same commit.
        self.assertEqual(summary_a["digests"][names["archive"]], summary_b["digests"][names["archive"]])
        self.assertEqual(summary_a["source_revision"], self.commit)
        self.assertEqual(summary_a["cli_version"], f"aq-git {self.workspace_version}")
        self.assertTrue(summary_a["consumer_retrieval"]["forbid_moving_tags"])
        self.assertTrue(summary_a["consumer_retrieval"]["forbid_unauthenticated_downloads"])

        # Independent sha256sum checks pass.
        subprocess.check_call(["sha256sum", "-c", names["checksums"]], cwd=bundle_a, stdout=subprocess.DEVNULL)
        for asset in (names["archive"], names["binary"], names["capabilities"], names["build_record"]):
            subprocess.check_call(["sha256sum", "-c", f"{asset}.sha256"], cwd=bundle_a, stdout=subprocess.DEVNULL)

        # Sanitization: embedded development manifest must not leak temp checkout paths.
        record = json.loads((bundle_a / names["build_record"]).read_text(encoding="utf-8"))
        self.assertEqual(record["development_manifest"]["binary"]["path"], names["binary"])
        self.assertNotIn(str(self.root), (bundle_a / names["summary"]).read_text(encoding="utf-8"))
        self.assertNotIn(str(self.root), (bundle_a / names["capabilities"]).read_text(encoding="utf-8"))

        # Consumer verify with explicit commit SHA and live binary probe passes.
        code, stdout, stderr = self.run_cli(
            "verify",
            "--bundle-dir", str(bundle_a),
            "--expected-commit", self.commit,
            "--git-executable", str(self.git),
            "--git-lfs-executable", str(self.fake_lfs),
            "--probe-binary",
            "--allow-test-provenance",
        )
        self.assertEqual(code, 0, stderr)
        verified = json.loads(stdout)
        self.assertEqual(verified["status"], "verified")
        self.assertEqual(verified["source_revision"], self.commit)
        self.assertGreaterEqual(verified["protocol_example_counts"]["requests"], 42)
        self.assertGreaterEqual(verified["protocol_example_counts"]["responses"], 42)
        self.assertGreaterEqual(verified["protocol_example_counts"]["errors"], 30)

    def test_release_manifest_backward_compatibility_and_optional_git_lfs(self):
        fake_bin = self.root / "bin-aq-git"
        fake_bin.write_text("#!/bin/sh\necho aq-git\n", encoding="utf-8")
        fake_bin.chmod(0o755)
        out_plain = self.root / "dev-plain.json"
        subprocess.check_call(
            [
                sys.executable,
                str(self.repo / "scripts/release-manifest"),
                "--require-clean",
                "--source-dir", str(self.repo),
                "--binary", str(fake_bin),
                "--git-executable", str(self.git),
                "--output", str(out_plain),
            ]
        )
        plain = json.loads(out_plain.read_text(encoding="utf-8"))
        self.assertEqual(plain["status"], "development_not_certified")
        self.assertEqual(plain["binary_source_binding"]["status"], "not_attested")
        self.assertNotIn("git_lfs_observed", plain["requirements"])

        out_lfs = self.root / "dev-lfs.json"
        subprocess.check_call(
            [
                sys.executable,
                str(self.repo / "scripts/release-manifest"),
                "--require-clean",
                "--source-dir", str(self.repo),
                "--binary", str(fake_bin),
                "--git-executable", str(self.git),
                "--git-lfs-executable", str(self.fake_lfs),
                "--output", str(out_lfs),
            ]
        )
        with_lfs = json.loads(out_lfs.read_text(encoding="utf-8"))
        self.assertEqual(with_lfs["requirements"]["git_lfs_minimum"], "3.6.1")
        self.assertIn("git-lfs/3.6.1", with_lfs["requirements"]["git_lfs_observed"])

    def test_dirty_working_tree_rejected_on_build(self):
        (self.repo / "untracked.txt").write_text("dirty\n", encoding="utf-8")
        code, _, stderr = self.run_cli(
            "build",
            "--source-dir", str(self.repo),
            "--output-dir", str(self.root / "dirty-out"),
            "--git-executable", str(self.git),
            "--git-lfs-executable", str(self.fake_lfs),
            "--skip-live-scenarios",
            "--test-builder", str(self.builder),
        )
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "dirty_source")

    def test_moving_tag_and_non_commit_rejected_by_verify(self):
        bundle_dir, _ = self.build_valid_bundle()
        for bad_ref in ("v0.2.0", "main", "latest", self.commit[:12], self.commit.upper()):
            with self.subTest(bad_ref=bad_ref):
                code, _, stderr = self.run_cli(
                    "verify",
                    "--bundle-dir", str(bundle_dir),
                    "--expected-commit", bad_ref,
                    "--allow-test-provenance",
                )
                self.assertEqual(code, 1)
                self.assertEqual(json.loads(stderr)["error"], "invalid_expected_commit")

    def test_live_scenarios_require_both_clients_and_fail_on_fixture_errors(self):
        bundle_dir, _ = self.build_valid_bundle()
        args = (
            "verify", "--bundle-dir", str(bundle_dir), "--expected-commit", self.commit,
            "--allow-test-provenance", "--run-live-scenarios", "--git-executable", str(self.git),
        )
        code, _, stderr = self.run_cli(*args)
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "invalid_arguments")

        # The binary double passes the capability probe. It fails the first live operation.
        code, _, stderr = self.run_cli(*args, "--git-lfs-executable", str(self.fake_lfs))
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "scenario_failed")

    def test_bookworm_verification_requires_live_scenarios_and_baseline(self):
        bundle_dir, _ = self.build_valid_bundle()
        args = (
            "verify", "--bundle-dir", str(bundle_dir), "--expected-commit", self.commit,
            "--allow-test-provenance", "--git-executable", str(self.git),
            "--git-lfs-executable", str(self.fake_lfs), "--require-bookworm",
        )
        code, _, stderr = self.run_cli(*args)
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "invalid_arguments")

        with mock.patch.object(release_bundle, "freedesktop_os_release", return_value={"ID": "ubuntu"}):
            code, _, stderr = self.run_cli(*args, "--run-live-scenarios")
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "runtime_mismatch")

        with (
            mock.patch.object(release_bundle, "freedesktop_os_release",
                              return_value={"ID": "debian", "VERSION_CODENAME": "bookworm"}),
            mock.patch.object(release_bundle.os, "confstr", return_value="glibc 2.36"),
            mock.patch.object(release_bundle, "run_live_scenarios", return_value={}) as scenarios,
        ):
            code, stdout, stderr = self.run_cli(*args, "--run-live-scenarios")
        self.assertEqual(code, 0, stderr)
        self.assertEqual(json.loads(stdout)["runtime"],
                         {"distribution": "debian", "codename": "bookworm", "libc": "glibc 2.36"})
        self.assertEqual(scenarios.call_args.args[0],
                         bundle_dir / f"aq-git-{self.commit}-linux-x86_64")

    def test_live_verification_rejects_substitution_and_loader_incompatibility(self):
        native = Path("/usr/bin/true").read_bytes()
        if not native.startswith(b"\x7fELF") or b"GLIBC_2.34\0" not in native:
            self.skipTest("requires a native GNU coreutils true linked with glibc 2.34 or newer")
        bundle_dir, _ = self.build_valid_bundle()
        names = release_bundle.bundle_filenames(self.commit, "linux-x86_64")
        binary = bundle_dir / names["binary"]
        args = (
            "verify", "--bundle-dir", str(bundle_dir), "--expected-commit", self.commit,
            "--allow-test-provenance", "--git-executable", str(self.git),
            "--git-lfs-executable", str(self.fake_lfs),
        )

        binary.write_bytes(native)
        code, _, stderr = self.run_cli(*args, "--run-live-scenarios")
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "checksum_mismatch")

        # Keep all hashes coherent so only execution can catch the unsupported symbol version.
        binary.write_bytes(native.replace(b"GLIBC_2.34\0", b"GLIBC_9.99\0"))
        digest = release_bundle.sha256_file(binary)
        update_bundle_json(bundle_dir, self.commit, names["capabilities"],
                           lambda data: data.__setitem__("binary_sha256", digest))
        update_bundle_json(bundle_dir, self.commit, names["build_record"],
                           lambda data: (
                               data["binary"].__setitem__("sha256", digest),
                               data["development_manifest"]["binary"].__setitem__("sha256", digest),
                           ))
        code, _, stderr = self.run_cli(*args)
        self.assertEqual(code, 0, stderr)
        code, _, stderr = self.run_cli(*args, "--run-live-scenarios")
        self.assertEqual(code, 1)
        error = json.loads(stderr)
        self.assertEqual(error["error"], "cli_identity_failed")
        self.assertIn("GLIBC_9.99' not found", error["message"])

    def test_hash_only_development_manifest_rejected_by_verify(self):
        bundle_dir, _ = self.build_valid_bundle()
        names = release_bundle.bundle_filenames(self.commit, "linux-x86_64")
        record_path = bundle_dir / names["build_record"]
        dev_only = json.loads(record_path.read_text(encoding="utf-8"))["development_manifest"]
        record_path.write_text(release_bundle.canonical_json(dev_only), encoding="utf-8")
        rewrite_checksums(bundle_dir, self.commit)
        code, _, stderr = self.run_cli(
            "verify",
            "--bundle-dir", str(bundle_dir),
            "--expected-commit", self.commit,
            "--allow-test-provenance",
        )
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "missing_source_binding")

    def test_missing_capabilities_fail_verify(self):
        names = release_bundle.bundle_filenames(self.commit, "linux-x86_64")
        mutations = [
            ("drop_retain_commit", lambda d: d["capabilities"]["operations"].remove("repo.retain_commit")),
            ("drop_submodules", lambda d: d["capabilities"]["operations"].remove("submodules")),
            ("disable_lfs_push", lambda d: d["capabilities"]["git"]["lfs"].__setitem__("push", False)),
            ("drop_source_inventory", lambda d: d["capabilities"]["git"]["lfs"].pop("source_inventory")),
            ("enable_smudge", lambda d: d["capabilities"]["git"]["lfs"].__setitem__("smudge", True)),
            ("drop_lfs_profile", lambda d: d["capabilities"]["git"]["feature_profiles"].remove("lfs_v1")),
            ("drop_historical_child", lambda d: d["capabilities"]["git"].pop("historical_child_retention")),
        ]
        for label, mutate in mutations:
            with self.subTest(case=label):
                bundle_dir, _ = self.build_valid_bundle(f"cap-{label}")
                update_bundle_json(bundle_dir, self.commit, names["capabilities"], mutate)
                code, _, stderr = self.run_cli(
                    "verify",
                    "--bundle-dir", str(bundle_dir),
                    "--expected-commit", self.commit,
                    "--allow-test-provenance",
                )
                self.assertEqual(code, 1)
                self.assertIn(json.loads(stderr)["error"], ("missing_capability", "capability_mismatch"))

    def test_stale_and_mismatched_files_fail_verify(self):
        names = release_bundle.bundle_filenames(self.commit, "linux-x86_64")

        # 1. Stale file from another commit present in bundle directory.
        b1, _ = self.build_valid_bundle("stale-extra")
        other_commit = "0" * 40 if self.commit != "0" * 40 else "1" * 40
        (b1 / f"aq-git-{other_commit}-linux-x86_64").write_bytes(b"stale")
        code, _, stderr = self.run_cli("verify", "--bundle-dir", str(b1), "--expected-commit", self.commit, "--allow-test-provenance")
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "stale_file")

        # 2. Tampered binary bytes caught by checksums.
        b2, _ = self.build_valid_bundle("tampered-bin")
        with (b2 / names["binary"]).open("ab") as fh:
            fh.write(b"\n# tampered\n")
        code, _, stderr = self.run_cli("verify", "--bundle-dir", str(b2), "--expected-commit", self.commit, "--allow-test-provenance")
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "checksum_mismatch")

        # 3. Missing required file.
        b3, _ = self.build_valid_bundle("missing-file")
        (b3 / names["capabilities"]).unlink()
        code, _, stderr = self.run_cli("verify", "--bundle-dir", str(b3), "--expected-commit", self.commit, "--allow-test-provenance")
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "missing_bundle_file")

        # 4. Non-executable binary.
        b4, _ = self.build_valid_bundle("non-exec")
        (b4 / names["binary"]).chmod(0o644)
        code, _, stderr = self.run_cli("verify", "--bundle-dir", str(b4), "--expected-commit", self.commit, "--allow-test-provenance")
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "binary_mismatch")

        # 5. Source inventory changed during build (before != after).
        b5, _ = self.build_valid_bundle("source-drift")
        update_bundle_json(
            b5,
            self.commit,
            names["build_record"],
            lambda d: d["build_provenance"].__setitem__("source_inventory_after_sha256", "f" * 64),
        )
        code, _, stderr = self.run_cli("verify", "--bundle-dir", str(b5), "--expected-commit", self.commit, "--allow-test-provenance")
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "missing_source_binding")

        # 6. Cargo.lock mismatch.
        b6, _ = self.build_valid_bundle("lock-mismatch")
        update_bundle_json(
            b6,
            self.commit,
            names["build_record"],
            lambda d: d.__setitem__("cargo_lock_sha256", "0" * 64),
        )
        code, _, stderr = self.run_cli("verify", "--bundle-dir", str(b6), "--expected-commit", self.commit, "--allow-test-provenance")
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "lockfile_mismatch")

    def test_corrupt_archives_fail_verify(self):
        names = release_bundle.bundle_filenames(self.commit, "linux-x86_64")

        def replace_archive(bundle_dir, raw_bytes):
            archive = bundle_dir / names["archive"]
            archive.write_bytes(raw_bytes)
            new_sha = release_bundle.sha256_bytes(raw_bytes)
            update_bundle_json(
                bundle_dir,
                self.commit,
                names["capabilities"],
                lambda d: d.__setitem__("source_archive_sha256", new_sha),
            )
            update_bundle_json(
                bundle_dir,
                self.commit,
                names["build_record"],
                lambda d: d["archive"].__setitem__("sha256", new_sha),
            )

        # 1. Corrupt gzip bytes.
        b1, _ = self.build_valid_bundle("corrupt-gz")
        replace_archive(b1, b"not-a-gzip-stream")
        code, _, stderr = self.run_cli("verify", "--bundle-dir", str(b1), "--expected-commit", self.commit, "--allow-test-provenance")
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "corrupt_archive")

        # 2. Valid gzip wrapping invalid tar bytes.
        b2, _ = self.build_valid_bundle("corrupt-tar")
        replace_archive(b2, gzip.compress(b"invalid tar payload", mtime=0))
        code, _, stderr = self.run_cli("verify", "--bundle-dir", str(b2), "--expected-commit", self.commit, "--allow-test-provenance")
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "corrupt_archive")

        # 3. Tar archive with wrong embedded commit ID.
        b3, _ = self.build_valid_bundle("wrong-commit-tar")
        buf = io.BytesIO()
        wrong_commit = "a" * 40 if self.commit != "a" * 40 else "b" * 40
        with tarfile.open(fileobj=buf, mode="w:", format=tarfile.PAX_FORMAT, pax_headers={"comment": wrong_commit}) as tf:
            info = tarfile.TarInfo(f"aq-git-{self.commit}/README.md")
            info.size = 2
            tf.addfile(info, io.BytesIO(b"x\n"))
        replace_archive(b3, gzip.compress(buf.getvalue(), mtime=0))
        code, _, stderr = self.run_cli(
            "verify",
            "--bundle-dir", str(b3),
            "--expected-commit", self.commit,
            "--git-executable", str(self.git),
            "--allow-test-provenance",
        )
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "archive_commit_mismatch")

        # 4. Tar archive with matching commit ID but modified/missing file inventory.
        b4, _ = self.build_valid_bundle("inventory-tar")
        buf4 = io.BytesIO()
        with tarfile.open(fileobj=buf4, mode="w:", format=tarfile.PAX_FORMAT, pax_headers={"comment": self.commit}) as tf:
            info = tarfile.TarInfo(f"aq-git-{self.commit}/Cargo.toml")
            info.size = 2
            tf.addfile(info, io.BytesIO(b"x\n"))
        replace_archive(b4, gzip.compress(buf4.getvalue(), mtime=0))
        code, _, stderr = self.run_cli("verify", "--bundle-dir", str(b4), "--expected-commit", self.commit, "--allow-test-provenance")
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "archive_inventory_mismatch")

        # 5. Tar archive containing path traversal.
        b5, _ = self.build_valid_bundle("traversal-tar")
        buf5 = io.BytesIO()
        with tarfile.open(fileobj=buf5, mode="w:", format=tarfile.PAX_FORMAT, pax_headers={"comment": self.commit}) as tf:
            info = tarfile.TarInfo(f"aq-git-{self.commit}/../escape.txt")
            info.size = 2
            tf.addfile(info, io.BytesIO(b"x\n"))
        replace_archive(b5, gzip.compress(buf5.getvalue(), mtime=0))
        code, _, stderr = self.run_cli("verify", "--bundle-dir", str(b5), "--expected-commit", self.commit, "--allow-test-provenance")
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "corrupt_archive")

    def test_untrusted_provenance_and_client_requirements_fail_verify(self):
        names = release_bundle.bundle_filenames(self.commit, "linux-x86_64")

        # 1. Test provenance refused without --allow-test-provenance.
        b1, _ = self.build_valid_bundle("untrusted-prov")
        code, _, stderr = self.run_cli("verify", "--bundle-dir", str(b1), "--expected-commit", self.commit)
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "untrusted_provenance")

        # 2. git-lfs below minimum fails build.
        old_lfs = self._write_fake_lfs("3.5.0", name="git-lfs-old")
        code, _, stderr = self.run_cli(
            "build",
            "--source-dir", str(self.repo),
            "--output-dir", str(self.root / "old-lfs-out"),
            "--git-executable", str(self.git),
            "--git-lfs-executable", str(old_lfs),
            "--skip-live-scenarios",
            "--test-builder", str(self.builder),
        )
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "invalid_client_requirements")

        # 3. strict_pointer false fails build.
        bad_probe_builder = self._write_builder(strict_pointer=False, name="builder-bad-probe.py")
        code, _, stderr = self.run_cli(
            "build",
            "--source-dir", str(self.repo),
            "--output-dir", str(self.root / "bad-probe-out"),
            "--git-executable", str(self.git),
            "--git-lfs-executable", str(self.fake_lfs),
            "--skip-live-scenarios",
            "--test-builder", str(bad_probe_builder),
        )
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "invalid_client_requirements")

        # 4. CLI version mismatch fails build.
        bad_ver_builder = self._write_builder(cli_version="aq-git 0.0.1", name="builder-bad-ver.py")
        code, _, stderr = self.run_cli(
            "build",
            "--source-dir", str(self.repo),
            "--output-dir", str(self.root / "bad-ver-out"),
            "--git-executable", str(self.git),
            "--git-lfs-executable", str(self.fake_lfs),
            "--skip-live-scenarios",
            "--test-builder", str(bad_ver_builder),
        )
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "cli_identity_mismatch")

        # 5. Recorded Git version below minimum fails verify.
        b5, _ = self.build_valid_bundle("old-git-record")
        update_bundle_json(
            b5,
            self.commit,
            names["capabilities"],
            lambda d: d["requirements"].__setitem__("git_observed", "git version 2.40.0"),
        )
        update_bundle_json(
            b5,
            self.commit,
            names["build_record"],
            lambda d: d["requirements"].__setitem__("git_observed", "git version 2.40.0"),
        )
        code, _, stderr = self.run_cli("verify", "--bundle-dir", str(b5), "--expected-commit", self.commit, "--allow-test-provenance")
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "invalid_client_requirements")

    def test_sanitization_guard_rejects_secret_patterns(self):
        # Build synthetic test strings dynamically at runtime.
        secret_like = "sig" + "nature=" + ("a1b2c3d4" * 2)
        with self.assertRaises(release_bundle.BundleError) as ctx:
            release_bundle.check_sanitized({"url": f"https://example.test/obj?{secret_like}"}, "test")
        self.assertEqual(ctx.exception.code, "unsanitized_output")

        pem_marker = "-----BEGIN " + "PRIVATE KEY-----"
        with self.assertRaises(release_bundle.BundleError) as ctx2:
            release_bundle.check_sanitized({"note": pem_marker}, "test")
        self.assertEqual(ctx2.exception.code, "unsanitized_output")

    def test_protocol_example_validation_passes_repo_and_catches_corrupt_stream(self):
        files_map = {}
        for path in sorted((REPO_ROOT / "protocol/v1/examples").rglob("*")):
            if path.is_file():
                files_map[str(path.relative_to(REPO_ROOT))] = path.read_bytes()
        example_caps, counts = release_bundle.validate_protocol_examples_map(files_map)
        self.assertEqual(example_caps["result"]["git"]["historical_child_retention"], "authorized_commit_v1")
        self.assertGreaterEqual(counts["requests"], 42)
        self.assertGreaterEqual(counts["responses"], 42)
        self.assertEqual(counts["streams"], 1)

        corrupted = dict(files_map)
        corrupted["protocol/v1/examples/lfs-read.stream"] = corrupted["protocol/v1/examples/lfs-read.stream"] + b"x"
        with self.assertRaises(release_bundle.BundleError) as ctx:
            release_bundle.validate_protocol_examples_map(corrupted)
        self.assertEqual(ctx.exception.code, "invalid_protocol_example")

    def test_lfs_pointer_helper_matches_task_fixture_spec(self):
        v1 = bytes(range(256)) * 4096
        v2 = v1 + b"revision 2"
        p1, s1 = release_bundle._lfs_pointer(v1, self.fake_lfs)
        p2, s2 = release_bundle._lfs_pointer(v2, self.fake_lfs)
        self.assertEqual(len(v1), 1048576)
        self.assertEqual(len(v2), 1048586)
        self.assertEqual(s1, hashlib.sha256(v1).hexdigest())
        self.assertEqual(s2, hashlib.sha256(v2).hexdigest())
        self.assertNotEqual(s1, s2)
        self.assertEqual(p1, f"version https://git-lfs.github.com/spec/v1\noid sha256:{s1}\nsize 1048576\n")
        self.assertEqual(p2, f"version https://git-lfs.github.com/spec/v1\noid sha256:{s2}\nsize 1048586\n")

    def test_live_probe_capability_drift_and_symlink_binary_fail_verify(self):
        names = release_bundle.bundle_filenames(self.commit, "linux-x86_64")

        # 1. Live binary reports fewer capabilities than the signed/hashed manifest claims.
        b1, _ = self.build_valid_bundle("live-drift")
        drifted_caps = make_full_capabilities(self.workspace_version)
        drifted_caps["operations"].remove("submodules")
        drifted_stub = FAKE_AQ_GIT_TEMPLATE.format(
            cli_version=f"aq-git {self.workspace_version}",
            workspace_version=self.workspace_version,
            git_version=self.git_version,
            git_lfs_version="git-lfs/3.6.1 (GitHub; linux amd64; go 1.23.3; git ea47a34b)",
            capabilities_json=repr(drifted_caps),
            strict_pointer=True,
        )
        bin_path = b1 / names["binary"]
        bin_path.write_text(drifted_stub, encoding="utf-8")
        bin_path.chmod(0o755)
        new_sha = release_bundle.sha256_file(bin_path)
        update_bundle_json(b1, self.commit, names["capabilities"], lambda d: d.__setitem__("binary_sha256", new_sha))
        update_bundle_json(
            b1,
            self.commit,
            names["build_record"],
            lambda d: (
                d["binary"].__setitem__("sha256", new_sha),
                d["development_manifest"]["binary"].__setitem__("sha256", new_sha),
            ),
        )
        code, _, stderr = self.run_cli(
            "verify",
            "--bundle-dir", str(b1),
            "--expected-commit", self.commit,
            "--git-executable", str(self.git),
            "--git-lfs-executable", str(self.fake_lfs),
            "--probe-binary",
            "--allow-test-provenance",
        )
        self.assertEqual(code, 1)
        self.assertIn(json.loads(stderr)["error"], ("missing_capability", "capability_mismatch"))

        # 2. Symlinked binary in bundle is rejected.
        b2, _ = self.build_valid_bundle("symlink-bin")
        real_copy = self.root / "external-bin"
        shutil.copy2(b2 / names["binary"], real_copy)
        (b2 / names["binary"]).unlink()
        (b2 / names["binary"]).symlink_to(real_copy)
        code, _, stderr = self.run_cli(
            "verify",
            "--bundle-dir", str(b2),
            "--expected-commit", self.commit,
            "--allow-test-provenance",
        )
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "missing_bundle_file")

        # 3. Output directory inside non-ignored source tree is refused on build.
        code, _, stderr = self.run_cli(
            "build",
            "--source-dir", str(self.repo),
            "--output-dir", str(self.repo / "unignored-release-out"),
            "--git-executable", str(self.git),
            "--git-lfs-executable", str(self.fake_lfs),
            "--skip-live-scenarios",
            "--test-builder", str(self.builder),
        )
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "unsafe_output_dir")

        # 4. --require-pinned-clients catches mismatched git-lfs version.
        newer_lfs = self._write_fake_lfs("3.9.9", name="git-lfs-newer")
        code, _, stderr = self.run_cli(
            "build",
            "--source-dir", str(self.repo),
            "--output-dir", str(self.root / "pin-mismatch-out"),
            "--git-executable", str(self.git),
            "--git-lfs-executable", str(newer_lfs),
            "--require-pinned-clients",
            "--skip-live-scenarios",
            "--test-builder", str(self.builder),
        )
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(stderr)["error"], "invalid_client_requirements")


if __name__ == "__main__":
    unittest.main()
