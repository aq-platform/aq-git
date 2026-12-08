use super::*;
use aq_git_protocol::DIFF_PATCH_PATHS;
use sha2::{Digest, Sha256};
use std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt};
fn unbase64(text: &str) -> Vec<u8> {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let mut acc = 0u32;
    let mut bits = 0;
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
fn tree_state(path: &Path) -> Vec<(String, u64, std::time::SystemTime)> {
    let mut out = vec![];
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let meta = entry.metadata().unwrap();
            if meta.is_dir() {
                stack.push(entry.path());
            }
            out.push((
                entry.path().display().to_string(),
                meta.len(),
                meta.modified().unwrap(),
            ));
        }
    }
    out.sort();
    out
}
#[test]
fn diff_patch_returns_exact_verified_bytes_with_explicit_refusals() {
    let t = tempfile::tempdir().unwrap();
    let remote = t.path().join("remote");
    let [first, second, tree] = create_patch_history(&remote);
    let (m, id) = sync_patch_repo(t.path(), &remote);

    let commits = [first.as_str(), second.as_str()];
    let expected = reference_patch(&remote, commits, &[]);
    assert!(expected.windows(16).any(|w| w == b"GIT binary patch"));
    let answer = assert_exact_patch(&m, &id, commits, &expected);
    assert_empty_patch(&m, &id, &first);
    assert_patch_limits(&m, &id, commits, (&expected, &answer));
    assert_invalid_patch_inputs(&m, &id, commits, &tree);
    assert_patch_operation_scope(&m, &id, commits);
}
fn sync_patch_repo(root: &Path, remote: &Path) -> (RepositoryManager, String) {
    let root = Arc::new(StateRoot::open(root.join("state")).unwrap());
    let m = RepositoryManager::new(root, GitRunner::new(crate::test_git::executable().into()));
    let id = uuid::Uuid::new_v4().to_string();
    m.handle(&request(&id,"repo.register",json!({"identity":"fixture","mode":"central","remote_url":remote,"allow_file_transport":true,"allowed_refs":["refs/heads/main"]}))).unwrap();
    m.handle(&request(
        &id,
        "repo.sync",
        json!({"min_started_at_ms":chrono::Utc::now().timestamp_millis()}),
    ))
    .unwrap();
    (m, id)
}
fn create_patch_history(remote: &Path) -> [String; 3] {
    use std::os::unix::ffi::OsStringExt;
    std::fs::create_dir(remote).unwrap();
    git(remote, &["init", "-b", "main"]);
    std::fs::write(remote.join("text"), "one\ntwo\n").unwrap();
    std::fs::write(remote.join("bin"), [0u8, 1, 2, 3, 255]).unwrap();
    std::fs::write(remote.join("gone"), "bye\n").unwrap();
    git(remote, &["add", "."]);
    git(remote, &["commit", "-m", "one"]);
    let first = git(remote, &["rev-parse", "HEAD"]);
    std::fs::write(remote.join("text"), "one\n2\n").unwrap();
    std::fs::write(remote.join("bin"), [0u8, 9, 2, 3, 255, 254]).unwrap();
    std::fs::remove_file(remote.join("gone")).unwrap();
    std::fs::write(
        remote.join(std::ffi::OsString::from_vec(vec![b'a', 255, b' ', b'"'])),
        "bytes\n",
    )
    .unwrap();
    std::fs::write(remote.join("sp\u{e9}ce name"), "unicode\n").unwrap();
    std::fs::write(remote.join(".gitattributes"), "* diff=external\n").unwrap();
    git(remote, &["add", "-A"]);
    git(remote, &["commit", "-m", "two"]);
    let second = git(remote, &["rev-parse", "HEAD"]);
    let tree = git(remote, &["rev-parse", "HEAD^{tree}"]);
    [first, second, tree]
}
fn reference_patch(remote: &Path, [first, second]: [&str; 2], paths: &[&[u8]]) -> Vec<u8> {
    let out = Command::new(crate::test_git::executable())
        .current_dir(remote)
        .args([
            "diff",
            "--binary",
            "--full-index",
            "--no-ext-diff",
            "--no-textconv",
            first,
            second,
            "--",
        ])
        .args(paths.iter().map(|path| OsStr::from_bytes(path)))
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}
fn assert_exact_patch(
    m: &RepositoryManager,
    id: &str,
    [first, second]: [&str; 2],
    expected: &[u8],
) -> Value {
    let before = tree_state(&m.pool_path(id));
    let q = request(
        id,
        "diff.patch",
        json!({"base":oid(first),"target":oid(second)}),
    );
    let answer = m.handle(&q).unwrap();
    assert_eq!(
        tree_state(&m.pool_path(id)),
        before,
        "diff.patch must not write"
    );
    assert_eq!(answer["format"], "git_diff_binary_full_index_v1");
    assert_eq!(answer["base"], oid(first));
    assert_eq!(answer["target"], oid(second));
    assert_eq!(answer["patch"]["encoding"], "base64");
    let patch = unbase64(answer["patch"]["value"].as_str().unwrap());
    assert_eq!(patch, expected);
    assert_eq!(answer["size"], expected.len());
    assert_eq!(
        answer["sha256"],
        hex::encode(Sha256::digest(expected)).as_str()
    );
    // Not cached: a repeat is computed again and identical.
    assert_eq!(m.handle(&q).unwrap(), answer);
    answer
}
fn assert_empty_patch(m: &RepositoryManager, id: &str, first: &str) {
    // Identical commits give a verifiable empty patch.
    let same = m
        .handle(&request(
            id,
            "diff.patch",
            json!({"base":oid(first),"target":oid(first)}),
        ))
        .unwrap();
    assert_eq!(same["size"], 0);
    assert_eq!(same["patch"]["value"], "");
    assert_eq!(same["sha256"], hex::encode(Sha256::digest(b"")).as_str());
}

fn assert_patch_limits(
    m: &RepositoryManager,
    id: &str,
    [first, second]: [&str; 2],
    (expected, answer): (&[u8], &Value),
) {
    // Explicit size limit: no partial patch, details name the limit.
    let small = expected.len() as u64 - 1;
    let err = m
        .handle(&request(
            id,
            "diff.patch",
            json!({"base":oid(first),"target":oid(second),"max_bytes":small}),
        ))
        .unwrap_err();
    assert_eq!(err.code, "limit_exceeded");
    assert_eq!(err.details["max_bytes"], small);
    let exact = m
        .handle(&request(
            id,
            "diff.patch",
            json!({"base":oid(first),"target":oid(second),"max_bytes":expected.len()}),
        ))
        .unwrap();
    assert_eq!(exact["sha256"], answer["sha256"]);
    for bad in [json!(0), json!(4194305), json!("x")] {
        let err = m
            .handle(&request(
                id,
                "diff.patch",
                json!({"base":oid(first),"target":oid(second),"max_bytes":bad}),
            ))
            .unwrap_err();
        assert!(["limit_exceeded", "invalid_request"].contains(&err.code.as_str()));
    }
}

fn assert_invalid_patch_inputs(
    m: &RepositoryManager,
    id: &str,
    [first, second]: [&str; 2],
    tree: &str,
) {
    // Missing, wrong-type and malformed inputs.
    let missing = m
        .handle(&request(
            id,
            "diff.patch",
            json!({"base":oid(first),"target":oid(&"c".repeat(40))}),
        ))
        .unwrap_err();
    assert_eq!(missing.code, "object_unavailable");
    let wrong = m
        .handle(&request(
            id,
            "diff.patch",
            json!({"base":oid(first),"target":oid(tree)}),
        ))
        .unwrap_err();
    assert_eq!(wrong.code, "invalid_request");
    for params in [
        json!({"base":oid(first)}),
        json!({"base":first,"target":second}),
        json!({"base":oid(first),"target":oid(second),"limit":1}),
    ] {
        assert_eq!(
            m.handle(&request(id, "diff.patch", params))
                .unwrap_err()
                .code,
            "invalid_request"
        );
    }
}

fn assert_patch_operation_scope(m: &RepositoryManager, id: &str, [first, second]: [&str; 2]) {
    // Patches are not batchable, and the name-status diff keeps its shape.
    let batch = m
        .handle(&request(
            id,
            "query.batch",
            json!({"items":[{"operation":"diff.patch","params":{"base":oid(first),"target":oid(second)}}]}),
        ))
        .unwrap();
    assert_eq!(batch["items"][0]["ok"], false);
    let names = m
        .handle(&request(
            id,
            "diff",
            json!({"base":oid(first),"target":oid(second)}),
        ))
        .unwrap();
    assert!(names["entries"].is_array() && names["truncated"] == false);
}

fn selected_params([base, target]: [&str; 2], paths: &[&[u8]]) -> Value {
    let encoded = paths
        .iter()
        .map(|path| match std::str::from_utf8(path) {
            Ok(text) => json!(text),
            Err(_) => json!({"encoding":"hex","value":hex::encode(path)}),
        })
        .collect::<Vec<_>>();
    let mut sorted = paths.to_vec();
    sorted.sort_unstable();
    let encoded_set = sorted.join(&0);
    let digest = if sorted.is_empty() {
        Sha256::digest(b"")
    } else {
        Sha256::digest([encoded_set.as_slice(), &[0]].concat())
    };
    json!({"base":oid(base),"target":oid(target),"paths":encoded,"selection_sha256":hex::encode(digest)})
}

fn selected_request(id: &str, commits: [&str; 2], paths: &[&[u8]]) -> Request {
    let mut q = request(id, DIFF_PATCH_PATHS, selected_params(commits, paths));
    q.operation_id = None;
    q
}

const LITERAL_PATH: &[u8] = b"nested/:(glob)*?[x]\t\n";
const RAW_PATH: &[u8] = b"raw\xff";

fn create_selected_history(remote: &Path) -> [String; 2] {
    fs::create_dir(remote).unwrap();
    git(remote, &["init", "-b", "main"]);
    fs::create_dir(remote.join("nested")).unwrap();
    for path in [
        b"text".as_slice(),
        b"gone",
        b"execute",
        b"old-name",
        b"unchanged",
        b"nested/outside",
        b"--",
        b":",
        LITERAL_PATH,
        RAW_PATH,
    ] {
        fs::write(remote.join(OsStr::from_bytes(path)), path).unwrap();
    }
    fs::write(remote.join("bin"), [0, 1, 2, 3, 255]).unwrap();
    git(remote, &["add", "--", "."]);
    git(remote, &["commit", "-m", "before"]);
    let base = git(remote, &["rev-parse", "HEAD"]);

    for path in [
        b"text".as_slice(),
        b"nested/outside",
        b"--",
        b":",
        LITERAL_PATH,
        RAW_PATH,
    ] {
        fs::write(remote.join(OsStr::from_bytes(path)), "after\n").unwrap();
    }
    fs::write(remote.join("bin"), [0, 2, 3, 4, 255]).unwrap();
    fs::remove_file(remote.join("gone")).unwrap();
    fs::rename(remote.join("old-name"), remote.join("new-name")).unwrap();
    git(remote, &["add", "-A"]);
    git(remote, &["update-index", "--chmod=+x", "execute"]);
    git(remote, &["commit", "-m", "after"]);
    [base, git(remote, &["rev-parse", "HEAD"])]
}

fn assert_selected_answer(answer: &Value, q: &Request, expected: &[u8]) {
    assert_eq!(answer["format"], "git_diff_binary_full_index_v1");
    assert_eq!(answer["repository_id"], json!(q.repository_id));
    assert_eq!(
        answer["binding_generation"],
        json!(q.expected_binding_generation)
    );
    for field in ["base", "target", "selection_sha256"] {
        assert_eq!(answer[field], q.params[field]);
    }
    assert_eq!(answer["patch"]["encoding"], "base64");
    assert_eq!(
        unbase64(answer["patch"]["value"].as_str().unwrap()),
        expected
    );
    assert_eq!(answer["size"], expected.len());
    assert_eq!(answer["sha256"], hex::encode(Sha256::digest(expected)));
}

#[test]
fn diff_patch_paths_matches_git_for_exact_literal_paths_and_rename_sides() {
    let t = tempfile::tempdir().unwrap();
    let remote = t.path().join("remote");
    let commits = create_selected_history(&remote);
    let commits = commits.each_ref().map(String::as_str);
    let (m, id) = sync_patch_repo(t.path(), &remote);
    let before = tree_state(&m.pool_path(&id));
    let selected: &[&[u8]] = &[
        b"new-name",
        b"old-name",
        b"bin",
        b"text",
        b"gone",
        b"execute",
        b"unchanged",
        LITERAL_PATH,
        RAW_PATH,
        b"--",
        b":",
    ];
    let expected = reference_patch(&remote, commits, selected);
    let patch = String::from_utf8_lossy(&expected);
    for evidence in [
        "rename from old-name",
        "rename to new-name",
        "GIT binary patch",
        "deleted file mode",
        "new mode 100755",
    ] {
        assert!(
            patch.contains(evidence),
            "missing {evidence} from the reference patch"
        );
    }
    assert!(!patch.contains("nested/outside"));
    let q = selected_request(&id, commits, selected);
    let answer = m.handle(&q).unwrap();
    assert_selected_answer(&answer, &q, &expected);
    let mut reordered = q.clone();
    reordered.params["paths"].as_array_mut().unwrap().reverse();
    assert_eq!(m.handle(&reordered).unwrap(), answer);
    for side in [b"old-name".as_slice(), b"new-name"] {
        let q = selected_request(&id, commits, &[side]);
        let expected = reference_patch(&remote, commits, &[side]);
        assert!(!expected.is_empty());
        assert_selected_answer(&m.handle(&q).unwrap(), &q, &expected);
    }
    for paths in [&[][..], &[b"unchanged".as_slice()][..]] {
        let q = selected_request(&id, commits, paths);
        assert_selected_answer(&m.handle(&q).unwrap(), &q, b"");
    }
    assert_eq!(tree_state(&m.pool_path(&id)), before);
}

#[test]
fn diff_patch_paths_refuses_incomplete_invalid_or_unbound_selections() {
    let t = tempfile::tempdir().unwrap();
    let remote = t.path().join("remote");
    let commits = create_selected_history(&remote);
    let commits = commits.each_ref().map(String::as_str);
    let (m, id) = sync_patch_repo(t.path(), &remote);
    let valid = selected_request(&id, commits, &[b"text", b"unchanged"]);
    let mut omitted = valid.clone();
    omitted.params["paths"].as_array_mut().unwrap().pop();
    assert_eq!(
        m.handle(&omitted).unwrap_err().message,
        "selection_sha256 must match the complete path set"
    );
    for field in ["paths", "selection_sha256", "base", "target"] {
        let mut missing = valid.clone();
        missing.params.as_object_mut().unwrap().remove(field);
        assert_eq!(m.handle(&missing).unwrap_err().code, "invalid_request");
    }
    for paths in [
        &[b"nonexistent".as_slice()][..],
        &[b"nested".as_slice()][..],
        &[b"nested".as_slice(), LITERAL_PATH][..],
        &[b"text".as_slice(), b"text"][..],
        &[b"/text".as_slice()][..],
        &[b"nested//outside".as_slice()][..],
        &[b"nested/../text".as_slice()][..],
        &[b"./text".as_slice()][..],
        &[b"text/".as_slice()][..],
        &[b"".as_slice()][..],
        &[b"text\0".as_slice()][..],
    ] {
        let q = selected_request(&id, commits, paths);
        assert_eq!(
            m.handle(&q).unwrap_err().code,
            "invalid_request",
            "{paths:?}"
        );
    }
    for paths in [
        json!(null),
        json!("text"),
        json!([true]),
        json!([{"encoding":"hex","value":"broken"}]),
        json!(["text",{"encoding":"hex","value":"74657874"}]),
    ] {
        let mut invalid = valid.clone();
        invalid.params["paths"] = paths;
        assert_eq!(m.handle(&invalid).unwrap_err().code, "invalid_request");
    }
    for (generation, code) in [(None, "invalid_request"), (Some(2), "binding_conflict")] {
        let mut q = valid.clone();
        q.expected_binding_generation = generation;
        assert_eq!(m.handle(&q).unwrap_err().code, code);
    }
    let mut wrong_commit = selected_request(&id, commits, &[]);
    wrong_commit.params["base"] = oid(&git(&remote, &["rev-parse", "HEAD^{tree}"]));
    assert_eq!(m.handle(&wrong_commit).unwrap_err().code, "invalid_request");
    wrong_commit.params["base"] = oid(&"a".repeat(40));
    assert_eq!(
        m.handle(&wrong_commit).unwrap_err().code,
        "object_unavailable"
    );
    let batch = m
        .handle(&request(
            &id,
            "query.batch",
            json!({"items":[{"operation":DIFF_PATCH_PATHS,"params":valid.params}]}),
        ))
        .unwrap();
    assert_eq!(batch["items"][0]["ok"], false);
}

#[test]
fn diff_patch_paths_enforces_byte_budgets_and_returns_small_subset_of_large_diff() {
    use aq_git_core::repository::{
        DIFF_PATCH_MAX_BYTES, DIFF_PATCH_MAX_PATHS, DIFF_PATCH_PATH_BYTES,
    };
    let t = tempfile::tempdir().unwrap();
    let remote = t.path().join("remote");
    let [base, _] = create_selected_history(&remote);
    fs::write(remote.join("large"), vec![b'x'; DIFF_PATCH_MAX_BYTES]).unwrap();
    git(&remote, &["add", "large"]);
    git(&remote, &["commit", "-m", "unselected large change"]);
    let target = git(&remote, &["rev-parse", "HEAD"]);
    let commits = [base.as_str(), target.as_str()];
    let (m, id) = sync_patch_repo(t.path(), &remote);
    let legacy = request(
        &id,
        "diff.patch",
        json!({"base":oid(&base),"target":oid(&target)}),
    );
    assert_eq!(m.handle(&legacy).unwrap_err().code, "limit_exceeded");
    let large = selected_request(&id, commits, &[b"large"]);
    let err = m.handle(&large).unwrap_err();
    assert_eq!(err.code, "limit_exceeded");
    assert_eq!(err.details["max_bytes"], DIFF_PATCH_MAX_BYTES);

    let paths = [b"text".as_slice(), b"bin"];
    let expected = reference_patch(&remote, commits, &paths);
    let mut small = selected_request(&id, commits, &paths);
    small.params["max_bytes"] = json!(expected.len());
    assert_selected_answer(&m.handle(&small).unwrap(), &small, &expected);
    small.params["max_bytes"] = json!(expected.len() - 1);
    let err = m.handle(&small).unwrap_err();
    assert_eq!(err.code, "limit_exceeded");
    assert_eq!(err.details["max_bytes"], expected.len() - 1);
    let empty = selected_request(&id, commits, &[]);
    assert_selected_answer(&m.handle(&empty).unwrap(), &empty, b"");

    for paths in [
        json!(vec!["p"; DIFF_PATCH_MAX_PATHS + 1]),
        json!(
            (0..17)
                .map(|i| format!("{i:02}{}", "x".repeat(4094)))
                .collect::<Vec<_>>()
        ),
    ] {
        let mut invalid = empty.clone();
        invalid.params["paths"] = paths;
        let err = m.handle(&invalid).unwrap_err();
        assert_eq!(err.code, "limit_exceeded");
        assert_eq!(err.details["max_paths"], DIFF_PATCH_MAX_PATHS);
        assert_eq!(err.details["max_path_bytes"], DIFF_PATCH_PATH_BYTES);
    }
}
