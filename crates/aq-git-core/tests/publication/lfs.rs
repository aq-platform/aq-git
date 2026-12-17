//! End-to-end official-client Git LFS L4 publication tests:
//! protected history & fresh clones, failure recovery with retained operations,
//! lost push acknowledgements & restart, competing ref moves & asset conflicts,
//! code-only pointer stability, and PR task-branch publication lifecycle.
use super::*;
use aq_git_core::state::{OperationStatus, StateRoot};
use aq_git_protocol::{LFS_INVENTORY, LFS_READ};
use sha2::{Digest, Sha256};
use std::{fs, io::Read, path::PathBuf, time::Instant};

const ASSET_PATH: &str = "design/brand logo.bin";

fn private_write(path: &Path, body: &[u8]) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn official_pointer(work: &Path, data: &[u8]) -> (String, String) {
    let fixture_asset = work.join(".git/fixture-asset");
    fs::write(&fixture_asset, data).unwrap();
    let git_dir = test_git::executable().parent().unwrap().display();
    let output = Command::new(test_git::git_lfs_executable())
        .current_dir(work)
        .args(["pointer", "--file"])
        .arg(&fixture_asset)
        .env_clear()
        .env("PATH", format!("{git_dir}:/usr/bin:/bin"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = fs::remove_file(&fixture_asset);
    let digest = hex::encode(Sha256::digest(data));
    let expected = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{digest}\nsize {}\n",
        data.len()
    );
    assert_eq!(output.stdout, expected.as_bytes());
    (expected, digest)
}

fn seed_custody_object(pool: &Path, sha256: &str, data: &[u8]) {
    let dir = pool
        .join("lfs/objects")
        .join(&sha256[..2])
        .join(&sha256[2..4]);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(sha256), data).unwrap();
}

fn custody_path(pool: &Path, sha256: &str) -> PathBuf {
    pool.join("lfs/objects")
        .join(&sha256[..2])
        .join(&sha256[2..4])
        .join(sha256)
}

fn assert_json_tree_clean(dir: &Path, forbidden: &[&str]) {
    if !dir.exists() {
        return;
    }
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            if path.file_name().is_some_and(|n| n == "objects.git") {
                continue;
            }
            assert_json_tree_clean(&path, forbidden);
        } else if path.extension().is_some_and(|ext| ext == "json") {
            let text = fs::read_to_string(&path).unwrap();
            for needle in forbidden {
                assert!(
                    !text.contains(needle),
                    "leaked secret/URL marker '{needle}' in {}",
                    path.display()
                );
            }
        }
    }
}

struct LfsFixture {
    remote: https::HttpsRemote,
    _temp: tempfile::TempDir,
    work: PathBuf,
    bare_remote: PathBuf,
    state: PathBuf,
    service: Option<RepositoryService>,
    repo: String,
    grant: PathBuf,
    v1_bytes: Vec<u8>,
    v1_sha256: String,
    v1_pointer: String,
    v2_bytes: Vec<u8>,
    v2_sha256: String,
    v2_pointer: String,
    base: String,
    edited: String,
    reverted: String,
}

impl LfsFixture {
    fn new() -> Self {
        let remote = https::HttpsRemote::new();
        let temp = tempfile::tempdir().unwrap();
        let work = temp.path().join("work");
        fs::create_dir(&work).unwrap();
        git(&work, &["init", "-b", "main"]);
        fs::create_dir(work.join("design")).unwrap();
        fs::write(
            work.join("design/.gitattributes"),
            "*.bin filter=lfs diff=lfs merge=lfs -text\n",
        )
        .unwrap();
        // Pointer-like ordinary text file must never be treated as LFS.
        fs::write(
            work.join("ordinary.txt"),
            format!(
                "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 931\n",
                "f".repeat(64)
            ),
        )
        .unwrap();

        let v1_bytes: Vec<u8> = (0_u8..=255).collect::<Vec<_>>().repeat(4096);
        let mut v2_bytes = v1_bytes.clone();
        v2_bytes.extend_from_slice(b"revision 2");

        let (v1_pointer, v1_sha256) = official_pointer(&work, &v1_bytes);
        let (v2_pointer, v2_sha256) = official_pointer(&work, &v2_bytes);

        fs::write(work.join(ASSET_PATH), &v1_pointer).unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-m", "track brand logo"]);
        let base = git(&work, &["rev-parse", "HEAD"]);

        let bare_remote = temp.path().join("remote.git");
        git(
            &work,
            &["clone", "--bare", ".", bare_remote.to_str().unwrap()],
        );
        remote.attach(&bare_remote);
        fs::create_dir_all(remote.temp.path().join("assets")).unwrap();
        fs::write(
            remote.temp.path().join("assets").join(&v1_sha256),
            &v1_bytes,
        )
        .unwrap();

        // Create edited + reverted history locally in `work` (not yet on remote).
        git(&work, &["checkout", "-b", "task"]);
        fs::write(work.join(ASSET_PATH), &v2_pointer).unwrap();
        git(&work, &["commit", "-am", "edit brand logo revision 2"]);
        let edited = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["revert", "--no-edit", &edited]);
        let reverted = git(&work, &["rev-parse", "HEAD"]);

        let state = temp.path().join("state");
        let service = Self::open_service(&state, &remote);
        let repo = uuid::Uuid::new_v4().to_string();
        service
            .root
            .write_json(
                "credential_profiles.json",
                &json!({"app":{"kind":"github_app","token_dir":remote.temp.path()}}),
            )
            .unwrap();
        let url = remote.app_url();
        let grant = remote.temp.path().join(format!(
            "{repo}-{}.json",
            hex::encode(Sha256::digest(url.as_bytes()))
        ));

        let fixture = Self {
            remote,
            _temp: temp,
            work,
            bare_remote,
            state,
            service: Some(service),
            repo,
            grant,
            v1_bytes,
            v1_sha256,
            v1_pointer,
            v2_bytes,
            v2_sha256,
            v2_pointer,
            base,
            edited,
            reverted,
        };
        let initial = fs::read(fixture.remote.temp.path().join("accepted-token")).unwrap();
        fixture.rotate(&initial, 300_000);
        success(fixture.service().execute(request(
            &fixture.repo,
            "repo.register",
            json!({
                "identity": "fixture/authorized",
                "mode": "central",
                "remote_url": fixture.remote.app_url(),
                "allowed_refs": ["refs/heads/main"],
                "allowed_targets": ["refs/heads/main"],
                "allowed_target_prefixes": ["refs/heads/aq/"],
                "credential_profile": "app",
                "feature_profile": "lfs_v1"
            }),
        )));
        success(
            fixture
                .service()
                .execute(request(&fixture.repo, "repo.sync", json!({}))),
        );
        fixture
    }

    fn open_service(state: &Path, remote: &https::HttpsRemote) -> RepositoryService {
        let wrapper = remote.runner();
        let mut service = RepositoryService::from_state_root_with_git(
            StateRoot::open(state).unwrap(),
            remote.executable(),
        )
        .unwrap();
        service.repositories.runner = wrapper
            .with_lfs_executable(test_git::git_lfs_executable().into())
            .unwrap();
        service
    }

    fn service(&self) -> &RepositoryService {
        self.service.as_ref().expect("service open")
    }

    fn restart(&mut self) {
        self.service = None;
        self.service = Some(Self::open_service(&self.state, &self.remote));
    }

    fn pool(&self) -> PathBuf {
        self.service().repositories.pool_path(&self.repo)
    }

    fn rotate(&self, secret: &[u8], valid_ms: i64) {
        private_write(
            &self.grant,
            json!({
                "repository_id": self.repo,
                "remote_url": self.remote.app_url(),
                "expires_at_ms": chrono::Utc::now().timestamp_millis() + valid_ms,
                "token": std::str::from_utf8(secret).unwrap(),
            })
            .to_string()
            .as_bytes(),
        );
        private_write(&self.remote.temp.path().join("accepted-token"), secret);
    }

    fn fetch_work_commit_into_pool(&self, commit: &str) {
        git(
            &self.pool(),
            &["fetch", self.work.to_str().unwrap(), commit],
        );
    }

    fn seed_both_in_custody(&self) {
        seed_custody_object(&self.pool(), &self.v1_sha256, &self.v1_bytes);
        seed_custody_object(&self.pool(), &self.v2_sha256, &self.v2_bytes);
    }

    fn candidate_for(&self, base: &str, source: &str) -> String {
        self.fetch_work_commit_into_pool(source);
        candidate_from(self.service(), &self.repo, (base, source))
    }

    fn remote_rev(&self, reference: &str) -> Option<String> {
        let out = Command::new(test_git::executable())
            .current_dir(&self.bare_remote)
            .args(["rev-parse", "--verify", "--quiet", reference])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        if out.status.success() {
            Some(String::from_utf8_lossy(&out.stdout).trim().into())
        } else {
            None
        }
    }

    fn fresh_clone(&self, branch: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let cred = dir.path().join("cred-helper");
        let token_file = self.remote.temp.path().join("accepted-token");
        fs::write(
            &cred,
            format!(
                "#!/bin/sh\n[ \"$1\" = get ] || exit 0\nIFS= read -r tok < '{}'\nprintf 'username=x-access-token\\npassword=%s\\n' \"$tok\"\n",
                token_file.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&cred, fs::Permissions::from_mode(0o700)).unwrap();
        let gitconfig = dir.path().join("gitconfig");
        fs::write(
            &gitconfig,
            format!(
                "[http]\n\tsslCAInfo = {}\n[http \"https://github.com\"]\n\tproxy = {}\n[credential]\n\thelper = {}\n[filter \"lfs\"]\n\tclean = git-lfs clean -- %f\n\tsmudge = git-lfs smudge -- %f\n\tprocess = git-lfs filter-process\n\trequired = true\n",
                self.remote.cert_path().display(),
                self.remote.proxy_url(),
                cred.display(),
            ),
        )
        .unwrap();
        let checkout = dir.path().join("clone");
        self.run_fresh_git(
            dir.path(),
            &gitconfig,
            &[
                "clone",
                "--branch",
                branch,
                self.remote.app_url(),
                checkout.to_str().unwrap(),
            ],
        );
        (dir, checkout)
    }

    fn run_fresh_git(&self, cwd: &Path, gitconfig: &Path, args: &[&str]) -> String {
        let git_dir = test_git::executable().parent().unwrap().display();
        let lfs_dir = test_git::git_lfs_executable().parent().unwrap().display();
        let output = Command::new(test_git::executable())
            .current_dir(cwd)
            .args(args)
            .env_clear()
            .env("PATH", format!("{git_dir}:{lfs_dir}:/usr/bin:/bin"))
            .env("HOME", gitconfig.parent().unwrap())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", gitconfig)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "fresh git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().into()
    }

    fn verify_checkout_asset(
        &self,
        checkout: &Path,
        commit: &str,
        expected_bytes: &[u8],
        expected_sha256: &str,
        expected_pointer: &str,
    ) {
        let actual_bytes = fs::read(checkout.join(ASSET_PATH)).unwrap();
        assert_eq!(actual_bytes.len(), expected_bytes.len());
        assert_eq!(hex::encode(Sha256::digest(&actual_bytes)), expected_sha256);
        assert_eq!(actual_bytes, expected_bytes);
        let blob = git(
            checkout,
            &["cat-file", "blob", &format!("{commit}:{ASSET_PATH}")],
        );
        assert_eq!(blob, expected_pointer.trim_end());
    }

    fn assert_no_leaks(&self, tokens: &[&str]) {
        let mut forbidden: Vec<&str> = vec!["signature="];
        forbidden.extend_from_slice(tokens);
        assert_json_tree_clean(&self.state, &forbidden);
        if let Ok(argv) = fs::read_to_string(self.remote.temp.path().join("git-argv")) {
            for needle in &forbidden {
                assert!(!argv.contains(needle), "leaked '{needle}' in git-argv");
            }
        }
        let events = self.remote.events();
        assert!(!events.contains("object_origin_received_authorization"));
        assert!(!events.contains("batch_redirect_with_auth"));
    }
}

#[test]
fn lfs_official_client_publish_protected_history_fresh_clone_and_code_only() {
    let f = LfsFixture::new();
    let caps = f.service().capabilities();
    assert_eq!(caps["git"]["lfs"]["push"], true);
    assert!(
        !caps["git"]["unsupported_features"]
            .as_array()
            .unwrap()
            .contains(&json!("lfs_push"))
    );

    f.seed_both_in_custody();
    let candidate = f.candidate_for(&f.base, &f.reverted);

    // Check scoped LFS inventory on both edited and reverted commits.
    for (commit, sha256, len) in [
        (&f.edited, &f.v2_sha256, f.v2_bytes.len()),
        (&f.reverted, &f.v1_sha256, f.v1_bytes.len()),
    ] {
        let inv = success(f.service().execute(request(
            &f.repo,
            LFS_INVENTORY,
            json!({"commit": oid(commit)}),
        )));
        let blob_oid = git(&f.pool(), &["rev-parse", &format!("{commit}:{ASSET_PATH}")]);
        assert_eq!(inv["repository_id"], f.repo);
        assert_eq!(inv["binding_generation"], 1);
        assert_eq!(inv["entries"][0]["path"]["value"], ASSET_PATH);
        assert_eq!(inv["entries"][0]["mode"], "100644");
        assert_eq!(inv["entries"][0]["blob_oid"], oid(&blob_oid));
        assert_eq!(inv["entries"][0]["sha256"], *sha256);
        assert_eq!(inv["entries"][0]["size"], len);
    }

    // Rotate credential before protected publication.
    let token = format!("fixture-publish-{}", uuid::Uuid::new_v4());
    f.rotate(token.as_bytes(), 300_000);

    let publish = request(
        &f.repo,
        "publish",
        json!({"candidate_id": candidate, "target": "refs/heads/main", "expected_old": oid(&f.base)}),
    );
    let applied = success(f.service().execute(publish.clone()));
    assert_eq!(applied["outcome"], "applied");
    assert_eq!(applied["new"], oid(&f.reverted));
    assert_eq!(applied["lfs"]["objects"], 2);
    assert_eq!(applied["lfs"]["revisions"], 2);
    assert_eq!(applied["lfs"]["bytes"], f.v1_bytes.len() + f.v2_bytes.len());
    assert_eq!(
        f.remote_rev("refs/heads/main").as_deref(),
        Some(f.reverted.as_str())
    );
    assert!(
        f.remote
            .events()
            .contains(&format!("verified_fixture_upload:{}", f.v2_sha256))
    );
    assert!(
        f.remote
            .events()
            .contains(&format!("verified_fixture_verify:{}", f.v2_sha256))
    );
    // Replay returns the exact recorded receipt.
    assert_eq!(success(f.service().execute(publish)), applied);

    // Fresh client clone fetches and verifies BOTH reverted tip AND intermediate edited asset.
    let (clone_dir, checkout) = f.fresh_clone("main");
    let gitconfig = clone_dir.path().join("gitconfig");
    f.verify_checkout_asset(
        &checkout,
        &f.reverted,
        &f.v1_bytes,
        &f.v1_sha256,
        &f.v1_pointer,
    );
    f.run_fresh_git(&checkout, &gitconfig, &["checkout", &f.edited]);
    f.verify_checkout_asset(
        &checkout,
        &f.edited,
        &f.v2_bytes,
        &f.v2_sha256,
        &f.v2_pointer,
    );

    // Code-only publication keeps pointer bytes and blob OID identical.
    let pointer_oid_before = git(
        &f.work,
        &["rev-parse", &format!("{}:{ASSET_PATH}", f.reverted)],
    );
    fs::write(f.work.join("README.md"), "code-only change\n").unwrap();
    git(&f.work, &["add", "README.md"]);
    git(&f.work, &["commit", "-m", "code only"]);
    let code_only = git(&f.work, &["rev-parse", "HEAD"]);
    let pointer_oid_after = git(
        &f.work,
        &["rev-parse", &format!("{code_only}:{ASSET_PATH}")],
    );
    assert_eq!(pointer_oid_before, pointer_oid_after);

    let code_candidate = f.candidate_for(&f.reverted, &code_only);
    let uploads_before = f
        .remote
        .events()
        .matches("verified_fixture_upload:")
        .count();
    let code_pub = success(f.service().execute(request(
        &f.repo,
        "publish",
        json!({"candidate_id": code_candidate, "target": "refs/heads/main", "expected_old": oid(&f.reverted)}),
    )));
    assert_eq!(code_pub["outcome"], "applied");
    assert_eq!(
        f.remote_rev("refs/heads/main").as_deref(),
        Some(code_only.as_str())
    );
    // v1 was already present upstream; no redundant upload occurred.
    assert_eq!(
        f.remote
            .events()
            .matches("verified_fixture_upload:")
            .count(),
        uploads_before
    );
    assert_eq!(
        git(
            &f.bare_remote,
            &["rev-parse", &format!("refs/heads/main:{ASSET_PATH}")]
        ),
        pointer_oid_before
    );
    let (_code_clone, code_checkout) = f.fresh_clone("main");
    assert_eq!(
        fs::read_to_string(code_checkout.join("README.md")).unwrap(),
        "code-only change\n"
    );
    f.verify_checkout_asset(
        &code_checkout,
        &code_only,
        &f.v1_bytes,
        &f.v1_sha256,
        &f.v1_pointer,
    );
    f.assert_no_leaks(&[&token]);
}

#[test]
fn lfs_official_client_publish_failures_keep_ref_unchanged_and_recover_with_same_op() {
    let mut f = LfsFixture::new();
    // Remove v1 from remote assets too so both v1 and v2 must be uploaded.
    let _ = fs::remove_file(f.remote.temp.path().join("assets").join(&f.v1_sha256));
    f.seed_both_in_custody();
    let candidate = f.candidate_for(&f.base, &f.reverted);

    let publish = request(
        &f.repo,
        "publish",
        json!({"candidate_id": candidate, "target": "refs/heads/main", "expected_old": oid(&f.base)}),
    );
    let op_id = publish.operation_id.clone().unwrap();

    // 1. Missing local object leaves remote ref untouched and operation pending.
    let v2_local = custody_path(&f.pool(), &f.v2_sha256);
    fs::remove_file(&v2_local).unwrap();
    let missing = f.service().execute(publish.clone());
    assert_eq!(
        missing.error.as_ref().unwrap().code,
        "lfs_object_unavailable"
    );
    assert_eq!(missing.operation_state.as_deref(), Some("pending"));
    assert_eq!(
        f.remote_rev("refs/heads/main").as_deref(),
        Some(f.base.as_str())
    );
    assert!(
        f.service()
            .root
            .retention(&candidate)
            .unwrap()
            .unwrap()
            .dependencies
            .contains(&op_id)
    );
    seed_custody_object(&f.pool(), &f.v2_sha256, &f.v2_bytes);

    // 2. Denied upload (401 unauthorized, 403 batch/item/action/verify denied, batch-redirect).
    let token_a = format!("fixture-denied-{}", uuid::Uuid::new_v4());
    f.rotate(token_a.as_bytes(), 300_000);
    for mode in [
        "upload-unauthorized",
        "upload-batch-denied",
        "upload-item-denied",
        "upload-denied",
        "batch-redirect",
    ] {
        f.remote.set_mode(mode);
        let denied = f.service().execute(publish.clone());
        assert_eq!(
            denied.error.as_ref().unwrap().code,
            "lfs_remote_denied",
            "mode={mode}"
        );
        assert_eq!(denied.operation_state.as_deref(), Some("pending"));
        assert_eq!(
            f.remote_rev("refs/heads/main").as_deref(),
            Some(f.base.as_str())
        );
    }

    // 3. Interrupted transfer after partial success (v1 uploads, v2 drops mid-transfer).
    f.remote.set_mode("upload-interrupt");
    f.remote.set_interrupt_oid(Some(&f.v2_sha256));
    let interrupted = f.service().execute(publish.clone());
    assert_eq!(
        interrupted.error.as_ref().unwrap().code,
        "lfs_object_unavailable"
    );
    assert_eq!(interrupted.operation_state.as_deref(), Some("pending"));
    assert_eq!(
        f.remote_rev("refs/heads/main").as_deref(),
        Some(f.base.as_str())
    );
    assert!(
        f.remote
            .temp
            .path()
            .join("assets")
            .join(&f.v1_sha256)
            .is_file()
    );
    assert!(
        !f.remote
            .temp
            .path()
            .join("assets")
            .join(&f.v2_sha256)
            .exists()
    );
    // Pending operation keeps the candidate retained and prevents LFS collection.
    let collected = success(f.service().execute(request(
        &f.repo,
        "maintenance",
        json!({"kind": "lfs"}),
    )));
    assert_eq!(collected["removed_objects"], 0);

    // 4. Restart service, rotate credentials, recover using the SAME retained operation ID.
    f.remote.set_mode("available");
    f.remote.set_interrupt_oid(None);
    let token_b = format!("fixture-recover-{}", uuid::Uuid::new_v4());
    f.rotate(token_b.as_bytes(), 300_000);
    f.restart();

    let recovered = success(f.service().execute(publish.clone()));
    assert_eq!(recovered["outcome"], "applied");
    assert_eq!(recovered["lfs"]["objects"], 2);
    assert_eq!(
        f.remote_rev("refs/heads/main").as_deref(),
        Some(f.reverted.as_str())
    );
    assert!(
        f.remote
            .events()
            .contains(&format!("upload_already_present:{}", f.v1_sha256))
    );
    assert!(
        f.remote
            .events()
            .contains(&format!("verified_fixture_verify:{}", f.v2_sha256))
    );
    let spawns = f.service().repositories.runner.metrics().spawns;
    assert_eq!(success(f.service().execute(publish)), recovered);
    assert_eq!(f.service().repositories.runner.metrics().spawns, spawns);
    f.assert_no_leaks(&[&token_a, &token_b]);
}

#[test]
fn lfs_official_client_publish_lost_response_restart_competing_move_and_conflict() {
    let mut f = LfsFixture::new();
    f.seed_both_in_custody();
    let candidate = f.candidate_for(&f.base, &f.reverted);

    // 1. Lost successful push response + restart produces one ref transition.
    f.remote.drop_next_push_response();
    let publish = request(
        &f.repo,
        "publish",
        json!({"candidate_id": candidate, "target": "refs/heads/main", "expected_old": oid(&f.base)}),
    );
    let op_id = publish.operation_id.clone().unwrap();
    let lost = f.service().execute(publish.clone());
    assert_eq!(lost.error.as_ref().unwrap().code, "operation_indeterminate");
    assert_eq!(lost.operation_state.as_deref(), Some("pending"));
    assert_eq!(
        f.remote_rev("refs/heads/main").as_deref(),
        Some(f.reverted.as_str())
    );

    f.restart();
    let spawns = f.service().repositories.runner.metrics().spawns;
    assert_eq!(
        f.service().execute(publish.clone()).error.unwrap().code,
        "operation_indeterminate"
    );
    assert_eq!(f.service().repositories.runner.metrics().spawns, spawns);

    let target_op = f.service().root.operation(&op_id).unwrap().unwrap();
    let reconciled = success(f.service().execute(request(
        &f.repo,
        "operation.reconcile",
        json!({"target_operation_id": op_id, "expected_generation": target_op.generation}),
    )));
    assert_eq!(reconciled["resolution"]["outcome"], "already_present");
    assert_eq!(
        reconciled["resolution"]["observed_target"],
        oid(&f.reverted)
    );
    assert_eq!(
        f.service().root.operation(&op_id).unwrap().unwrap().status,
        OperationStatus::Complete
    );
    assert_eq!(
        f.remote
            .events()
            .matches("git_push_applied_response_dropped")
            .count(),
        1
    );

    // 2. Competing ref move preserves evidence and never force-pushes.
    git(&f.work, &["checkout", "-b", "competing", &f.reverted]);
    fs::write(f.work.join("competing.txt"), "competing\n").unwrap();
    git(&f.work, &["add", "competing.txt"]);
    git(&f.work, &["commit", "-m", "competing main move"]);
    let competing = git(&f.work, &["rev-parse", "HEAD"]);
    git(
        &f.work,
        &[
            "push",
            f.bare_remote.to_str().unwrap(),
            "HEAD:refs/heads/main",
        ],
    );

    git(&f.work, &["checkout", "-b", "our-side", &f.reverted]);
    fs::write(f.work.join("ours.txt"), "ours\n").unwrap();
    git(&f.work, &["add", "ours.txt"]);
    git(&f.work, &["commit", "-m", "our side"]);
    let our_tip = git(&f.work, &["rev-parse", "HEAD"]);
    let our_candidate = f.candidate_for(&f.reverted, &our_tip);
    let rejected = success(f.service().execute(request(
        &f.repo,
        "publish",
        json!({"candidate_id": our_candidate, "target": "refs/heads/main", "expected_old": oid(&f.reverted)}),
    )));
    assert_eq!(rejected["outcome"], "rejected");
    assert_eq!(rejected["reason"], "target_moved");
    assert_eq!(rejected["observed_target"], oid(&competing));
    assert_eq!(
        f.remote_rev("refs/heads/main").as_deref(),
        Some(competing.as_str())
    );
    assert!(
        f.service()
            .root
            .retention(&our_candidate)
            .unwrap()
            .is_some()
    );

    // 3. Asset conflict preserves both sides in retention and custody.
    let mut side_a = f.v1_bytes.clone();
    side_a.extend_from_slice(b"conflict-side-A");
    let mut side_b = f.v1_bytes.clone();
    side_b.extend_from_slice(b"conflict-side-B");
    let (ptr_a, sha_a) = official_pointer(&f.work, &side_a);
    let (ptr_b, sha_b) = official_pointer(&f.work, &side_b);

    git(&f.work, &["checkout", "-b", "side-a", &f.base]);
    fs::write(f.work.join(ASSET_PATH), &ptr_a).unwrap();
    git(&f.work, &["commit", "-am", "side A"]);
    let commit_a = git(&f.work, &["rev-parse", "HEAD"]);

    git(&f.work, &["checkout", "-b", "side-b", &f.base]);
    fs::write(f.work.join(ASSET_PATH), &ptr_b).unwrap();
    git(&f.work, &["commit", "-am", "side B"]);
    let commit_b = git(&f.work, &["rev-parse", "HEAD"]);

    f.fetch_work_commit_into_pool(&commit_a);
    f.fetch_work_commit_into_pool(&commit_b);
    seed_custody_object(&f.pool(), &sha_a, &side_a);
    seed_custody_object(&f.pool(), &sha_b, &side_b);

    let pin_source = |oid_hex: &str| {
        let handle = uuid::Uuid::new_v4().to_string();
        let name = format!("refs/aq-git/fixture/{handle}");
        git(&f.pool(), &["update-ref", &name, oid_hex]);
        f.service()
            .root
            .create_retention(&RetentionRecord {
                version: 1,
                id: handle.clone(),
                repository_id: f.repo.clone(),
                binding_generation: 1,
                generation: 1,
                resource: "fixture".into(),
                refs: vec![RetentionRef {
                    name,
                    oid: oid_hex.into(),
                }],
                state: RetentionState::Active,
                dependencies: BTreeSet::new(),
                release_operation: None,
                release_reason: None,
            })
            .unwrap();
        handle
    };
    let handle_a = pin_source(&commit_a);
    let handle_b = pin_source(&commit_b);
    let conflicted = success(f.service().execute(request(
        &f.repo,
        "candidate.create",
        json!({
            "base": oid(&f.base),
            "sources": [
                {"oid": oid(&commit_a), "retention_handle": handle_a},
                {"oid": oid(&commit_b), "retention_handle": handle_b}
            ],
            "commit": {"name": "Candidate", "email": "c@example.test", "message": "merge asset conflict"}
        }),
    )));
    assert_eq!(conflicted["state"], "conflicted");
    assert_eq!(
        conflicted["conflicting_paths"],
        json!([{"encoding": "hex", "value": hex::encode(ASSET_PATH.as_bytes())}])
    );
    let conflict_id = conflicted["candidate_id"].as_str().unwrap();
    // Publishing a conflicted candidate is refused.
    assert_eq!(
        f.service()
            .execute(request(
                &f.repo,
                "publish",
                json!({"candidate_id": conflict_id, "target": "refs/heads/main", "expected_old": oid(&competing)})
            ))
            .error
            .unwrap()
            .code,
        "conflicted"
    );
    // Collection preserves both sides while the conflicted candidate is retained.
    let collected = success(f.service().execute(request(
        &f.repo,
        "maintenance",
        json!({"kind": "lfs"}),
    )));
    assert_eq!(collected["removed_objects"], 0);
    for (commit, sha, expected) in [(&commit_a, &sha_a, &side_a), (&commit_b, &sha_b, &side_b)] {
        let inv = success(f.service().execute(request(
            &f.repo,
            LFS_INVENTORY,
            json!({"commit": oid(commit)}),
        )));
        let mut read = request(
            &f.repo,
            LFS_READ,
            json!({
                "commit": oid(commit),
                "inventory_sha256": inv["inventory_sha256"],
                "source": {"kind": "retention", "retention_handle": conflict_id},
                "sha256": sha,
            }),
        );
        read.operation_id = None;
        let (header, file) = f.service().open_lfs_read(read, Instant::now());
        assert!(header.ok, "{header:?}");
        let mut actual = Vec::new();
        file.unwrap().read_to_end(&mut actual).unwrap();
        assert_eq!(&actual, expected);
    }
    f.assert_no_leaks(&[]);
}

#[test]
fn lfs_official_client_publish_pr_branch_updates_recheck_and_reconcile() {
    let mut f = LfsFixture::new();
    f.seed_both_in_custody();
    f.fetch_work_commit_into_pool(&f.reverted);

    let task_ref = "refs/heads/aq/task-lfs-pr";
    let zero = "0".repeat(40);
    git(&f.pool(), &["update-ref", task_ref, &f.edited]);

    // 1. First upstream task branch publication (branch.publish) with lost acknowledgement + restart.
    f.remote.drop_next_push_response();
    let first_publish = request(
        &f.repo,
        "publish",
        json!({
            "source_ref": task_ref,
            "expected_source": oid(&f.edited),
            "target": task_ref,
            "expected_old": oid(&zero),
            "update": "fast_forward"
        }),
    );
    let first_id = first_publish.operation_id.clone().unwrap();
    let lost = f.service().execute(first_publish.clone());
    assert_eq!(lost.error.as_ref().unwrap().code, "operation_indeterminate");
    assert_eq!(f.remote_rev(task_ref).as_deref(), Some(f.edited.as_str()));
    assert_eq!(
        f.remote_rev("refs/heads/main").as_deref(),
        Some(f.base.as_str())
    );

    f.restart();
    let spawns = f.service().repositories.runner.metrics().spawns;
    assert_eq!(
        f.service()
            .execute(first_publish.clone())
            .error
            .unwrap()
            .code,
        "operation_indeterminate"
    );
    assert_eq!(f.service().repositories.runner.metrics().spawns, spawns);

    // Branch cleanup refuses while branch publication is unreconciled (reconciled separately).
    assert_eq!(
        f.service()
            .execute(request(
                &f.repo,
                "ref.delete",
                json!({"ref": task_ref, "expected_old": oid(&f.edited), "remote": true})
            ))
            .error
            .unwrap()
            .code,
        "operation_indeterminate"
    );

    // Reconcile the ambiguous branch publication separately.
    let target_op = f.service().root.operation(&first_id).unwrap().unwrap();
    let reconciled = success(f.service().execute(request(
        &f.repo,
        "operation.reconcile",
        json!({"target_operation_id": first_id, "expected_generation": target_op.generation}),
    )));
    assert_eq!(reconciled["resolution"]["outcome"], "already_present");
    assert_eq!(reconciled["resolution"]["observed_target"], oid(&f.edited));
    assert_eq!(
        f.remote
            .events()
            .matches("git_push_applied_response_dropped")
            .count(),
        1
    );

    // 2. Fresh PR-head checkout reads the edited asset BEFORE merge.
    let (_pr_clone, pr_checkout) = f.fresh_clone("aq/task-lfs-pr");
    f.verify_checkout_asset(
        &pr_checkout,
        &f.edited,
        &f.v2_bytes,
        &f.v2_sha256,
        &f.v2_pointer,
    );
    assert_eq!(
        f.remote_rev("refs/heads/main").as_deref(),
        Some(f.base.as_str())
    );

    // 3. Subsequent PR head fast-forward update (revert commit).
    git(&f.pool(), &["update-ref", task_ref, &f.reverted]);
    let ff_update = success(f.service().execute(request(
        &f.repo,
        "publish",
        json!({
            "source_ref": task_ref,
            "expected_source": oid(&f.reverted),
            "target": task_ref,
            "expected_old": oid(&f.edited),
            "update": "fast_forward"
        }),
    )));
    assert_eq!(ff_update["outcome"], "applied");
    assert_eq!(f.remote_rev(task_ref).as_deref(), Some(f.reverted.as_str()));

    // 4. Main moves upstream; stale merge candidate is rechecked and rejected,
    //    then rebuilt on moved main, PR branch is replaced, and final merge succeeds.
    git(&f.work, &["checkout", "-b", "main-move", &f.base]);
    fs::write(f.work.join("main-update.txt"), "main moved\n").unwrap();
    git(&f.work, &["add", "main-update.txt"]);
    git(&f.work, &["commit", "-m", "main moved"]);
    let main_moved = git(&f.work, &["rev-parse", "HEAD"]);
    git(
        &f.work,
        &[
            "push",
            f.bare_remote.to_str().unwrap(),
            "HEAD:refs/heads/main",
        ],
    );

    let stale_merge = f.candidate_for(&f.base, &f.reverted);
    let moved_reject = success(f.service().execute(request(
        &f.repo,
        "publish",
        json!({"candidate_id": stale_merge, "target": "refs/heads/main", "expected_old": oid(&f.base)}),
    )));
    assert_eq!(moved_reject["outcome"], "rejected");
    assert_eq!(moved_reject["reason"], "target_moved");
    assert_eq!(moved_reject["observed_target"], oid(&main_moved));

    // Sync moved main, build fresh merge candidate, replace PR head, then merge main.
    success(
        f.service()
            .execute(request(&f.repo, "repo.sync", json!({}))),
    );
    let rebuilt_candidate = f.candidate_for(&main_moved, &f.reverted);
    let rebuilt_commit = success(f.service().execute(request(
        &f.repo,
        "candidate.show",
        json!({"candidate_id": rebuilt_candidate}),
    )))["candidate"]["hex"]
        .as_str()
        .unwrap()
        .to_owned();

    let replaced_pr = success(f.service().execute(request(
        &f.repo,
        "publish",
        json!({
            "candidate_id": rebuilt_candidate,
            "target": task_ref,
            "expected_old": oid(&f.reverted),
            "update": "replace"
        }),
    )));
    assert_eq!(replaced_pr["outcome"], "applied");
    assert_eq!(
        f.remote_rev(task_ref).as_deref(),
        Some(rebuilt_commit.as_str())
    );

    let merged = success(f.service().execute(request(
        &f.repo,
        "publish",
        json!({
            "candidate_id": rebuilt_candidate,
            "target": "refs/heads/main",
            "expected_old": oid(&main_moved)
        }),
    )));
    assert_eq!(merged["outcome"], "applied");
    assert_eq!(
        f.remote_rev("refs/heads/main").as_deref(),
        Some(rebuilt_commit.as_str())
    );

    // Fresh clone of final protected main fetches and verifies edited + reverted assets.
    let (clone_dir, main_checkout) = f.fresh_clone("main");
    let gitconfig = clone_dir.path().join("gitconfig");
    f.verify_checkout_asset(
        &main_checkout,
        &rebuilt_commit,
        &f.v1_bytes,
        &f.v1_sha256,
        &f.v1_pointer,
    );
    f.run_fresh_git(&main_checkout, &gitconfig, &["checkout", &f.edited]);
    f.verify_checkout_asset(
        &main_checkout,
        &f.edited,
        &f.v2_bytes,
        &f.v2_sha256,
        &f.v2_pointer,
    );

    // Branch cleanup succeeds once publication is complete/reconciled.
    git(&f.pool(), &["update-ref", task_ref, &rebuilt_commit]);
    let cleaned = success(f.service().execute(request(
        &f.repo,
        "ref.delete",
        json!({"ref": task_ref, "expected_old": oid(&rebuilt_commit), "remote": true}),
    )));
    assert_eq!(cleaned["remote"]["outcome"], "deleted");
    assert_eq!(f.remote_rev(task_ref), None);
    f.assert_no_leaks(&[]);
}
