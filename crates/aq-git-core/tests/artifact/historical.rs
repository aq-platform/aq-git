use super::*;

fn retain(f: &Fixture, source: Value) -> Request {
    let mut params = json!({"repository_identity":"same-repository","commit":oid(&f.first)});
    params
        .as_object_mut()
        .unwrap()
        .extend(source.as_object().unwrap().clone());
    let mut wire: Value = serde_json::from_str(include_str!(
        "../../../../protocol/v1/examples/repo-retain_commit.request.json"
    ))
    .unwrap();
    wire["repository_id"] = json!(f.repo);
    wire["operation_id"] = json!(uuid::Uuid::new_v4().to_string());
    wire["params"] = params;
    aq_git_protocol::decode_request(&serde_json::to_vec(&wire).unwrap()).unwrap()
}

fn export_commit(f: &Fixture, retained: &Value) -> Value {
    run(
        &f.source,
        request(
            &f.repo,
            "artifact.export",
            json!({
                "source":oid(&f.first),"base":oid(&f.first),"retention_handle":retained["retention_handle"]
            }),
        ),
    )
}

fn release(f: &Fixture, retained: &Value) -> Request {
    let pin = f
        .source
        .root
        .retention(retained["retention_handle"].as_str().unwrap())
        .unwrap()
        .unwrap();
    request(
        &f.repo,
        "retention.release",
        json!({"handle_id":pin.id,"expected_generation":pin.generation,"refs":pin.refs,"reason":"consumer finished"}),
    )
}

#[test]
fn historical_child_restores_a_from_child_bundle_after_b_and_upstream_removal() {
    let mut f = Fixture::new();
    // Start the central child pool cold, after main has already moved A -> B.
    f.source = crate::service_fixture::open(f._temp.path().join("cold-source")).unwrap();
    let remote = f._temp.path().join("remote");
    run(
        &f.source,
        request(
            &f.repo,
            "repo.register",
            json!({"identity":"same-repository","mode":"central","remote_url":remote,"allow_file_transport":true,"allowed_refs":["refs/heads/main"]}),
        ),
    );
    let parent = f._temp.path().join("parent-project");
    fs::create_dir(&parent).unwrap();
    git(&parent, &["init", "-b", "main"]);
    fs::write(
        parent.join(".gitmodules"),
        "[submodule \"shared\"]\npath = deps/shared\nurl = ../child-project\n",
    )
    .unwrap();
    git(&parent, &["add", ".gitmodules"]);
    git(
        &parent,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},deps/shared", f.first),
        ],
    );
    git(&parent, &["commit", "-m", "parent pins child A"]);
    let parent_bundle = f._temp.path().join("parent.bundle");
    git(
        &parent,
        &["bundle", "create", parent_bundle.to_str().unwrap(), "main"],
    );
    let parent_only = f._temp.path().join("parent-only.git");
    git(
        f._temp.path(),
        &[
            "clone",
            "--bare",
            parent_bundle.to_str().unwrap(),
            parent_only.to_str().unwrap(),
        ],
    );
    assert!(
        !Command::new(crate::test_git::executable())
            .args([
                "-C",
                parent_only.to_str().unwrap(),
                "cat-file",
                "-e",
                &f.first
            ])
            .output()
            .unwrap()
            .status
            .success(),
        "parent bundle must not contain child A"
    );
    let req = retain(&f, json!({"ref":"refs/heads/main"}));
    let retained = run(&f.source, req.clone());
    for fixture in [
        include_str!("../../../../protocol/v1/examples/repo-retain_commit.response.json"),
        include_str!("../../../../protocol/v1/examples/repo-retain_commit.replay.json"),
    ] {
        let mut expected: aq_git_protocol::Response = serde_json::from_str(fixture).unwrap();
        let expected_result = expected.result.as_mut().unwrap();
        expected_result["repository_id"] = json!(f.repo);
        expected_result["repository_identity"] = json!("same-repository");
        expected_result["commit"] = oid(&f.first);
        expected_result["retention_handle"] = json!(req.operation_id);
        assert_eq!(&run(&f.source, req.clone()), expected_result);
    }
    assert_eq!(retained["commit"], oid(&f.first));
    assert_ne!(retained["commit"], oid(&f.second));
    assert_eq!(run(&f.source, req), retained);
    let exported = export_commit(&f, &retained);
    let (incoming, _) = f.stage(&exported);
    fs::remove_dir_all(remote).unwrap();
    fs::remove_dir_all(f.source.repositories.pool_path(&f.repo)).unwrap();
    let import = f.import(&incoming);
    let restored = run(&f.receiver, import.clone());
    assert_eq!(restored["source"], oid(&f.first));
    assert_eq!(run(&f.receiver, import), restored);
    let checkout = run(
        &f.receiver,
        request(&f.repo, "workspace.create", json!({"base":oid(&f.first)})),
    );
    assert_eq!(checkout["base"], f.first);
    let path = Path::new(checkout["path"].as_str().unwrap());
    assert_eq!(git(path, &["rev-parse", "HEAD"]), f.first);
    assert_eq!(fs::read(path.join("file")).unwrap(), b"one\n");
    let bytes = f
        .receiver
        .repositories
        .git(&f.repo, vec!["show".into(), format!("{}:file", f.first)])
        .unwrap();
    assert_eq!(bytes, b"one\n");
}

#[test]
fn historical_child_consumers_release_independently_and_concurrent_exports_stay_at_a() {
    let f = Fixture::new();
    let first = run(
        &f.source,
        retain(&f, json!({"retention_handle":f.source_handle})),
    );
    // Main's B handle covers A; a subsequent consumer can reuse A's objects offline.
    fs::remove_dir_all(f._temp.path().join("remote")).unwrap();
    let second = run(
        &f.source,
        retain(&f, json!({"retention_handle":first["retention_handle"]})),
    );
    assert_ne!(first["retention_handle"], second["retention_handle"]);
    let exports = std::thread::scope(|scope| {
        let a = scope.spawn(|| export_commit(&f, &first));
        let b = scope.spawn(|| export_commit(&f, &second));
        [a.join().unwrap(), b.join().unwrap()]
    });
    let release_first = release(&f, &first);
    let released = run(&f.source, release_first.clone());
    assert_eq!(run(&f.source, release_first), released);
    assert_eq!(
        f.source
            .root
            .retention(second["retention_handle"].as_str().unwrap())
            .unwrap()
            .unwrap()
            .state,
        RetentionState::Active
    );
    export_commit(&f, &second);
    run(&f.source, release(&f, &second));
    for exported in exports {
        assert_eq!(exported["manifest"]["source"], oid(&f.first));
        let (incoming, _) = f.stage(&exported);
        assert_eq!(
            run(&f.receiver, f.import(&incoming))["source"],
            oid(&f.first)
        );
    }
}

#[test]
fn historical_child_rejects_wrong_identity_generation_source_and_unavailable_commit() {
    let f = Fixture::new();
    let base = retain(&f, json!({"retention_handle":f.source_handle}));
    let check = |mut req: Request, code: &str| {
        req.operation_id = Some(uuid::Uuid::new_v4().to_string());
        let answer = f.source.execute(req);
        assert_eq!(answer.error.unwrap().code, code);
    };
    let mut wrong = base.clone();
    wrong.params["repository_identity"] = json!("parent-project");
    check(wrong, "binding_conflict");
    let mut stale = base.clone();
    stale.expected_binding_generation = Some(2);
    check(stale, "binding_conflict");
    let mut absent = base.clone();
    absent.params["commit"] = oid(&"0".repeat(40));
    check(absent, "object_unavailable");
    check(
        retain(&f, json!({"ref":"refs/heads/private"})),
        "invalid_request",
    );
    check(
        retain(
            &f,
            json!({"ref":"refs/heads/main","retention_handle":f.source_handle}),
        ),
        "invalid_request",
    );
    check(
        retain(
            &f,
            json!({"retention_handle":uuid::Uuid::new_v4().to_string()}),
        ),
        "retention_not_found",
    );
    let temporary = run(&f.source, base.clone());
    run(&f.source, release(&f, &temporary));
    check(
        retain(
            &f,
            json!({"retention_handle":temporary["retention_handle"]}),
        ),
        "retention_released",
    );
    let other = uuid::Uuid::new_v4().to_string();
    run(
        &f.source,
        request(
            &other,
            "repo.register",
            json!({"identity":"other-child","mode":"worker"}),
        ),
    );
    let mut wrong_repo = base.clone();
    wrong_repo.repository_id = Some(other);
    wrong_repo.params["repository_identity"] = json!("other-child");
    check(wrong_repo, "retention_conflict");
    fs::remove_dir_all(f._temp.path().join("remote")).unwrap();
    check(
        retain(&f, json!({"ref":"refs/heads/main"})),
        "remote_unavailable",
    );
}

#[test]
fn historical_child_rejects_nested_pins() {
    let mut f = Fixture::new();
    let remote = f._temp.path().join("remote");
    git(
        &remote,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},nested", f.first),
        ],
    );
    git(&remote, &["commit", "-m", "nested child"]);
    f.first = git(&remote, &["rev-parse", "HEAD"]);
    let response = f
        .source
        .execute(retain(&f, json!({"ref":"refs/heads/main"})));
    assert_eq!(response.error.unwrap().code, "unsupported_feature");
}

#[test]
fn historical_child_refuses_uncovered_local_b_and_incomplete_a_closure() {
    let f = Fixture::new();
    let a = run(
        &f.source,
        retain(&f, json!({"retention_handle":f.source_handle})),
    );
    let mut uncovered = retain(&f, json!({"retention_handle":a["retention_handle"]}));
    uncovered.params["commit"] = oid(&f.second);
    let response = f.source.execute(uncovered);
    let expected: aq_git_protocol::Response = serde_json::from_str(include_str!(
        "../../../../protocol/v1/examples/errors/historical_child_unavailable.json"
    ))
    .unwrap();
    assert_eq!(
        serde_json::to_value(response.error).unwrap(),
        serde_json::to_value(expected.error).unwrap()
    );
    let blob = git(
        &f.source.repositories.pool_path(&f.repo),
        &["rev-parse", &format!("{}:file", f.first)],
    );
    let loose = f
        .source
        .repositories
        .pool_path(&f.repo)
        .join("objects")
        .join(&blob[..2])
        .join(&blob[2..]);
    fs::remove_file(loose).unwrap();
    let incomplete = f.source.execute(retain(
        &f,
        json!({"retention_handle":a["retention_handle"]}),
    ));
    assert_eq!(incomplete.error.unwrap().code, "object_unavailable");
    let tree = git(
        &f.source.repositories.pool_path(&f.repo),
        &["rev-parse", &format!("{}^{{tree}}", f.first)],
    );
    fs::remove_file(
        f.source
            .repositories
            .pool_path(&f.repo)
            .join("objects")
            .join(&tree[..2])
            .join(&tree[2..]),
    )
    .unwrap();
    let missing_tree = f.source.execute(retain(
        &f,
        json!({"retention_handle":a["retention_handle"]}),
    ));
    assert_eq!(missing_tree.error.unwrap().code, "object_unavailable");
}

#[test]
fn historical_child_recovers_installed_pin_without_upstream_or_original_source() {
    let f = Fixture::new();
    let req = retain(&f, json!({"retention_handle":f.source_handle}));
    f.source
        .root
        .inject_write_failure_after(1, aq_git_core::state::WriteFault::AfterRename);
    let failed = f.source.execute(req.clone());
    assert!(!failed.ok);
    assert_eq!(failed.operation_state.as_deref(), Some("pending"));
    assert!(
        f.source
            .root
            .retention(req.operation_id.as_deref().unwrap())
            .unwrap()
            .is_some()
    );
    run(
        &f.source,
        release(&f, &json!({"retention_handle":f.source_handle})),
    );
    fs::remove_dir_all(f._temp.path().join("remote")).unwrap();
    let recovered = run(&f.source, req.clone());
    assert_eq!(recovered["commit"], oid(&f.first));
    assert_eq!(run(&f.source, req), recovered);
    export_commit(&f, &recovered);
}
