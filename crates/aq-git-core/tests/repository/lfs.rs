use super::*;
use aq_git_core::{RepositoryService, lfs::parse_pointer};
use aq_git_protocol::LFS_INVENTORY;
use sha2::{Digest, Sha256};
use std::{fs, os::unix::fs::PermissionsExt};

fn pointer(sha256: &str, size: u64) -> String {
    format!("version https://git-lfs.github.com/spec/v1\noid sha256:{sha256}\nsize {size}\n")
}

fn lfs_request(id: &str, commit: &str, generation: Option<u64>) -> Request {
    Request {
        protocol_version: 1,
        request_id: "lfs-test".into(),
        operation: LFS_INVENTORY.into(),
        repository_id: Some(id.into()),
        operation_id: None,
        expected_binding_generation: generation,
        params: json!({"commit": oid(commit)}),
        deadline_ms: None,
    }
}

fn register_and_sync(
    temp: &Path,
    remote: &Path,
    refs: &[&str],
    feature_profile: Value,
) -> (RepositoryService, String) {
    let service = crate::service_fixture::open(temp.join("state")).unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let mut binding = json!({
        "identity": "lfs-fixture",
        "mode": "central",
        "remote_url": remote,
        "allow_file_transport": true,
        "allowed_refs": refs,
    });
    if !feature_profile.is_null() {
        binding["feature_profile"] = feature_profile;
    }
    let reg = service.execute(request(&id, "repo.register", json!({"binding": binding})));
    assert!(reg.ok, "{:?}", reg.error);
    let sync = service.execute(request(&id, "repo.sync", json!({})));
    assert!(sync.ok, "{:?}", sync.error);
    (service, id)
}

#[test]
fn lfs_root_nested_override_duplicates_and_spaces_give_exact_inventory() {
    let t = tempfile::tempdir().unwrap();
    let remote = t.path().join("remote");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-b", "main"]);

    let sha_a = hex::encode(Sha256::digest(b"asset-a"));
    let sha_b = hex::encode(Sha256::digest(b"asset-b"));
    let sha_lookalike = hex::encode(Sha256::digest(b"not-actually-lfs"));
    let ptr_a = pointer(&sha_a, 100);
    let ptr_b = pointer(&sha_b, 200);
    let lookalike = pointer(&sha_lookalike, 999);

    fs::write(
        remote.join(".gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    fs::create_dir_all(remote.join("design")).unwrap();
    fs::create_dir_all(remote.join("docs")).unwrap();
    fs::write(
        remote.join("design/.gitattributes"),
        "\"brand logo.bin\" filter=lfs diff=lfs merge=lfs -text\nordinary.bin !filter !diff !merge text\n",
    )
    .unwrap();
    fs::write(remote.join("root-asset.bin"), &ptr_a).unwrap();
    fs::write(remote.join("design/brand logo.bin"), &ptr_b).unwrap();
    fs::set_permissions(
        remote.join("design/brand logo.bin"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    fs::write(remote.join("design/copy-of-logo.bin"), &ptr_b).unwrap();
    fs::write(
        remote.join("design/ordinary.bin"),
        "ordinary binary override content\n",
    )
    .unwrap();
    fs::write(remote.join("docs/pointer-lookalike.txt"), &lookalike).unwrap();

    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "lfs tree"]);
    let head = git(&remote, &["rev-parse", "HEAD"]);
    let head_tree = git(&remote, &["rev-parse", "HEAD^{tree}"]);
    let blob_brand = git(
        &remote,
        &["rev-parse", &format!("{head}:design/brand logo.bin")],
    );
    let blob_copy = git(
        &remote,
        &["rev-parse", &format!("{head}:design/copy-of-logo.bin")],
    );
    let blob_root = git(&remote, &["rev-parse", &format!("{head}:root-asset.bin")]);

    let (service, id) = register_and_sync(t.path(), &remote, &["refs/heads/main"], json!("lfs_v1"));

    let response = service.execute(lfs_request(&id, &head, Some(1)));
    assert!(response.ok, "{:?}", response.error);
    let result = response.result.unwrap();
    assert_eq!(result["repository_id"], id);
    assert_eq!(result["binding_generation"], 1);
    assert_eq!(result["commit"], oid(&head));
    assert_eq!(result["tree"], oid(&head_tree));
    assert_eq!(
        result["entries"],
        json!([
            {
                "path": {"encoding": "utf8", "value": "design/brand logo.bin"},
                "mode": "100755",
                "blob_oid": oid(&blob_brand),
                "sha256": sha_b,
                "size": 200
            },
            {
                "path": {"encoding": "utf8", "value": "design/copy-of-logo.bin"},
                "mode": "100644",
                "blob_oid": oid(&blob_copy),
                "sha256": sha_b,
                "size": 200
            },
            {
                "path": {"encoding": "utf8", "value": "root-asset.bin"},
                "mode": "100644",
                "blob_oid": oid(&blob_root),
                "sha256": sha_a,
                "size": 100
            }
        ])
    );
    assert_eq!(
        result["totals"],
        json!({"entries": 3, "unique_objects": 2, "unique_bytes": 300})
    );
    let mut expected_objects = vec![
        json!({"sha256": sha_a, "size": 100}),
        json!({"sha256": sha_b, "size": 200}),
    ];
    expected_objects.sort_by(|a, b| a["sha256"].as_str().cmp(&b["sha256"].as_str()));
    assert_eq!(result["objects"], json!(expected_objects));

    // Cached second read performs zero extra Git spawns.
    let spawns = service.repositories.runner.metrics().spawns;
    let cached = service.execute(lfs_request(&id, &head, Some(1)));
    assert_eq!(cached.result.unwrap(), result);
    assert_eq!(service.repositories.runner.metrics().spawns, spawns);

    // Binding generation and authorization checks are enforced.
    assert_eq!(
        service
            .execute(lfs_request(&id, &head, None))
            .error
            .unwrap()
            .code,
        "invalid_request"
    );
    assert_eq!(
        service
            .execute(lfs_request(&id, &head, Some(0)))
            .error
            .unwrap()
            .code,
        "invalid_request"
    );
    assert_eq!(
        service
            .execute(lfs_request(&id, &head, Some(2)))
            .error
            .unwrap()
            .code,
        "binding_conflict"
    );
}

#[test]
fn lfs_branch_switch_recomputes_and_diff_stays_on_pointer_bytes() {
    let t = tempfile::tempdir().unwrap();
    let remote = t.path().join("remote");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-b", "main"]);

    let sha_1 = hex::encode(Sha256::digest(b"rev1"));
    let sha_2 = hex::encode(Sha256::digest(b"rev2"));
    let ptr_1 = pointer(&sha_1, 64);
    let ptr_2 = pointer(&sha_2, 128);

    fs::create_dir_all(remote.join("design")).unwrap();
    fs::write(
        remote.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    fs::write(remote.join("design/logo.bin"), &ptr_1).unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "main base"]);
    let main_commit = git(&remote, &["rev-parse", "HEAD"]);

    git(&remote, &["checkout", "-b", "feature"]);
    fs::write(remote.join("design/logo.bin"), &ptr_2).unwrap();
    fs::create_dir_all(remote.join("assets")).unwrap();
    fs::write(
        remote.join("assets/.gitattributes"),
        "*.pak filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    fs::write(remote.join("assets/bundle.pak"), &ptr_1).unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "feature update"]);
    let feature_commit = git(&remote, &["rev-parse", "HEAD"]);

    // Default registration (feature_profile omitted) also inspects LFS trees.
    let (service, id) = register_and_sync(
        t.path(),
        &remote,
        &["refs/heads/main", "refs/heads/feature"],
        Value::Null,
    );

    let main_inv = service
        .execute(lfs_request(&id, &main_commit, Some(1)))
        .result
        .unwrap();
    assert_eq!(
        main_inv["totals"],
        json!({"entries": 1, "unique_objects": 1, "unique_bytes": 64})
    );

    let feat_inv = service
        .execute(lfs_request(&id, &feature_commit, Some(1)))
        .result
        .unwrap();
    assert_eq!(
        feat_inv["totals"],
        json!({"entries": 2, "unique_objects": 2, "unique_bytes": 192})
    );

    // History, blob and diff operations operate on exact pointer bytes without smudging.
    let blob_res = service.execute(request(
        &id,
        "blob",
        json!({"commit": oid(&feature_commit), "path": "design/logo.bin", "max_bytes": 1024}),
    ));
    assert!(blob_res.ok, "{:?}", blob_res.error);
    assert_eq!(blob_res.result.unwrap()["size"], ptr_2.len());

    let diff_res = service.execute(request(
        &id,
        "diff",
        json!({"base": oid(&main_commit), "target": oid(&feature_commit)}),
    ));
    assert!(diff_res.ok, "{:?}", diff_res.error);
    let patch_res = service.execute(request(
        &id,
        "diff.patch",
        json!({"base": oid(&main_commit), "target": oid(&feature_commit)}),
    ));
    assert!(patch_res.ok, "{:?}", patch_res.error);
    let patch_size = patch_res.result.unwrap()["size"].as_u64().unwrap();
    assert!(patch_size > 0 && patch_size < 4096);
}

#[test]
fn lfs_malformed_noncanonical_inconsistent_filter_and_endpoint_override_fail_closed() {
    let t = tempfile::tempdir().unwrap();
    let remote = t.path().join("remote");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-b", "main"]);

    let sha_a = "a".repeat(64);
    let sha_b = "b".repeat(64);

    let commit_branch = |branch: &str, files: Vec<(&str, Vec<u8>)>| -> String {
        git(&remote, &["checkout", "--orphan", branch]);
        let _ = git(&remote, &["rm", "-rf", "--ignore-unmatch", "."]);
        for (rel, content) in files {
            let full = remote.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(full, content).unwrap();
        }
        git(&remote, &["add", "-A"]);
        git(&remote, &["commit", "-m", branch]);
        git(&remote, &["rev-parse", "HEAD"])
    };

    let c_empty = commit_branch(
        "b-empty",
        vec![
            (".gitattributes", b"*.bin filter=lfs -text\n".to_vec()),
            ("a.bin", Vec::new()),
        ],
    );
    let c_crlf = commit_branch(
        "b-crlf",
        vec![
            (".gitattributes", b"*.bin filter=lfs -text\n".to_vec()),
            (
                "a.bin",
                format!("version https://git-lfs.github.com/spec/v1\r\noid sha256:{sha_a}\r\nsize 10\r\n")
                    .into_bytes(),
            ),
        ],
    );
    let c_order = commit_branch(
        "b-order",
        vec![
            (".gitattributes", b"*.bin filter=lfs -text\n".to_vec()),
            (
                "a.bin",
                format!(
                    "version https://git-lfs.github.com/spec/v1\nsize 10\noid sha256:{sha_a}\n"
                )
                .into_bytes(),
            ),
        ],
    );
    let c_raw_big = commit_branch(
        "b-big",
        vec![
            (".gitattributes", b"*.bin filter=lfs -text\n".to_vec()),
            ("a.bin", vec![b'x'; 2048]),
        ],
    );
    let c_inconsistent = commit_branch(
        "b-inconsistent",
        vec![
            (".gitattributes", b"*.bin filter=lfs -text\n".to_vec()),
            ("a.bin", pointer(&sha_a, 100).into_bytes()),
            ("b.bin", pointer(&sha_a, 200).into_bytes()),
        ],
    );
    let c_filter = commit_branch(
        "b-filter",
        vec![
            (".gitattributes", b"*.bin filter=evil\n".to_vec()),
            ("a.bin", pointer(&sha_b, 50).into_bytes()),
        ],
    );
    let c_lfsconfig = commit_branch(
        "b-lfsconfig",
        vec![
            (".gitattributes", b"*.bin filter=lfs -text\n".to_vec()),
            (
                ".lfsconfig",
                b"[lfs]\n\turl = http://127.0.0.1:9/must-not-connect\n".to_vec(),
            ),
            ("a.bin", pointer(&sha_b, 50).into_bytes()),
        ],
    );

    let refs = [
        "refs/heads/b-empty",
        "refs/heads/b-crlf",
        "refs/heads/b-order",
        "refs/heads/b-big",
        "refs/heads/b-inconsistent",
        "refs/heads/b-filter",
        "refs/heads/b-lfsconfig",
    ];
    let (service, id) = register_and_sync(t.path(), &remote, &refs, json!("lfs_v1"));

    for commit in [c_empty, c_crlf, c_order, c_raw_big] {
        let err = service
            .execute(lfs_request(&id, &commit, Some(1)))
            .error
            .unwrap();
        assert_eq!(err.code, "lfs_pointer_invalid", "{err:?}");
    }
    let err = service
        .execute(lfs_request(&id, &c_inconsistent, Some(1)))
        .error
        .unwrap();
    assert_eq!(err.code, "lfs_pointer_inconsistent", "{err:?}");

    let err = service
        .execute(lfs_request(&id, &c_filter, Some(1)))
        .error
        .unwrap();
    assert_eq!(err.code, "unsupported_feature");
    assert_eq!(err.details["reason"], "unsupported_filter");

    let err = service
        .execute(lfs_request(&id, &c_lfsconfig, Some(1)))
        .error
        .unwrap();
    assert_eq!(err.code, "unsupported_feature");
    assert_eq!(err.details["reason"], "endpoint_override");

    // Verify no_attributes_v1 explicit binding refuses LFS inspection and keeps strict mode.
    let (strict_service, strict_id) = register_and_sync(
        &t.path().join("strict"),
        &remote,
        &["refs/heads/b-inconsistent"],
        json!("no_attributes_v1"),
    );
    let err = strict_service
        .execute(lfs_request(&strict_id, &c_inconsistent, Some(1)))
        .error
        .unwrap();
    assert_eq!(err.code, "unsupported_feature");
}

#[test]
fn lfs_read_only_worker_source_and_binding_update_preserve_inventory() {
    let t = tempfile::tempdir().unwrap();
    let remote = t.path().join("remote");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-b", "main"]);
    let bytes = b"worker-payload";
    let sha = hex::encode(Sha256::digest(bytes));
    fs::write(
        remote.join(".gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    fs::write(remote.join("asset.bin"), pointer(&sha, 14)).unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "base"]);
    let base = git(&remote, &["rev-parse", "HEAD"]);
    fs::write(remote.join("extra.bin"), pointer(&sha, 14)).unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "second"]);
    let second = git(&remote, &["rev-parse", "HEAD"]);

    let (central, id) = register_and_sync(t.path(), &remote, &["refs/heads/main"], json!("lfs_v1"));
    let object = format!("lfs/objects/{}/{}/{sha}", &sha[..2], &sha[2..4]);
    let central_bytes = central.repositories.pool_path(&id).join(&object);
    fs::create_dir_all(central_bytes.parent().unwrap()).unwrap();
    fs::write(&central_bytes, bytes).unwrap();
    let retain = central.execute(request(
        &id,
        "repo.retain_ref",
        json!({"ref": "refs/heads/main"}),
    ));
    assert!(retain.ok, "{:?}", retain.error);
    let handle = retain.result.unwrap()["retention_handle"]
        .as_str()
        .unwrap()
        .to_owned();
    let exported = central.execute(request(
        &id,
        "artifact.export",
        json!({"source": oid(&second), "base": oid(&base), "retention_handle": handle}),
    ));
    assert!(exported.ok, "{:?}", exported.error);
    let artifact_handle = exported.result.unwrap()["artifact_handle"]
        .as_str()
        .unwrap()
        .to_owned();

    let worker = crate::service_fixture::open(t.path().join("worker-state")).unwrap();
    assert!(
        worker
            .execute(request(
                &id,
                "repo.register",
                json!({"identity": "lfs-fixture", "mode": "worker", "binding_generation": 1, "feature_profile": "lfs_v1"})
            ))
            .ok
    );
    let incoming = worker
        .root
        .create_dir(format!("artifacts/incoming/{artifact_handle}"))
        .unwrap();
    let src_dir = central.root.path().join("artifacts").join(&artifact_handle);
    fs::copy(
        src_dir.join("manifest.json"),
        incoming.join("manifest.json"),
    )
    .unwrap();
    fs::copy(
        src_dir.join("objects.bundle"),
        incoming.join("objects.bundle"),
    )
    .unwrap();
    let staged = incoming.join(object);
    fs::create_dir_all(staged.parent().unwrap()).unwrap();
    fs::copy(central_bytes, staged).unwrap();
    let imported = worker.execute(request(
        &id,
        "artifact.import",
        json!({"artifact_handle": artifact_handle}),
    ));
    assert!(imported.ok, "{:?}", imported.error);

    let inv = worker.execute(lfs_request(&id, &second, Some(1)));
    assert!(inv.ok, "{:?}", inv.error);
    let result = inv.result.unwrap();
    assert_eq!(
        result["totals"],
        json!({"entries": 2, "unique_objects": 1, "unique_bytes": 14})
    );

    let handle_id = imported.result.unwrap()["retention_handle"]
        .as_str()
        .unwrap()
        .to_owned();
    let pin = worker.root.retention(&handle_id).unwrap().unwrap();
    let released = worker.execute(request(
        &id,
        "retention.release",
        json!({"handle_id": handle_id, "expected_generation": pin.generation, "refs": pin.refs, "reason": "prepare binding update"}),
    ));
    assert!(released.ok, "{:?}", released.error);
    let mut updated_binding = worker
        .execute(request(&id, "repo.show", json!({})))
        .result
        .unwrap();
    updated_binding["binding_generation"] = json!(2);
    let update = worker.execute(request(
        &id,
        "repo.binding-update",
        json!({"binding": updated_binding, "reason": "advance generation"}),
    ));
    assert!(update.ok, "{:?}", update.error);
    assert_eq!(
        worker
            .execute(lfs_request(&id, &second, Some(1)))
            .error
            .unwrap()
            .code,
        "binding_conflict"
    );
    let inv_gen2 = worker.execute(lfs_request(&id, &second, Some(2)));
    assert!(inv_gen2.ok, "{:?}", inv_gen2.error);
    assert_eq!(inv_gen2.result.unwrap()["binding_generation"], 2);
}

#[test]
fn lfs_official_client_pointer_and_history_roundtrip() {
    let git_bin = crate::test_git::executable();
    let lfs_bin = crate::test_git::git_lfs_executable();
    let lfs_dir = lfs_bin.parent().unwrap();
    let git_dir = git_bin.parent().unwrap();
    let path_env = format!(
        "{}:{}:/usr/local/bin:/usr/bin:/bin",
        lfs_dir.display(),
        git_dir.display()
    );

    let t = tempfile::tempdir().unwrap();
    let repo_dir = t.path().join("authoring");
    fs::create_dir(&repo_dir).unwrap();
    let author_home = t.path().join("author-home");
    fs::create_dir(&author_home).unwrap();

    let run_author = |args: &[&str]| -> String {
        let out = Command::new(git_bin)
            .current_dir(&repo_dir)
            .args(args)
            .env_clear()
            .env("PATH", &path_env)
            .env("HOME", &author_home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "LFS Author")
            .env("GIT_AUTHOR_EMAIL", "lfs@example.test")
            .env("GIT_COMMITTER_NAME", "LFS Author")
            .env("GIT_COMMITTER_EMAIL", "lfs@example.test")
            .env("GIT_AUTHOR_DATE", "@1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "@1700000000 +0000")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };

    run_author(&["init", "-b", "main"]);
    let install_out = Command::new(lfs_bin)
        .current_dir(&repo_dir)
        .args(["install", "--local"])
        .env_clear()
        .env("PATH", &path_env)
        .env("HOME", &author_home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        install_out.status.success(),
        "{}",
        String::from_utf8_lossy(&install_out.stderr)
    );

    fs::create_dir_all(repo_dir.join("design")).unwrap();
    fs::write(
        repo_dir.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();

    let payload_1: Vec<u8> = (0u8..=255).cycle().take(256 * 4096).collect();
    assert_eq!(payload_1.len(), 1_048_576);
    let sha_1 = hex::encode(Sha256::digest(&payload_1));
    let asset_path = repo_dir.join("design/brand logo.bin");
    fs::write(&asset_path, &payload_1).unwrap();

    run_author(&["add", "design/.gitattributes", "design/brand logo.bin"]);
    run_author(&["commit", "-m", "track design brand logo"]);
    let rev1 = run_author(&["rev-parse", "HEAD"]);

    // Verify official git-lfs pointer CLI output matches the Git blob and independent SHA-256.
    let cli_ptr = Command::new(lfs_bin)
        .current_dir(&repo_dir)
        .args(["pointer", "--file", "design/brand logo.bin"])
        .env_clear()
        .env("PATH", &path_env)
        .env("HOME", &author_home)
        .output()
        .unwrap();
    assert!(cli_ptr.status.success());
    let blob_ptr_1 = Command::new(git_bin)
        .current_dir(&repo_dir)
        .args(["cat-file", "blob", &format!("{rev1}:design/brand logo.bin")])
        .env_clear()
        .env("PATH", &path_env)
        .env("HOME", &author_home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap()
        .stdout;
    assert_eq!(blob_ptr_1, cli_ptr.stdout);
    let parsed_1 = parse_pointer(&blob_ptr_1, b"design/brand logo.bin", &"0".repeat(40)).unwrap();
    assert_eq!(parsed_1.sha256, sha_1);
    assert_eq!(parsed_1.size, payload_1.len() as u64);

    // Revision 2: append 'revision 2' and commit.
    let mut payload_2 = payload_1.clone();
    payload_2.extend_from_slice(b"revision 2");
    let sha_2 = hex::encode(Sha256::digest(&payload_2));
    fs::write(&asset_path, &payload_2).unwrap();
    run_author(&["add", "design/brand logo.bin"]);
    run_author(&["commit", "-m", "append revision 2"]);
    let rev2 = run_author(&["rev-parse", "HEAD"]);

    // Revision 3: revert revision 2 in another commit.
    run_author(&["revert", "--no-edit", &rev2]);
    let rev3 = run_author(&["rev-parse", "HEAD"]);

    let (service, id) =
        register_and_sync(t.path(), &repo_dir, &["refs/heads/main"], json!("lfs_v1"));

    let inv1 = service
        .execute(lfs_request(&id, &rev1, Some(1)))
        .result
        .unwrap();
    assert_eq!(inv1["entries"][0]["sha256"], sha_1);
    assert_eq!(inv1["entries"][0]["size"], 1_048_576);
    assert_eq!(
        inv1["totals"],
        json!({"entries": 1, "unique_objects": 1, "unique_bytes": 1_048_576})
    );

    let inv2 = service
        .execute(lfs_request(&id, &rev2, Some(1)))
        .result
        .unwrap();
    assert_eq!(inv2["entries"][0]["sha256"], sha_2);
    assert_eq!(inv2["entries"][0]["size"], 1_048_586);
    assert_eq!(
        inv2["totals"],
        json!({"entries": 1, "unique_objects": 1, "unique_bytes": 1_048_586})
    );

    // Diff between rev1 and rev2 operates strictly on pointer bytes.
    let patch = service
        .execute(request(
            &id,
            "diff.patch",
            json!({"base": oid(&rev1), "target": oid(&rev2)}),
        ))
        .result
        .unwrap();
    assert!(patch["size"].as_u64().unwrap() < 2048);

    let inv3 = service
        .execute(lfs_request(&id, &rev3, Some(1)))
        .result
        .unwrap();
    assert_eq!(inv3["entries"][0]["sha256"], sha_1);
    assert_eq!(inv3["entries"][0]["size"], 1_048_576);
}

#[test]
fn lfs_official_client_strict_parser_accepts_canonical_and_rejects_invalid_pointers() {
    use std::io::Write;
    use std::process::Stdio;

    let temp = tempfile::tempdir().unwrap();
    let canonical = pointer(&"a".repeat(64), 1048576);
    let cases = [
        (canonical.clone(), 0),
        (pointer(&"a".repeat(64), 0), 2),
        ("ordinary content\n".into(), 1),
        (canonical.replace('\n', "\r\n"), 2),
        (canonical.replace("size 1048576", "size 01048576"), 2),
        (canonical.replace("sha256:", "sha512:"), 1),
    ];
    for (bytes, expected_code) in cases {
        let mut child = Command::new(crate::test_git::git_lfs_executable())
            // No repository configuration or endpoint can be consulted here.
            .current_dir(temp.path())
            .args(["pointer", "--check", "--strict", "--stdin"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", temp.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(bytes.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(expected_code), "{output:?}");
        assert_eq!(
            parse_pointer(bytes.as_bytes(), b"asset.bin", &"b".repeat(40)).is_ok(),
            expected_code == 0
        );
    }
}

#[test]
fn lfs_no_code_execution_from_hooks_global_attrs_or_filters() {
    let t = tempfile::tempdir().unwrap();
    let remote = t.path().join("remote");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-b", "main"]);
    let sha = hex::encode(Sha256::digest(b"safe-content"));
    fs::write(
        remote.join(".gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    fs::write(remote.join("safe.bin"), pointer(&sha, 12)).unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "safe"]);
    let head = git(&remote, &["rev-parse", "HEAD"]);

    let marker = t.path().join("executed.marker");
    let evil_script = t.path().join("evil-filter.sh");
    fs::write(
        &evil_script,
        format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()),
    )
    .unwrap();
    fs::set_permissions(&evil_script, fs::Permissions::from_mode(0o700)).unwrap();

    let (service, id) = register_and_sync(t.path(), &remote, &["refs/heads/main"], json!("lfs_v1"));
    let pool = service.repositories.pool_path(&id);
    // Inject local filter config and hook into the pool's git config/hooks dir to prove
    // trusted execution overrides and neutralizes them.
    git(
        &pool,
        &["config", "filter.lfs.smudge", evil_script.to_str().unwrap()],
    );
    git(
        &pool,
        &["config", "filter.lfs.clean", evil_script.to_str().unwrap()],
    );
    git(
        &pool,
        &[
            "config",
            "filter.lfs.process",
            evil_script.to_str().unwrap(),
        ],
    );
    let external_attributes = t.path().join("external-attributes");
    fs::write(&external_attributes, "* filter=evil diff=evil merge=evil\n").unwrap();
    git(
        &pool,
        &[
            "config",
            "core.attributesFile",
            external_attributes.to_str().unwrap(),
        ],
    );
    git(
        &pool,
        &[
            "config",
            "filter.evil.process",
            evil_script.to_str().unwrap(),
        ],
    );
    git(
        &pool,
        &["config", "merge.lfs.driver", evil_script.to_str().unwrap()],
    );
    git(
        &pool,
        &["config", "diff.lfs.command", evil_script.to_str().unwrap()],
    );
    fs::create_dir_all(pool.join("hooks")).unwrap();
    fs::copy(&evil_script, pool.join("hooks/post-checkout")).unwrap();

    let inv = service.execute(lfs_request(&id, &head, Some(1)));
    assert!(inv.ok, "{:?}", inv.error);
    let ws = service.execute(request(
        &id,
        "workspace.create",
        json!({"base": oid(&head)}),
    ));
    assert!(ws.ok, "{:?}", ws.error);
    assert!(
        !marker.exists(),
        "external filter or hook must never execute"
    );
}

#[test]
fn lfs_official_client_missing_is_an_actionable_failure_not_a_skip() {
    let temp = tempfile::tempdir().unwrap();
    let remote = temp.path().join("remote");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-b", "main"]);
    fs::write(remote.join(".gitattributes"), "*.bin filter=lfs -text\n").unwrap();
    fs::write(remote.join("asset.bin"), pointer(&"a".repeat(64), 10)).unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "pointer"]);
    let commit = git(&remote, &["rev-parse", "HEAD"]);
    let (mut service, id) =
        register_and_sync(temp.path(), &remote, &["refs/heads/main"], json!("lfs_v1"));
    service.repositories.runner = service
        .repositories
        .runner
        .clone()
        .with_lfs_executable(temp.path().join("missing-git-lfs"))
        .unwrap();
    let error = service
        .execute(lfs_request(&id, &commit, Some(1)))
        .error
        .unwrap();
    assert_eq!(error.code, "unsupported_feature");
    assert_eq!(error.details["reason"], "lfs_client_unavailable");
}
