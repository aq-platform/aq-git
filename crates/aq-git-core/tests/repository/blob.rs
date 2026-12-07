use super::*;

const MIB: usize = 1024 * 1024;

/// A synced central repository whose head holds `notes/output.json`, a directory `notes`,
/// a gitlink `vendor` and `big.bin` of `MIB + 1` bytes.
fn blob_fixture() -> (tempfile::TempDir, RepositoryManager, String, String) {
    let t = tempfile::tempdir().unwrap();
    let remote = t.path().join("remote");
    std::fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-b", "main"]);
    std::fs::create_dir(remote.join("notes")).unwrap();
    std::fs::write(remote.join("notes/output.json"), b"{\"score\":1}\n\xff").unwrap();
    std::fs::write(remote.join("big.bin"), vec![b'x'; MIB + 1]).unwrap();
    git(&remote, &["add", "."]);
    let submodule = "c".repeat(40);
    git(
        &remote,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{submodule},vendor"),
        ],
    );
    git(&remote, &["commit", "-m", "files"]);
    let head = git(&remote, &["rev-parse", "HEAD"]);
    let root = Arc::new(StateRoot::open(t.path().join("state")).unwrap());
    let m = RepositoryManager::new(root, GitRunner::new(crate::test_git::executable().into()));
    let id = uuid::Uuid::new_v4().to_string();
    m.handle(&request(&id,"repo.register",json!({"identity":"fixture","mode":"central","remote_url":remote,"allow_file_transport":true,"allowed_refs":["refs/heads/main"]}))).unwrap();
    m.handle(&request(&id, "repo.sync", json!({}))).unwrap();
    (t, m, id, head)
}

fn blob(id: &str, commit: &str, path: &str, max_bytes: usize) -> Request {
    request(
        id,
        "blob",
        json!({"commit":oid(commit),"path":path,"max_bytes":max_bytes}),
    )
}

fn decode(text: &str) -> Vec<u8> {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for byte in text.bytes().take_while(|b| *b != b'=') {
        acc = (acc << 6) | A.iter().position(|a| *a == byte).unwrap() as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

#[test]
fn blob_returns_a_file_at_a_commit() {
    let (t, m, id, head) = blob_fixture();
    let answer = m
        .handle(&blob(&id, &head, "notes/output.json", MIB))
        .unwrap();
    let expected = b"{\"score\":1}\n\xff";
    let expected_oid = git(
        &t.path().join("remote"),
        &["rev-parse", &format!("{head}:notes/output.json")],
    );
    assert_eq!(answer["oid"], oid(&expected_oid));
    assert_eq!(answer["size"], expected.len());
    assert_eq!(decode(answer["content_base64"].as_str().unwrap()), expected);
    let exact = m
        .handle(&blob(&id, &head, "notes/output.json", expected.len()))
        .unwrap();
    assert_eq!(exact, answer);
    let mut unknown = blob(&id, &head, "notes/output.json", MIB);
    unknown.params["extra"] = json!(true);
    assert_eq!(m.handle(&unknown).unwrap_err().code, "invalid_request");
    let mut missing_limit = blob(&id, &head, "notes/output.json", MIB);
    missing_limit
        .params
        .as_object_mut()
        .unwrap()
        .remove("max_bytes");
    assert_eq!(
        m.handle(&missing_limit).unwrap_err().code,
        "invalid_request"
    );
    for bad in [
        "",
        "/notes/output.json",
        "notes//output.json",
        "notes/../big.bin",
        "./big.bin",
    ] {
        assert_eq!(
            m.handle(&blob(&id, &head, bad, MIB)).unwrap_err().code,
            "invalid_request",
            "{bad:?}"
        );
    }
    let batch = request(
        &id,
        "query.batch",
        json!({"items":[{"operation":"blob","params":{"commit":oid(&head),"path":"big.bin","max_bytes":1}}]}),
    );
    assert_eq!(
        m.handle(&batch).unwrap()["items"][0]["error"]["code"],
        "invalid_request"
    );
}

#[test]
fn blob_refuses_a_missing_path() {
    let (_t, m, id, head) = blob_fixture();
    for path in [
        "absent.json",
        "notes/absent.json",
        "big.bin/inner",
        "vendor/file",
    ] {
        let error = m.handle(&blob(&id, &head, path, MIB)).unwrap_err();
        assert_eq!(error.code, "not_found", "{path}");
        assert_eq!(error.details["path"], path);
    }
    let missing_commit = "d".repeat(40);
    assert_eq!(
        m.handle(&blob(&id, &missing_commit, "big.bin", MIB))
            .unwrap_err()
            .code,
        "object_unavailable"
    );
}

#[test]
fn blob_refuses_a_directory() {
    let (_t, m, id, head) = blob_fixture();
    for path in ["notes", "vendor"] {
        let error = m.handle(&blob(&id, &head, path, MIB)).unwrap_err();
        assert_eq!(error.code, "not_a_file", "{path}");
        assert!(error.details.get("content_base64").is_none());
    }
}

#[test]
fn blob_refuses_a_file_over_the_limit() {
    let (_t, m, id, head) = blob_fixture();
    let error = m.handle(&blob(&id, &head, "big.bin", MIB)).unwrap_err();
    assert_eq!(error.code, "too_large");
    assert_eq!(error.details["size"], MIB + 1);
    assert_eq!(error.details["max_bytes"], MIB);
    assert!(error.details.get("content_base64").is_none());
    let small = m
        .handle(&blob(&id, &head, "notes/output.json", 3))
        .unwrap_err();
    assert_eq!(small.code, "too_large");
    assert_eq!(small.details["size"], 13);
    // The refusal leaves the reader usable for the next request.
    assert_eq!(
        m.handle(&blob(&id, &head, "notes/output.json", MIB))
            .unwrap()["size"],
        13
    );
}

#[test]
fn blob_refuses_a_limit_over_one_mebibyte() {
    let (_t, m, id, head) = blob_fixture();
    for max_bytes in [MIB + 1, 0] {
        let error = m
            .handle(&blob(&id, &head, "notes/output.json", max_bytes))
            .unwrap_err();
        assert_eq!(error.code, "limit_exceeded", "{max_bytes}");
        assert_eq!(error.details["max_bytes"], MIB);
    }
}
