use super::*;
use std::io::Write;

fn git_executable() -> std::path::PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("git"))
        .find(|path| path.is_absolute() && path.is_file())
        .expect("real Git executable on PATH")
}

fn store(pool: &Path, kind: &str, bytes: &[u8]) -> String {
    let mut child = Command::new(git_executable())
        .current_dir(pool)
        .args(["hash-object", "--literally", "-w", "-t", kind, "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn fixture() -> (tempfile::TempDir, RepositoryManager, String) {
    let t = tempfile::tempdir().unwrap();
    let m = RepositoryManager::new(
        Arc::new(StateRoot::open(t.path().join("state")).unwrap()),
        GitRunner::new(git_executable()),
    );
    let id = uuid::Uuid::new_v4().to_string();
    m.handle(&request(
        &id,
        "repo.register",
        json!({"identity":"tree fixture","mode":"worker"}),
    ))
    .unwrap();
    (t, m, id)
}

fn entry(mode: &str, name: &[u8], object: &str) -> Vec<u8> {
    let mut out = format!("{mode} ").into_bytes();
    out.extend(name);
    out.push(0);
    out.extend(hex::decode(object).unwrap());
    out
}

fn lookup(id: &str, object: &str, name: Value) -> Request {
    request(
        id,
        "tree",
        json!({"oid":oid(object),"entry":name,"limit":1}),
    )
}

fn utf8(name: &str) -> Value {
    json!({"encoding":"utf8","value":name})
}

#[test]
fn literal_tree_entry_large_parent_modes_bytes_deletion_and_legacy() {
    let (_t, m, id) = fixture();
    let pool = m.pool_path(&id);
    let blob = store(&pool, "blob", b"content");
    let subtree = store(&pool, "tree", &[]);
    let missing_link = "c".repeat(40);
    let names = [
        (
            b"*(literal)?[x]".as_slice(),
            "100644",
            "blob",
            blob.as_str(),
        ),
        (b"-option", "100644", "blob", blob.as_str()),
        (b":(glob)**", "100644", "blob", blob.as_str()),
        (b"a\\b\t\n", "100644", "blob", blob.as_str()),
        (b"executable", "100755", "blob", blob.as_str()),
        (b"gitlink", "160000", "commit", missing_link.as_str()),
        (b"symlink", "120000", "blob", blob.as_str()),
        (b"tree", "40000", "tree", subtree.as_str()),
        (b"\xff\xfe", "100644", "blob", blob.as_str()),
    ];
    let mut records = names
        .iter()
        .map(|(name, mode, _, object)| (name.to_vec(), entry(mode, name, object)))
        .collect::<Vec<_>>();
    for n in 0..900 {
        let name = format!("large-{n:04}-{}", "x".repeat(80)).into_bytes();
        records.push((name.clone(), entry("100644", &name, &blob)));
    }
    records.sort_by(|a, b| a.0.cmp(&b.0));
    let raw = records
        .into_iter()
        .flat_map(|(_, bytes)| bytes)
        .collect::<Vec<_>>();
    let tree = store(&pool, "tree", &raw);
    let commit = store(&pool, "commit",
        format!("tree {tree}\nauthor Fixture <f@example.test> 1 +0000\ncommitter Fixture <f@example.test> 1 +0000\n\nfixture\n").as_bytes());
    let legacy = request(&id, "tree", json!({"oid":oid(&commit),"limit":1000}));
    assert_eq!(m.handle(&legacy).unwrap_err().code, "limit_exceeded");
    for object in [&tree, &commit] {
        for (name, mode, kind, expected_oid) in names {
            let wire_name = match std::str::from_utf8(name) {
                Ok(name) => utf8(name),
                Err(_) => json!({"encoding":"hex","value":hex::encode(name)}),
            };
            let result = m.handle(&lookup(&id, object, wire_name.clone())).unwrap();
            let expected_mode = if mode == "40000" { "040000" } else { mode };
            assert_eq!(
                result,
                json!({"entries":[{"mode":expected_mode,"type":kind,
                "oid":oid(expected_oid),"path":wire_name}],"truncated":false})
            );
        }
        assert_eq!(
            m.handle(&lookup(&id, object, utf8("absent"))).unwrap(),
            json!({"entries":[],"truncated":false})
        );
        let last = format!("large-0899-{}", "x".repeat(80));
        assert_eq!(
            m.handle(&lookup(&id, object, utf8(&last))).unwrap()["entries"][0]["oid"],
            oid(&blob)
        );
    }
    let hex_name = json!({"encoding":"hex","value":hex::encode(b"executable")});
    let hex_result = m.handle(&lookup(&id, &tree, hex_name)).unwrap();
    assert_eq!(
        hex_result,
        m.handle(&lookup(&id, &tree, utf8("executable"))).unwrap()
    );
    let batch = request(
        &id,
        "query.batch",
        json!({"items":[
            {"operation":"tree","params":{"oid":oid(&tree),"entry":utf8("executable"),"limit":1}}
        ]}),
    );
    assert_eq!(m.handle(&batch).unwrap()["items"][0]["result"], hex_result);
    let deleted = store(&pool, "tree", &entry("100644", b"other", &blob));
    assert_eq!(
        m.handle(&lookup(&id, &deleted, utf8("executable")))
            .unwrap(),
        json!({"entries":[],"truncated":false})
    );
    let small = request(&id, "tree", json!({"oid":oid(&deleted)}));
    let result = m.handle(&small).unwrap();
    assert_eq!(result["entries"][0]["path"], utf8("other"));
    assert_eq!(result["truncated"], false);
    let old_bounded = request(&id, "tree", json!({"oid":oid(&tree),"limit":1}));
    assert_eq!(m.handle(&old_bounded).unwrap()["truncated"], true);
    let recursive = request(&id, "tree", json!({"oid":oid(&deleted),"recursive":true}));
    assert_eq!(m.handle(&recursive).unwrap(), result);
    // Metadata stays available even when the referenced blob is unavailable.
    std::fs::remove_file(pool.join("objects").join(&blob[..2]).join(&blob[2..])).unwrap();
    m.clear_cache();
    assert_eq!(
        m.handle(&lookup(&id, &tree, utf8("symlink"))).unwrap()["entries"][0]["oid"],
        oid(&blob)
    );
}

#[test]
fn literal_tree_entry_rejects_options_binding_missing_and_wrong_types() {
    let (_t, m, id) = fixture();
    let pool = m.pool_path(&id);
    let tree = store(&pool, "tree", &[]);
    for name in [
        Value::Null,
        utf8(""),
        utf8("."),
        utf8(".."),
        utf8("a/b"),
        utf8("a\0b"),
        utf8(&"a".repeat(4097)),
        json!({"encoding":"hex","value":"0"}),
        json!({"encoding":"hex","value":"zz"}),
        json!({"encoding":"hex","value":"00"}),
        json!({"encoding":"hex","value":"2f"}),
        json!({"encoding":"base64","value":"YQ=="}),
        json!({"encoding":"utf8","value":"a","extra":true}),
        json!({"encoding":"utf8","value":1}),
    ] {
        assert_eq!(
            m.handle(&lookup(&id, &tree, name)).unwrap_err().code,
            "invalid_request"
        );
    }
    for params in [
        json!({"oid":oid(&tree),"entry":utf8("a")}),
        json!({"oid":oid(&tree),"entry":utf8("a"),"limit":2}),
        json!({"oid":oid(&tree),"entry":utf8("a"),"limit":1,"recursive":false}),
        json!({"oid":oid(&tree),"entry":utf8("a"),"limit":1,"recursive":true}),
        json!({"oid":oid(&tree),"entry":utf8("a"),"limit":1,"path":"a"}),
    ] {
        assert_eq!(
            m.handle(&request(&id, "tree", params)).unwrap_err().code,
            "invalid_request"
        );
    }
    let mut wrong = lookup(&id, &tree, utf8("a"));
    wrong.expected_binding_generation = Some(99);
    assert_eq!(m.handle(&wrong).unwrap_err().code, "binding_conflict");
    wrong.repository_id = Some(uuid::Uuid::new_v4().to_string());
    assert_eq!(m.handle(&wrong).unwrap_err().code, "repository_not_found");
    assert_eq!(
        m.handle(&lookup(&id, &"d".repeat(40), utf8("a")))
            .unwrap_err()
            .code,
        "object_unavailable"
    );
    let blob = store(&pool, "blob", b"not a tree");
    assert_eq!(
        m.handle(&lookup(&id, &blob, utf8("a"))).unwrap_err().code,
        "invalid_request"
    );
}

#[test]
fn literal_tree_entry_refuses_partial_malformed_ambiguous_and_oversized_evidence() {
    let (_t, m, id) = fixture();
    let pool = m.pool_path(&id);
    let blob = store(&pool, "blob", b"data");
    let valid = entry("100644", b"a", &blob);
    for bytes in [
        [valid.clone(), b"broken".to_vec()].concat(),
        valid[..valid.len() - 1].to_vec(),
        [valid.clone(), valid.clone()].concat(),
        entry("100600", b"a", &blob),
        entry("100644", b"a/b", &blob),
        entry("100644", b"", &blob),
    ] {
        let tree = store(&pool, "tree", &bytes);
        for name in ["a", "absent"] {
            assert_eq!(
                m.handle(&lookup(&id, &tree, utf8(name))).unwrap_err().code,
                "git_failed"
            );
        }
    }
    for header in [
        format!("tree {}", "a".repeat(40)),
        "tree invalid\n".to_owned(),
        format!("tree {blob}\n\n"),
    ] {
        let commit = store(&pool, "commit", header.as_bytes());
        assert_eq!(
            m.handle(&lookup(&id, &commit, utf8("a"))).unwrap_err().code,
            "git_failed"
        );
    }
    let missing_tree_commit = store(
        &pool,
        "commit",
        format!("tree {}\n\n", "d".repeat(40)).as_bytes(),
    );
    assert_eq!(
        m.handle(&lookup(&id, &missing_tree_commit, utf8("a")))
            .unwrap_err()
            .code,
        "object_unavailable"
    );
    let huge = store(&pool, "tree", &vec![b'x'; 16 * 1024 * 1024 + 1]);
    assert_eq!(
        m.handle(&lookup(&id, &huge, utf8("a"))).unwrap_err().code,
        "limit_exceeded"
    );
    let valid_tree = store(&pool, "tree", &valid);
    assert_eq!(
        m.handle(&lookup(&id, &valid_tree, utf8("a"))).unwrap()["entries"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}
