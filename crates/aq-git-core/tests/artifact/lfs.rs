use super::*;
use sha2::{Digest, Sha256};

fn pointer(bytes: &[u8]) -> (String, String) {
    let digest = hex::encode(Sha256::digest(bytes));
    (
        format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{digest}\nsize {}\n",
            bytes.len()
        ),
        digest,
    )
}

fn seed_object(directory: &Path, sha256: &str, bytes: &[u8]) {
    let prefix = directory.join(&sha256[..2]).join(&sha256[2..4]);
    fs::create_dir_all(&prefix).unwrap();
    fs::write(prefix.join(sha256), bytes).unwrap();
}

#[test]
fn lfs_range_import_restores_edited_and_reverted_revisions_offline() {
    let mut f = Fixture::new();
    let remote = f._temp.path().join("remote");
    let asset = (0_u8..=255).collect::<Vec<_>>().repeat(4096);
    let mut edit = asset.clone();
    edit.extend_from_slice(b"revision 2");
    let (original_pointer, original_hash) = pointer(&asset);
    let (edited_pointer, edited_hash) = pointer(&edit);
    let path = "design/brand logo.bin";
    fs::create_dir(remote.join("design")).unwrap();
    fs::write(
        remote.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    fs::write(remote.join(path), &original_pointer).unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "track asset"]);
    fs::write(remote.join(path), &edited_pointer).unwrap();
    git(&remote, &["commit", "-am", "edit asset"]);
    let edited = git(&remote, &["rev-parse", "HEAD"]);
    git(&remote, &["revert", "--no-edit", &edited]);
    let reverted = git(&remote, &["rev-parse", "HEAD"]);
    f.second = reverted.clone();
    let repo = &f.repo;
    run(&f.source, request(repo, "repo.sync", json!({})));
    let retained = run(
        &f.source,
        request(repo, "repo.retain_ref", json!({"ref":"refs/heads/main"})),
    );
    f.source_handle = retained["retention_handle"].as_str().unwrap().to_owned();
    let custody = f
        .source
        .root
        .path()
        .join(format!("repositories/{repo}/objects.git/lfs/objects"));
    seed_object(&custody, &original_hash, &asset);
    seed_object(&custody, &edited_hash, &edit);

    let export = f.export(json!([]), false);
    let (handle, directory) = f.stage(&export);
    assert_eq!(export["lfs"]["objects"], 2);
    let import = f.import(&handle);
    let staged = directory.join("lfs/objects");
    seed_object(&staged, &original_hash, &asset);
    let missing = f.receiver.execute(import.clone());
    assert_eq!(missing.operation_state.as_deref(), Some("pending"));
    assert_eq!(
        missing.error.unwrap().details["missing"],
        json!([{"sha256":edited_hash,"size":edit.len()}])
    );
    assert!(
        f.receiver
            .root
            .retention(export["retention_handle"].as_str().unwrap())
            .unwrap()
            .is_none()
    );
    seed_object(&staged, &edited_hash, &edit);
    let receipt = run(&f.receiver, import.clone());
    assert_eq!(run(&f.receiver, import), receipt);
    assert_eq!(receipt["lfs"]["revisions"], 5);

    let mut collision = request(
        repo,
        "artifact.export",
        json!({
            "source":oid(&reverted),"base":oid(&reverted),"retention_handle":receipt["retention_handle"]
        }),
    );
    collision.operation_id = receipt["retention_handle"].as_str().map(str::to_owned);
    let refusal = f.receiver.execute(collision);
    assert_eq!(refusal.error.unwrap().code, "retention_cycle");
    let collected = run(
        &f.receiver,
        request(repo, "maintenance", json!({"kind":"lfs"})),
    );
    assert_eq!(collected["removed_objects"], 0);
    fs::remove_dir_all(&directory).unwrap();
    fs::remove_dir_all(&remote).unwrap();
    let pool = f
        .receiver
        .root
        .path()
        .join(format!("repositories/{repo}/objects.git"));
    for (commit, digest, text, bytes) in [
        (edited, edited_hash, edited_pointer, edit),
        (reverted, original_hash, original_pointer, asset),
    ] {
        let inventory = run(
            &f.receiver,
            request(repo, "lfs.inventory", json!({"commit":oid(&commit)})),
        );
        let pointer_oid = git(&pool, &["rev-parse", &format!("{commit}:{path}")]);
        assert_eq!(
            git(&pool, &["cat-file", "blob", &pointer_oid]),
            text.trim_end()
        );
        assert_eq!(
            inventory["entries"],
            json!([{
                "path":{"encoding":"utf8","value":path},"mode":"100644","blob_oid":oid(&pointer_oid),
                "sha256":digest,"size":bytes.len()
            }])
        );
        let stored = pool
            .join("lfs/objects")
            .join(&digest[..2])
            .join(&digest[2..4])
            .join(&digest);
        assert_eq!(fs::read(stored).unwrap(), bytes);
    }
}

#[test]
fn lfs_range_rejects_conflicting_lengths_across_revisions() {
    let f = Fixture::new();
    let remote = f._temp.path().join("remote");
    let (pointer, _) = pointer(b"fixture");
    fs::write(
        remote.join(".gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    fs::write(remote.join("asset.bin"), &pointer).unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "original pointer"]);
    fs::write(
        remote.join("asset.bin"),
        pointer.replace("size 7", "size 8"),
    )
    .unwrap();
    git(&remote, &["commit", "-am", "conflicting pointer"]);
    let tip = git(&remote, &["rev-parse", "HEAD"]);
    run(&f.source, request(&f.repo, "repo.sync", json!({})));
    let retained = run(
        &f.source,
        request(&f.repo, "repo.retain_ref", json!({"ref":"refs/heads/main"})),
    );
    let result = f.source.execute(request(
        &f.repo,
        "artifact.export",
        json!({
            "source":oid(&tip),"base":oid(&f.first),"retention_handle":retained["retention_handle"]
        }),
    ));
    assert_eq!(result.error.unwrap().code, "lfs_pointer_inconsistent");
}
