#[path = "support/service.rs"]
mod service_fixture;
#[path = "../../test-support/mod.rs"]
mod test_git;
use aq_git_core::{
    RepositoryService,
    state::{RetentionRecord, RetentionRef, RetentionState},
};
use aq_git_protocol::{Request, Response};
use serde_json::{Value, json};
use std::{collections::BTreeSet, path::Path, process::Command};
fn git_output(path: &Path, args: &[&str]) -> std::process::Output {
    Command::new(crate::test_git::executable())
        .current_dir(path)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "f@example.test")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "f@example.test")
        .env("GIT_AUTHOR_DATE", "@1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "@1700000000 +0000")
        .output()
        .unwrap()
}
fn git(path: &Path, args: &[&str]) -> String {
    let o = git_output(path, args);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MergeKind {
    Rename,
    Binary,
    Symlink,
    Executable,
    DirectoryFile,
    RenameEdit,
}

impl MergeKind {
    fn name(self) -> &'static str {
        match self {
            Self::Rename => "rename",
            Self::Binary => "binary",
            Self::Symlink => "symlink",
            Self::Executable => "executable",
            Self::DirectoryFile => "directory-file",
            Self::RenameEdit => "rename-edit",
        }
    }
}

fn prepare_merge_side(remote: &Path, kind: MergeKind, side: &str) {
    use std::os::unix::fs::{PermissionsExt, symlink};
    match kind {
        MergeKind::Rename => {
            git(remote, &["mv", "original", &format!("renamed-{side}")]);
        }
        MergeKind::Binary => {
            std::fs::write(remote.join("binary"), format!("{side}\0bytes\n")).unwrap()
        }
        MergeKind::Symlink => {
            std::fs::remove_file(remote.join("link")).unwrap();
            symlink(format!("{side}-target"), remote.join("link")).unwrap();
        }
        MergeKind::Executable if side == "left" => std::fs::set_permissions(
            remote.join("script"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap(),
        MergeKind::Executable => {
            std::fs::write(remote.join("script"), "#!/bin/sh\necho changed\n").unwrap()
        }
        MergeKind::DirectoryFile if side == "left" => {
            std::fs::write(remote.join("collision"), "file\n").unwrap()
        }
        MergeKind::DirectoryFile => {
            std::fs::create_dir(remote.join("collision")).unwrap();
            std::fs::write(remote.join("collision/child"), "directory child\n").unwrap();
        }
        MergeKind::RenameEdit if side == "left" => {
            git(remote, &["mv", "original", "renamed"]);
        }
        MergeKind::RenameEdit => {
            std::fs::write(remote.join("original"), "one\ntwo\nthree\nfour\nchanged\n").unwrap()
        }
    }
}

#[test]
fn candidate_merge_profile_matches_git_for_renames_binary_modes_and_directory_conflicts() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let remote = temp.path().join("remote");
    std::fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-b", "main"]);
    std::fs::write(remote.join("original"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
    std::fs::write(remote.join("binary"), b"base\0bytes\n").unwrap();
    std::fs::write(remote.join("script"), "#!/bin/sh\necho base\n").unwrap();
    symlink("base-target", remote.join("link")).unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "base"]);
    let base = git(&remote, &["rev-parse", "HEAD"]);
    let (cases, refs) = merge_cases(&remote, &base);
    let service = crate::service_fixture::open(temp.path().join("state")).unwrap();
    let repo = uuid::Uuid::new_v4().to_string();
    success(service.execute(request(&repo, "repo.register", json!({"identity":"merge-profile", "mode":"central", "remote_url":remote, "allow_file_transport":true, "allowed_refs":refs}))));
    success(service.execute(request(&repo, "repo.sync", json!({}))));
    for (kind, tips) in cases {
        let baseline = merge_baseline(&remote, &tips);
        let clean = matches!(kind, MergeKind::Executable | MergeKind::RenameEdit);
        assert_eq!(
            baseline.status.code(),
            Some(if clean { 0 } else { 1 }),
            "{kind:?}: {:?}",
            baseline.stderr
        );
        let lh = retain(&service, &repo, &tips[0]);
        let rh = retain(&service, &repo, &tips[1]);
        let request = request(
            &repo,
            "candidate.create",
            json!({"base":oid(&base), "sources":[{"oid":oid(&tips[0]), "retention_handle":lh}, {"oid":oid(&tips[1]), "retention_handle":rh}], "commit":{"name":"Candidate", "email":"fixture@example.test", "message":kind.name()}}),
        );
        let result = success(service.execute(request.clone()));
        let mut fields = baseline.stdout.split(|b| *b == 0);
        let tree = std::str::from_utf8(fields.next().unwrap()).unwrap();
        if clean {
            assert_clean_merge(&service.repositories.pool_path(&repo), kind, &result, tree);
        } else {
            assert_merge_conflicts(kind, &result, &tips[0], fields);
        }
        assert_eq!(result, success(service.execute(request)), "{kind:?} replay");
    }
}
fn merge_cases(remote: &Path, base: &str) -> (Vec<(MergeKind, Vec<String>)>, Vec<String>) {
    let mut cases = Vec::new();
    let mut refs = vec!["refs/heads/main".to_owned()];
    for kind in [
        MergeKind::Rename,
        MergeKind::Binary,
        MergeKind::Symlink,
        MergeKind::Executable,
        MergeKind::DirectoryFile,
        MergeKind::RenameEdit,
    ] {
        let mut tips = Vec::new();
        for side in ["left", "right"] {
            let branch = format!("{}-{side}", kind.name());
            git(remote, &["checkout", "-b", &branch, base]);
            prepare_merge_side(remote, kind, side);
            git(remote, &["add", "."]);
            git(remote, &["commit", "-m", &branch]);
            tips.push(git(remote, &["rev-parse", "HEAD"]));
            refs.push(format!("refs/heads/{branch}"));
        }
        cases.push((kind, tips));
    }
    (cases, refs)
}
fn merge_baseline(remote: &Path, tips: &[String]) -> std::process::Output {
    git_output(
        remote,
        &[
            "-c",
            "merge.renormalize=false",
            "-c",
            "merge.renames=true",
            "-c",
            "merge.directoryRenames=conflict",
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
            &tips[0],
            &tips[1],
        ],
    )
}

fn assert_clean_merge(pool: &Path, kind: MergeKind, result: &Value, tree: &str) {
    assert_eq!(result["state"], "ready", "{kind:?}");
    let candidate = result["candidate"]["hex"].as_str().unwrap();
    assert_eq!(
        git(pool, &["rev-parse", &format!("{candidate}^{{tree}}")]),
        tree,
        "{kind:?}"
    );
    if kind == MergeKind::Executable {
        assert!(git(pool, &["ls-tree", candidate, "script"]).starts_with("100755 "));
        assert_eq!(
            git(pool, &["show", &format!("{candidate}:script")]),
            "#!/bin/sh\necho changed"
        );
    } else {
        assert_eq!(
            git(pool, &["show", &format!("{candidate}:renamed")]),
            "one\ntwo\nthree\nfour\nchanged"
        );
    }
}

fn assert_merge_conflicts<'a>(
    kind: MergeKind,
    result: &Value,
    tip: &str,
    paths: impl Iterator<Item = &'a [u8]>,
) {
    assert_eq!(result["state"], "conflicted", "{kind:?}");
    assert_eq!(result["clean_prefix"]["hex"], tip);
    assert_eq!(result["conflict_step"], 1);
    assert_eq!(result["conflict_paths_truncated"], false);
    let expected: BTreeSet<_> = paths
        .filter(|path| !path.is_empty())
        .map(hex::encode)
        .collect();
    let actual: BTreeSet<_> = result["conflicting_paths"]
        .as_array()
        .unwrap()
        .iter()
        .map(|path| {
            assert_eq!(path["encoding"], "hex");
            path["value"].as_str().unwrap().to_owned()
        })
        .collect();
    assert!(!expected.is_empty(), "{kind:?}");
    assert_eq!(actual, expected, "{kind:?}");
}

fn request(repo: &str, operation: &str, params: Value) -> Request {
    Request {
        protocol_version: 1,
        request_id: "test".into(),
        operation: operation.into(),
        repository_id: Some(repo.into()),
        operation_id: Some(uuid::Uuid::new_v4().to_string()),
        expected_binding_generation: Some(if operation == "repo.register" { 0 } else { 1 }),
        params,
        deadline_ms: None,
    }
}
fn success(response: Response) -> Value {
    assert!(response.ok, "{:?}", response.error);
    response.result.unwrap()
}
fn oid(id: &str) -> Value {
    json!({"algorithm":"sha1","hex":id})
}
fn retain(service: &RepositoryService, repo: &str, id: &str) -> String {
    let handle = uuid::Uuid::new_v4().to_string();
    let name = format!("refs/aq-git/fixture/{handle}");
    git(
        &service.repositories.pool_path(repo),
        &["update-ref", &name, id],
    );
    service
        .root
        .create_retention(&RetentionRecord {
            version: 1,
            id: handle.clone(),
            repository_id: repo.into(),
            binding_generation: 1,
            generation: 1,
            resource: "fixture".into(),
            refs: vec![RetentionRef {
                name,
                oid: id.into(),
            }],
            state: RetentionState::Active,
            dependencies: BTreeSet::new(),
            release_operation: None,
            release_reason: None,
        })
        .unwrap();
    handle
}
fn conflicting_history(directory: &Path) -> (std::path::PathBuf, String, [String; 4]) {
    let remote = directory.join("remote");
    std::fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-b", "main"]);
    std::fs::write(remote.join("a"), "base\n").unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "base"]);
    let base = git(&remote, &["rev-parse", "HEAD"]);
    git(&remote, &["checkout", "-b", "left"]);
    std::fs::write(remote.join("left"), "left\n").unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "left"]);
    let left = git(&remote, &["rev-parse", "HEAD"]);
    git(&remote, &["checkout", "-b", "right", &base]);
    std::fs::write(remote.join("right"), "right\n").unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "right"]);
    let right = git(&remote, &["rev-parse", "HEAD"]);
    git(&remote, &["checkout", "-b", "conflict-left", &base]);
    std::fs::write(remote.join("a"), "left edit\n").unwrap();
    git(&remote, &["commit", "-am", "left edit"]);
    let cleft = git(&remote, &["rev-parse", "HEAD"]);
    git(&remote, &["checkout", "-b", "conflict-right", &base]);
    std::fs::write(remote.join("a"), "right edit\n").unwrap();
    git(&remote, &["commit", "-am", "right edit"]);
    let cright = git(&remote, &["rev-parse", "HEAD"]);
    (remote, base, [left, right, cleft, cright])
}

#[test]
fn frozen_merge_conflict_replay_and_independent_retention() {
    let temp = tempfile::tempdir().unwrap();
    let (remote, base, [left, right, cleft, cright]) = conflicting_history(temp.path());
    let mut service = crate::service_fixture::open(temp.path().join("state")).unwrap();
    let repo = uuid::Uuid::new_v4().to_string();
    success(service.execute(request(&repo,"repo.register",json!({"identity":"fixture","mode":"central","remote_url":remote,"allow_file_transport":true,"allowed_refs":["refs/heads/main","refs/heads/left","refs/heads/right","refs/heads/conflict-left","refs/heads/conflict-right"]}))));
    success(service.execute(request(&repo, "repo.sync", json!({}))));
    let lh = retain(&service, &repo, &left);
    let rh = retain(&service, &repo, &right);
    let make = |(a, ah): (&str, &str), (b, bh): (&str, &str)| json!({"base":oid(&base),"sources":[{"oid":oid(a),"retention_handle":ah},{"oid":oid(b),"retention_handle":bh}],"commit":{"name":"Candidate","email":"candidate@example.test","message":"ordered merge"}});
    let req = request(&repo, "candidate.create", make((&left, &lh), (&right, &rh)));
    let result = success(service.execute(req.clone()));
    assert_eq!(result["state"], "ready");
    let candidate = result["candidate"]["hex"].as_str().unwrap();
    let parents = git(
        &service.repositories.pool_path(&repo),
        &["show", "-s", "--format=%P", candidate],
    );
    assert_eq!(parents, format!("{left} {right}"));
    assert_detached_dependencies(&service, &[&lh, &rh]);
    git(&remote, &["update-ref", "refs/heads/left", &base]);
    assert_eq!(result, success(service.execute(req.clone())));
    let mut changed = req;
    changed.params["sources"].as_array_mut().unwrap().reverse();
    assert_eq!(
        service.execute(changed).error.unwrap().code,
        "idempotency_conflict"
    );
    let clh = retain(&service, &repo, &cleft);
    let crh = retain(&service, &repo, &cright);
    let conflict = success(service.execute(request(
        &repo,
        "candidate.create",
        make((&cleft, &clh), (&cright, &crh)),
    )));
    assert_eq!(conflict["state"], "conflicted");
    assert!(conflict["candidate"].is_null());
    assert_eq!(conflict["conflict_step"], 1);
    assert_eq!(
        conflict["conflicting_paths"],
        json!([{"encoding":"hex","value":"61"}])
    );
    assert_eq!(conflict["clean_prefix"]["hex"], cleft);
    assert_repaired_candidate(
        &service,
        &repo,
        [&base, &cleft, &cright],
        &conflict["candidate_id"],
    );
    let timed = request(&repo, "candidate.create", make((&left, &lh), (&right, &rh)));
    assert_cancelled_candidate(&mut service, temp.path(), timed, &lh);
}

fn assert_detached_dependencies(service: &RepositoryService, handles: &[&str]) {
    for handle in handles {
        let retained = service.root.retention(handle).unwrap().unwrap();
        assert!(retained.dependencies.is_empty());
    }
}

fn assert_repaired_candidate(
    service: &RepositoryService,
    repo: &str,
    commits: [&str; 3],
    supersedes: &Value,
) {
    let [base, cleft, cright] = commits;
    // Repair uses an actual merge with both frozen parents, then a retained
    // checkpoint and a separately identified superseding candidate.
    let workspace = success(service.execute(request(
        repo,
        "workspace.create",
        json!({"base":oid(cleft)}),
    )));
    let path = Path::new(workspace["path"].as_str().unwrap());
    let merge = Command::new(crate::test_git::executable())
        .current_dir(path)
        .args([
            "-c",
            "user.name=Repair",
            "-c",
            "user.email=repair@example.test",
            "merge",
            "--no-commit",
            "--no-ff",
            cright,
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert_eq!(merge.status.code(), Some(1));
    std::fs::write(path.join("a"), "resolved both source edits\n").unwrap();
    git(path, &["add", "a"]);
    git(path, &["commit", "-m", "repair frozen conflicting source"]);
    let repaired = git(path, &["rev-parse", "HEAD"]);
    assert_eq!(
        git(path, &["show", "-s", "--format=%P", "HEAD"]),
        format!("{cleft} {cright}")
    );
    let checkpoint=success(service.execute(request(repo,"workspace.checkpoint",json!({"workspace_id":workspace["workspace_id"],"expected_generation":1,"expected_head":oid(&repaired),"quiescent":true,"mode":"head"}))));
    let replacement=success(service.execute(request(repo,"candidate.create",json!({"base":oid(base),"sources":[{"oid":oid(&repaired),"retention_handle":checkpoint["retention_handle"]}],"commit":{"name":"Coordinator","email":"coordinator@example.test","message":"repaired candidate"},"supersedes":supersedes}))));
    assert_eq!(replacement["state"], "ready");
    assert_eq!(replacement["candidate"]["hex"], repaired);
    assert_eq!(&replacement["supersedes"], supersedes);
}
fn assert_cancelled_candidate(
    service: &mut RepositoryService,
    directory: &Path,
    mut timed: Request,
    handle: &str,
) {
    let repo = timed.repository_id.clone().unwrap();
    let repo = repo.as_str();
    // A timed-out local construction still exposes its independent durable
    // input/prefix handle. Explicit release cancels this creation permanently.
    use std::os::unix::fs::PermissionsExt;
    let wrapper = directory.join("paused-merge-git");
    std::fs::write(&wrapper,crate::test_git::script("#!/bin/sh\nfor arg in \"$@\"; do if [ \"$arg\" = merge-tree ]; then touch \"$0.merging\"; exec /bin/sleep 120; fi; done\nexec @GIT@ \"$@\"\n")).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    service.repositories.runner = aq_git_core::git::GitRunner::new(wrapper.clone());
    // Allow the real Git preparation and retention journal writes to finish on busy hosts.
    // The wrapper still blocks the targeted merge for two minutes.
    timed.deadline_ms = Some(10_000);
    let cid = timed.operation_id.clone().unwrap();
    let failure = service.execute(timed.clone());
    assert_eq!(failure.error.unwrap().code, "deadline_exceeded");
    assert!(
        wrapper.with_extension("merging").exists(),
        "deadline expired before merge-tree ran"
    );
    let inspected =
        success(service.execute(request(repo, "retention.inspect", json!({"handle_id":cid}))));
    assert_eq!(inspected["state"], "active");
    assert!(!inspected["refs"].as_array().unwrap().is_empty());
    assert_detached_dependencies(service, &[handle]);
    let released=success(service.execute(request(repo,"retention.release",json!({"handle_id":cid,"expected_generation":inspected["generation"],"refs":inspected["refs"],"reason":"cancel timed-out local candidate"}))));
    assert_eq!(released["state"], "released");
    assert_eq!(
        service.root.operation(&cid).unwrap().unwrap().status,
        aq_git_core::state::OperationStatus::Failed
    );
    let before = service.repositories.runner.metrics().spawns;
    let replay = service.execute(timed);
    assert_eq!(replay.error.unwrap().code, "retention_released");
    assert_eq!(before, service.repositories.runner.metrics().spawns);
    assert_eq!(
        service.root.operation(&cid).unwrap().unwrap().status,
        aq_git_core::state::OperationStatus::Failed
    );
}

#[test]
fn advertised_handlers_refuse_unknown_parameters_before_side_effects() {
    let temp = tempfile::tempdir().unwrap();
    let remote = temp.path().join("remote");
    std::fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "--bare"]);
    let service = crate::service_fixture::open(temp.path().join("state")).unwrap();
    let repo = uuid::Uuid::new_v4().to_string();
    success(service.execute(request(&repo,"repo.register",json!({"identity":"fixture","mode":"central","remote_url":remote,"allow_file_transport":true}))));
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../protocol/v1/examples");
    for entry in std::fs::read_dir(examples).unwrap() {
        let path = entry.unwrap().path();
        if !path.to_string_lossy().ends_with(".request.json") {
            continue;
        }
        let mut r: Request = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        if r.operation == "recovery.clear-fence" {
            continue;
        }
        if r.repository_id.is_some() {
            r.repository_id = Some(repo.clone());
        }
        if r.operation_id.is_some() {
            r.operation_id = Some(uuid::Uuid::new_v4().to_string());
        }
        r.params["unexpected_parameter"] = json!(true);
        let operation = r.operation.clone();
        let before = service.repositories.runner.metrics().spawns;
        let response = service.execute(r);
        assert!(
            !response.ok,
            "{operation} silently accepted an unknown parameter"
        );
        assert_eq!(
            response.error.unwrap().code,
            "invalid_request",
            "{operation}"
        );
        assert_eq!(
            before,
            service.repositories.runner.metrics().spawns,
            "{operation} invoked Git before rejecting unknown parameters"
        );
    }
}

#[test]
fn candidate_merge_recomputes_lfs_inventory_and_rejects_broken_merged_pointer() {
    let temp = tempfile::tempdir().unwrap();
    let remote = temp.path().join("remote");
    std::fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-b", "main"]);
    use sha2::{Digest, Sha256};
    let assets = [vec![1; 100], vec![2; 200], vec![3; 300]];
    let digests = assets
        .each_ref()
        .map(|bytes| hex::encode(Sha256::digest(bytes)));
    let ptr = |index: usize| {
        format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
            digests[index],
            assets[index].len()
        )
    };
    std::fs::create_dir_all(remote.join("design")).unwrap();
    std::fs::write(
        remote.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    std::fs::write(remote.join("design/a.bin"), ptr(0)).unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "base lfs"]);
    let base = git(&remote, &["rev-parse", "HEAD"]);

    // Left updates .gitattributes to override ordinary.bin and adds b.bin.
    git(&remote, &["checkout", "-b", "left", &base]);
    std::fs::write(
        remote.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\nordinary.bin !filter !diff !merge text\n",
    )
    .unwrap();
    std::fs::write(remote.join("design/ordinary.bin"), "plain text\n").unwrap();
    std::fs::write(remote.join("design/b.bin"), ptr(1)).unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "left"]);
    let left = git(&remote, &["rev-parse", "HEAD"]);

    // Right adds c.bin and a branch adding a .dat rule without pointers.
    git(&remote, &["checkout", "-b", "right", &base]);
    std::fs::write(remote.join("design/c.bin"), ptr(2)).unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "right"]);
    let right = git(&remote, &["rev-parse", "HEAD"]);

    // Branch adding *.dat filter=lfs without changing bad-base, paired with raw bad.dat.
    git(&remote, &["checkout", "-b", "rule-only", &base]);
    std::fs::write(
        remote.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n*.dat filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "add dat rule"]);
    let rule_only = git(&remote, &["rev-parse", "HEAD"]);

    git(&remote, &["checkout", "-b", "raw-dat", &base]);
    std::fs::write(remote.join("design/bad.dat"), "raw non-pointer bytes\n").unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "raw dat"]);
    let raw_dat = git(&remote, &["rev-parse", "HEAD"]);

    let service = crate::service_fixture::open(temp.path().join("state")).unwrap();
    let repo = uuid::Uuid::new_v4().to_string();
    success(service.execute(request(
        &repo,
        "repo.register",
        json!({
            "identity": "lfs-candidate",
            "mode": "central",
            "remote_url": remote,
            "allow_file_transport": true,
            "feature_profile": "lfs_v1",
            "allowed_refs": [
                "refs/heads/main",
                "refs/heads/left",
                "refs/heads/right",
                "refs/heads/rule-only",
                "refs/heads/raw-dat"
            ]
        }),
    )));
    success(service.execute(request(&repo, "repo.sync", json!({}))));

    let lh = retain(&service, &repo, &left);
    let rh = retain(&service, &repo, &right);
    let candidate_request = request(
        &repo,
        "candidate.create",
        json!({
            "base": oid(&base),
            "sources": [{"oid": oid(&left), "retention_handle": lh}, {"oid": oid(&right), "retention_handle": rh}],
            "commit": {"name": "Candidate", "email": "c@example.test", "message": "merge lfs"}
        }),
    );
    let missing = service.execute(candidate_request.clone());
    assert_eq!(missing.error.unwrap().code, "lfs_object_unavailable");
    let objects = service.repositories.pool_path(&repo).join("lfs/objects");
    for (digest, bytes) in digests.iter().zip(&assets) {
        let directory = objects.join(&digest[..2]).join(&digest[2..4]);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join(digest), bytes).unwrap();
    }
    let candidate = success(service.execute(candidate_request));
    assert_eq!(candidate["state"], "ready");
    let merged_oid = candidate["candidate"].clone();
    let inv = success(service.execute(request(
        &repo,
        aq_git_protocol::LFS_INVENTORY,
        json!({"commit": merged_oid}),
    )));
    assert_eq!(
        inv["totals"],
        json!({"entries": 3, "unique_objects": 3, "unique_bytes": 600})
    );

    let r1 = retain(&service, &repo, &rule_only);
    let r2 = retain(&service, &repo, &raw_dat);
    let broken = service.execute(request(
        &repo,
        "candidate.create",
        json!({
            "base": oid(&base),
            "sources": [{"oid": oid(&rule_only), "retention_handle": r1}, {"oid": oid(&raw_dat), "retention_handle": r2}],
            "commit": {"name": "Candidate", "email": "c@example.test", "message": "broken merge lfs"}
        }),
    ));
    assert_eq!(broken.error.unwrap().code, "lfs_pointer_invalid");
}
