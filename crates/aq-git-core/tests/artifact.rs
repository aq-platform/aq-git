#[path = "support/service.rs"]
mod service_fixture;
#[path = "../../test-support/mod.rs"]
mod test_git;
use aq_git_core::{
    RepositoryService,
    state::{RetentionRecord, RetentionRef, RetentionState},
};
use aq_git_protocol::Request;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
};
fn git(path: &Path, args: &[&str]) -> String {
    let out = Command::new(crate::test_git::executable())
        .current_dir(path)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/nonexistent")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "f@example.test")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "f@example.test")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().into()
}
fn oid(s: &str) -> Value {
    json!({"algorithm":"sha1","hex":s})
}
fn request(repo: &str, operation: &str, params: Value) -> Request {
    Request {
        protocol_version: 1,
        request_id: "fixture".into(),
        operation: operation.into(),
        repository_id: Some(repo.into()),
        operation_id: Some(uuid::Uuid::new_v4().to_string()),
        expected_binding_generation: Some(if operation == "repo.register" { 0 } else { 1 }),
        params,
        deadline_ms: None,
    }
}
fn run(service: &RepositoryService, request: Request) -> Value {
    let response = service.execute(request);
    assert!(response.ok, "{:?}", response.error);
    response.result.unwrap()
}
struct Fixture {
    _temp: tempfile::TempDir,
    source: RepositoryService,
    receiver: RepositoryService,
    repo: String,
    first: String,
    second: String,
    source_handle: String,
}
impl Fixture {
    fn new() -> Self {
        Self::with_attributes(None)
    }
    fn history(remote: &Path, attributes: Option<&str>) -> [String; 2] {
        fs::create_dir(remote).unwrap();
        git(remote, &["init", "-b", "main"]);
        fs::write(remote.join("file"), "one\n").unwrap();
        if let Some(attributes) = attributes {
            fs::write(remote.join(".gitattributes"), attributes).unwrap();
        }
        git(remote, &["add", "."]);
        git(remote, &["commit", "-m", "one"]);
        let first = git(remote, &["rev-parse", "HEAD"]);
        fs::write(remote.join("file"), "two\n").unwrap();
        git(remote, &["commit", "-am", "two"]);
        let second = git(remote, &["rev-parse", "HEAD"]);
        [first, second]
    }
    fn with_attributes(attributes: Option<&str>) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let remote = temp.path().join("remote");
        let [first, second] = Self::history(&remote, attributes);
        let source = crate::service_fixture::open(temp.path().join("source")).unwrap();
        let receiver = crate::service_fixture::open(temp.path().join("receiver")).unwrap();
        let repo = uuid::Uuid::new_v4().to_string();
        run(
            &source,
            request(
                &repo,
                "repo.register",
                json!({"identity":"same-repository","mode":"central","remote_url":remote,"allow_file_transport":true,"allowed_refs":["refs/heads/main"]}),
            ),
        );
        run(&source, request(&repo, "repo.sync", json!({})));
        run(
            &receiver,
            request(
                &repo,
                "repo.register",
                json!({"identity":"same-repository","mode":"worker","binding_generation":1}),
            ),
        );
        let source_handle = uuid::Uuid::new_v4().to_string();
        let reference = format!("refs/aq-git/checkpoints/{source_handle}");
        source
            .repositories
            .git(
                &repo,
                vec!["update-ref".into(), reference.clone(), second.clone()],
            )
            .unwrap();
        source
            .root
            .create_retention(&RetentionRecord {
                version: 1,
                id: source_handle.clone(),
                repository_id: repo.clone(),
                binding_generation: 1,
                generation: 1,
                resource: "checkpoint".into(),
                refs: vec![RetentionRef {
                    name: reference,
                    oid: second.clone(),
                }],
                state: RetentionState::Active,
                dependencies: BTreeSet::new(),
                release_operation: None,
                release_reason: None,
            })
            .unwrap();
        Self {
            _temp: temp,
            source,
            receiver,
            repo,
            first,
            second,
            source_handle,
        }
    }
    fn export(&self, prerequisites: Value, reference_only: bool) -> Value {
        run(
            &self.source,
            request(
                &self.repo,
                "artifact.export",
                json!({"source":oid(&self.second),"base":oid(&self.first),"retention_handle":self.source_handle,"confirmed_prerequisites":prerequisites,"reference_only":reference_only}),
            ),
        )
    }
    fn stage(&self, artifact: &Value) -> (String, PathBuf) {
        let handle = uuid::Uuid::new_v4().to_string();
        let target = self
            .receiver
            .root
            .create_dir(format!("artifacts/incoming/{handle}"))
            .unwrap();
        let source = self
            .source
            .root
            .path()
            .join("artifacts")
            .join(artifact["artifact_handle"].as_str().unwrap());
        fs::copy(source.join("manifest.json"), target.join("manifest.json")).unwrap();
        if source.join("objects.bundle").exists() {
            fs::copy(source.join("objects.bundle"), target.join("objects.bundle")).unwrap();
        }
        (handle, target)
    }
    fn import(&self, handle: &str) -> Request {
        request(
            &self.repo,
            "artifact.import",
            json!({"artifact_handle":handle}),
        )
    }
}
#[path = "artifact/packs.rs"]
mod packs;
#[path = "artifact/recovery.rs"]
mod recovery;
#[test]
fn complete_transfer_is_independent_and_replays() {
    let f = Fixture::new();
    let export = f.export(json!([]), false);
    let (handle, _) = f.stage(&export);
    let req = f.import(&handle);
    let receipt = run(&f.receiver, req.clone());
    assert_eq!(receipt["source"], oid(&f.second));
    assert_eq!(run(&f.receiver, req), receipt);
    fs::remove_dir_all(f.source.repositories.pool_path(&f.repo)).unwrap();
    assert_eq!(
        f.receiver
            .repositories
            .git(
                &f.repo,
                vec!["cat-file".into(), "-t".into(), f.second.clone()]
            )
            .unwrap(),
        b"commit\n"
    );
    let replay = run(&f.receiver, f.import(&handle));
    assert_eq!(replay["historical"], true);
}
#[test]
fn corrupted_identity_and_digest_leave_target_unpinned() {
    let f = Fixture::new();
    let export = f.export(json!([]), false);
    let (handle, path) = f.stage(&export);
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(path.join("manifest.json")).unwrap()).unwrap();
    manifest["repository_identity"] = json!("other");
    fs::write(
        path.join("manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    assert_eq!(
        f.receiver.execute(f.import(&handle)).error.unwrap().code,
        "binding_conflict"
    );
    manifest["repository_identity"] = json!("same-repository");
    fs::write(
        path.join("manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    fs::write(path.join("objects.bundle"), "corrupted").unwrap();
    assert_eq!(
        f.receiver.execute(f.import(&handle)).error.unwrap().code,
        "artifact_digest_mismatch"
    );
    assert!(
        f.receiver
            .root
            .retention(export["artifact_handle"].as_str().unwrap())
            .unwrap()
            .is_none()
    );
}
#[test]
fn incremental_requires_prerequisites_and_reference_only_checks_source() {
    let f = Fixture::new();
    let export = f.export(json!([oid(&f.first)]), false);
    let (handle, _) = f.stage(&export);
    assert_eq!(
        f.receiver.execute(f.import(&handle)).error.unwrap().code,
        "prerequisite_missing"
    );
    let full = f.export(json!([]), false);
    let (full_handle, _) = f.stage(&full);
    run(&f.receiver, f.import(&full_handle));
    run(&f.receiver, f.import(&handle));
    let reference = f.export(json!([oid(&f.second)]), true);
    assert_eq!(reference["manifest"]["bundle_size"], 0);
    let (reference_handle, _) = f.stage(&reference);
    run(&f.receiver, f.import(&reference_handle));
}
#[test]
fn unadvertised_refs_and_transfer_reuse_are_rejected() {
    use sha2::{Digest, Sha256};
    let f = Fixture::new();
    let export = f.export(json!([]), false);
    let (handle, path) = f.stage(&export);
    let bytes = fs::read(path.join("objects.bundle")).unwrap();
    let needle = format!(
        "refs/aq-git/transfers/{}",
        export["artifact_handle"].as_str().unwrap()
    );
    let replacement = needle.replacen("transfers", "intruders", 1);
    assert_eq!(needle.len(), replacement.len());
    let mut bytes = bytes;
    let offset = bytes
        .windows(needle.len())
        .position(|x| x == needle.as_bytes())
        .unwrap();
    bytes[offset..offset + needle.len()].copy_from_slice(replacement.as_bytes());
    fs::write(path.join("objects.bundle"), &bytes).unwrap();
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(path.join("manifest.json")).unwrap()).unwrap();
    manifest["bundle_sha256"] = json!(hex::encode(Sha256::digest(&bytes)));
    fs::write(
        path.join("manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    assert_eq!(
        f.receiver.execute(f.import(&handle)).error.unwrap().code,
        "invalid_artifact"
    );
    let (good_handle, good_path) = f.stage(&export);
    run(&f.receiver, f.import(&good_handle));
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(good_path.join("manifest.json")).unwrap()).unwrap();
    manifest["caller_correlation"] = json!({"different":"payload"});
    fs::write(
        good_path.join("manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    assert_eq!(
        f.receiver
            .execute(f.import(&good_handle))
            .error
            .unwrap()
            .code,
        "idempotency_conflict"
    );
}
#[test]
fn import_replay_after_release_is_historical_without_repinning() {
    let f = Fixture::new();
    let export = f.export(json!([]), false);
    let (handle, _) = f.stage(&export);
    let receipt = run(&f.receiver, f.import(&handle));
    let transfer = receipt["transfer_id"].as_str().unwrap();
    let record = f.receiver.root.retention(transfer).unwrap().unwrap();
    let releasing = f
        .receiver
        .root
        .begin_release(transfer, record.generation)
        .unwrap();
    for reference in &releasing.refs {
        f.receiver
            .repositories
            .git(
                &f.repo,
                vec![
                    "update-ref".into(),
                    "-d".into(),
                    reference.name.clone(),
                    reference.oid.clone(),
                ],
            )
            .unwrap();
    }
    f.receiver
        .root
        .finish_release(transfer, releasing.generation)
        .unwrap();
    let replay = run(&f.receiver, f.import(&handle));
    assert_eq!(replay["retention_state"], "released");
    assert_eq!(replay["historical"], true);
    assert_eq!(
        f.receiver.root.retention(transfer).unwrap().unwrap().state,
        RetentionState::Released
    );
}
#[test]
fn configured_compressed_and_expanded_quotas_refuse_before_receipt() {
    let f = Fixture::new();
    f.source
        .root
        .write_json(
            "artifact_limits.json",
            &json!({"max_bundle_bytes":32,"max_expanded_bytes":1048576,"disk_reserve_bytes":0}),
        )
        .unwrap();
    let rejected = f.source.execute(request(
        &f.repo,
        "artifact.export",
        json!({"source":oid(&f.second),"base":oid(&f.first),"retention_handle":f.source_handle}),
    ));
    assert_eq!(rejected.error.unwrap().code, "output_limit");
    f.source.root.write_json("artifact_limits.json",&json!({"max_bundle_bytes":1048576,"max_expanded_bytes":1048576,"disk_reserve_bytes":0})).unwrap();
    let export = f.export(json!([]), false);
    let (handle, _) = f.stage(&export);
    f.receiver
        .root
        .write_json(
            "artifact_limits.json",
            &json!({"max_bundle_bytes":32,"max_expanded_bytes":1048576,"disk_reserve_bytes":0}),
        )
        .unwrap();
    assert_eq!(
        f.receiver.execute(f.import(&handle)).error.unwrap().code,
        "limit_exceeded"
    );
    f.receiver
        .root
        .write_json(
            "artifact_limits.json",
            &json!({"max_bundle_bytes":1048576,"max_expanded_bytes":1024,"disk_reserve_bytes":0}),
        )
        .unwrap();
    assert_eq!(
        f.receiver.execute(f.import(&handle)).error.unwrap().code,
        "storage_limit"
    );
    assert!(
        f.receiver
            .root
            .retention(export["artifact_handle"].as_str().unwrap())
            .unwrap()
            .is_none()
    );
}
#[test]
fn released_pool_evicts_then_new_transfer_rehydrates() {
    let f = Fixture::new();
    let export = f.export(json!([]), false);
    let (handle, _) = f.stage(&export);
    let receipt = run(&f.receiver, f.import(&handle));
    let transfer = receipt["retention_handle"].as_str().unwrap();
    let pin = f.receiver.root.retention(transfer).unwrap().unwrap();
    run(
        &f.receiver,
        request(
            &f.repo,
            "retention.release",
            json!({"handle_id":transfer,"expected_generation":pin.generation,"refs":pin.refs,"reason":"handoff done"}),
        ),
    );
    run(
        &f.receiver,
        request(
            &f.repo,
            "repo.cache-evict",
            json!({"expected_storage_generation":1,"reconstructible":true,"reason":"fixture rehydration"}),
        ),
    );
    assert!(!f.receiver.repositories.pool_path(&f.repo).exists());
    let historical = run(&f.receiver, f.import(&handle));
    assert_eq!(historical["historical"], true);
    assert_eq!(historical["retention_state"], "released");
    assert!(!f.receiver.repositories.pool_path(&f.repo).exists());
    let new_export = f.export(json!([]), false);
    let (new_handle, _) = f.stage(&new_export);
    let rehydrate = f.import(&new_handle);
    f.receiver
        .root
        .inject_write_failure_after(3, aq_git_core::state::WriteFault::BeforeRename);
    assert_eq!(
        f.receiver.execute(rehydrate.clone()).error.unwrap().code,
        "io_error"
    );
    assert!(f.receiver.repositories.pool_path(&f.repo).exists());
    let interrupted: Value = f
        .receiver
        .root
        .read_json(format!("repositories/{}/pool.json", f.repo))
        .unwrap()
        .unwrap();
    assert_eq!(interrupted["lifecycle"], "absent");
    let new_receipt = run(&f.receiver, rehydrate);
    assert_eq!(new_receipt["source"], oid(&f.second));
    let pool: Value = f
        .receiver
        .root
        .read_json(format!("repositories/{}/pool.json", f.repo))
        .unwrap()
        .unwrap();
    assert_eq!(pool["storage_generation"], 3);
    assert_eq!(pool["lifecycle"], "present");
}
#[test]
fn validated_snapshot_enters_pool_without_server_repack_and_checks_advertisement() {
    use std::os::unix::fs::PermissionsExt;
    let mut f = Fixture::new();
    let script = f._temp.path().join("git-no-local-repack");
    fs::write(&script,crate::test_git::script("#!/bin/sh\nis_fetch=0\nis_unbundle=0\nfor arg do [ \"$arg\" != fetch ] || is_fetch=1; [ \"$arg\" != unbundle ] || is_unbundle=1; done\nif [ \"$is_fetch\" = 1 ]; then for arg do case \"$arg\" in */artifacts/quarantine/*) case \"$arg\" in *.bundle) ;; *) printf 'quarantine upload-pack is unavailable\\n' >&2; exit 77;; esac;; esac; done; fi\nif [ \"$is_unbundle\" = 1 ]; then printf 'unbundle\\n' >>\"${0}.calls\"; if [ -f \"${0}.bad-advertisement\" ]; then printf 'unexpected source or ref\\n'; exit 0; fi; fi\nexec @GIT@ \"$@\"\n")).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    f.receiver = RepositoryService::from_state_root_with_git(
        f.receiver.root.as_ref().clone(),
        script.clone(),
    )
    .unwrap();
    let export = f.export(json!([]), false);
    let (handle, _) = f.stage(&export);
    let receipt = run(&f.receiver, f.import(&handle));
    assert_eq!(receipt["source"], oid(&f.second));
    assert_eq!(
        fs::read_to_string(script.with_file_name("git-no-local-repack.calls")).unwrap(),
        "unbundle\n"
    );
    let next = f.export(json!([]), false);
    let (next_handle, _) = f.stage(&next);
    fs::write(
        script.with_file_name("git-no-local-repack.bad-advertisement"),
        "fixture switch",
    )
    .unwrap();
    let error = f.receiver.execute(f.import(&next_handle)).error.unwrap();
    assert_eq!(
        error.code, "git_failed",
        "unexpected import error: {error:?}"
    );
    assert!(error.message.contains("unexpected source or ref"));
    assert!(
        f.receiver
            .root
            .retention(next["artifact_handle"].as_str().unwrap())
            .unwrap()
            .is_none()
    );
}

#[test]
fn whitespace_metadata_survives_export_import_and_worker_checkout() {
    let attributes = "# Diagnostic metadata\ndocs/*.patch whitespace=-blank-at-eol\n";
    let f = Fixture::with_attributes(Some(attributes));
    let export = f.export(json!([]), false);
    let (handle, _) = f.stage(&export);
    let receipt = run(&f.receiver, f.import(&handle));
    assert_eq!(receipt["source"], oid(&f.second));
    let bytes = f
        .receiver
        .repositories
        .git(
            &f.repo,
            vec!["show".into(), format!("{}:.gitattributes", f.second)],
        )
        .unwrap();
    assert_eq!(bytes, attributes.as_bytes());
    let workspace = run(
        &f.receiver,
        request(&f.repo, "workspace.create", json!({"base":oid(&f.second)})),
    );
    assert_eq!(
        fs::read(Path::new(workspace["path"].as_str().unwrap()).join(".gitattributes")).unwrap(),
        attributes.as_bytes()
    );
}
<<<<<<< HEAD

#[test]
fn lfs_pointers_survive_export_import_and_worker_inventory() {
    let attributes = "*.bin filter=lfs diff=lfs merge=lfs -text\n";
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 4096\n",
        "d".repeat(64)
    );
    let temp = tempfile::tempdir().unwrap();
    let remote = temp.path().join("remote");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-b", "main"]);
    fs::write(remote.join("file"), "one\n").unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "one"]);
    let first = git(&remote, &["rev-parse", "HEAD"]);
    fs::write(remote.join(".gitattributes"), attributes).unwrap();
    fs::write(remote.join("asset.bin"), &pointer).unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "two"]);
    let second = git(&remote, &["rev-parse", "HEAD"]);

    let source = crate::service_fixture::open(temp.path().join("source")).unwrap();
    let receiver = crate::service_fixture::open(temp.path().join("receiver")).unwrap();
    let repo = uuid::Uuid::new_v4().to_string();
    run(
        &source,
        request(
            &repo,
            "repo.register",
            json!({"identity":"same-repository","mode":"central","remote_url":remote,"allow_file_transport":true,"allowed_refs":["refs/heads/main"],"feature_profile":"lfs_v1"}),
        ),
    );
    run(&source, request(&repo, "repo.sync", json!({})));
    let retained = run(
        &source,
        request(&repo, "repo.retain_ref", json!({"ref": "refs/heads/main"})),
    );
    let export = run(
        &source,
        request(
            &repo,
            "artifact.export",
            json!({"source":oid(&second),"base":oid(&first),"retention_handle":retained["retention_handle"]}),
        ),
    );
    run(
        &receiver,
        request(
            &repo,
            "repo.register",
            json!({"identity":"same-repository","mode":"worker","binding_generation":1,"feature_profile":"lfs_v1"}),
        ),
    );
    let f = Fixture {
        _temp: temp,
        source,
        receiver,
        repo: repo.clone(),
        first,
        second: second.clone(),
        source_handle: retained["retention_handle"].as_str().unwrap().to_owned(),
    };
    let (handle, _) = f.stage(&export);
    run(&f.receiver, f.import(&handle));
    let inv = run(
        &f.receiver,
        request(
            &repo,
            aq_git_protocol::LFS_INVENTORY,
            json!({"commit": oid(&second)}),
        ),
    );
    assert_eq!(
        inv["totals"],
        json!({"entries": 1, "unique_objects": 1, "unique_bytes": 4096})
    );
}
=======
#[path = "artifact/historical.rs"]
mod historical;
>>>>>>> refs/remotes/central/main
