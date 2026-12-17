//! Committed direct submodule pins on every incoming ref and final candidate.
//! Parent P records `deps/shared` as a gitlink to child A. Child main has
//! advanced to B with different bytes; C is a protected delivery retained from
//! the child repository by `repo.retain_commit`.
use super::*;
use aq_git_core::state::WriteFault;
use std::path::PathBuf;

const PATH: &str = "deps/shared";

fn example(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../protocol/v1/examples")
        .join(name);
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}
fn pin_at(repository: &Path, commit: &str) -> String {
    git(repository, &["rev-parse", &format!("{commit}:{PATH}")])
}
fn error(response: Response) -> aq_git_protocol::ProtocolError {
    assert!(!response.ok, "{:?}", response.result);
    response.error.unwrap()
}

struct Links {
    temp: tempfile::TempDir,
    service: RepositoryService,
    parent: String,
    child: String,
    remote: PathBuf,
    work: PathBuf,
    p0: String,
    modules: String,
    a: String,
    b: String,
    c: String,
    receipt: String,
}
impl Links {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let child_work = temp.path().join("child-work");
        std::fs::create_dir(&child_work).unwrap();
        git(&child_work, &["init", "-b", "main"]);
        std::fs::write(child_work.join("file"), "A bytes\n").unwrap();
        git(&child_work, &["add", "file"]);
        git(&child_work, &["commit", "-m", "A"]);
        let a = git(&child_work, &["rev-parse", "HEAD"]);
        git(&child_work, &["checkout", "-b", "aq/delivery"]);
        std::fs::write(child_work.join("file"), "C bytes\n").unwrap();
        git(&child_work, &["commit", "-am", "C"]);
        let c = git(&child_work, &["rev-parse", "HEAD"]);
        git(&child_work, &["checkout", "main"]);
        std::fs::write(child_work.join("file"), "B bytes\n").unwrap();
        git(&child_work, &["commit", "-am", "B"]);
        let b = git(&child_work, &["rev-parse", "HEAD"]);
        let child_remote = temp.path().join("child.git");
        std::fs::create_dir(&child_remote).unwrap();
        git(&child_remote, &["init", "--bare"]);
        git(
            &child_work,
            &[
                "push",
                child_remote.to_str().unwrap(),
                "main",
                "aq/delivery",
            ],
        );

        let work = temp.path().join("parent-work");
        std::fs::create_dir_all(work.join(PATH)).unwrap();
        git(&work, &["init", "-b", "main"]);
        std::fs::write(work.join("a"), "base\n").unwrap();
        std::fs::write(
            work.join(".gitmodules"),
            "[submodule \"shared\"]\n\tpath = deps/shared\n\turl = ../child.git\n",
        )
        .unwrap();
        git(&work, &["add", "a", ".gitmodules"]);
        git(
            &work,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{a},{PATH}"),
            ],
        );
        git(&work, &["commit", "-m", "P pins A"]);
        let p0 = git(&work, &["rev-parse", "HEAD"]);
        let modules = git(&work, &["rev-parse", &format!("{p0}:.gitmodules")]);
        let remote = temp.path().join("parent.git");
        std::fs::create_dir(&remote).unwrap();
        git(&remote, &["init", "--bare"]);
        git(&work, &["push", remote.to_str().unwrap(), "main"]);

        let service = crate::service_fixture::open(temp.path().join("state")).unwrap();
        let parent = uuid::Uuid::new_v4().to_string();
        success(service.execute(request(&parent, "repo.register", json!({"identity":"parent","mode":"central","remote_url":remote,"allow_file_transport":true,"allowed_refs":["refs/heads/main"],"allowed_targets":["refs/heads/main"],"allowed_target_prefixes":["refs/heads/aq/"]}))));
        success(service.execute(request(&parent, "repo.sync", json!({}))));
        let child = uuid::Uuid::new_v4().to_string();
        success(service.execute(request(&child, "repo.register", json!({"identity":"child","mode":"central","remote_url":child_remote,"allow_file_transport":true,"allowed_refs":["refs/heads/main","refs/heads/aq/delivery"]}))));
        let retain = request(
            &child,
            aq_git_protocol::REPO_RETAIN_COMMIT,
            json!({"repository_identity":"child","commit":oid(&c),"ref":"refs/heads/aq/delivery"}),
        );
        let receipt = retain.operation_id.clone().unwrap();
        success(service.execute(retain));
        Self {
            temp,
            service,
            parent,
            child,
            remote,
            work,
            p0,
            modules,
            a,
            b,
            c,
            receipt,
        }
    }
    fn pool(&self) -> PathBuf {
        self.service.repositories.pool_path(&self.parent)
    }
    /// A branch of the parent work tree starting at `from`.
    fn branch(&self, name: &str, from: &str) {
        git(&self.work, &["checkout", "-q", "-B", name, from]);
        std::fs::create_dir_all(self.work.join(PATH)).unwrap();
    }
    fn commit(&self, message: &str) -> String {
        git(
            &self.work,
            &["commit", "-q", "--allow-empty", "-m", message],
        );
        git(&self.work, &["rev-parse", "HEAD"])
    }
    fn edit(&self, file: &str, content: &str) {
        std::fs::write(self.work.join(file), content).unwrap();
        git(&self.work, &["add", file]);
    }
    fn set_pin(&self, path: &str, commit: &str) {
        git(
            &self.work,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{commit},{path}"),
            ],
        );
    }
    /// Transfer a source commit into the parent pool and retain it like an import.
    fn source(&self, tip: &str) -> (String, String) {
        let handle = uuid::Uuid::new_v4().to_string();
        let name = format!("refs/aq-git/fixture/{handle}");
        git(&self.work, &["update-ref", &name, tip]);
        git(
            &self.pool(),
            &[
                "fetch",
                "-q",
                "--no-tags",
                self.work.to_str().unwrap(),
                &format!("+{name}:{name}"),
            ],
        );
        self.service
            .root
            .create_retention(&RetentionRecord {
                version: 1,
                id: handle.clone(),
                repository_id: self.parent.clone(),
                binding_generation: 1,
                generation: 1,
                resource: "fixture".into(),
                refs: vec![RetentionRef {
                    name,
                    oid: tip.into(),
                }],
                state: RetentionState::Active,
                dependencies: BTreeSet::new(),
                release_operation: None,
                release_reason: None,
            })
            .unwrap();
        (tip.into(), handle)
    }
    fn create(&self, base: &str, sources: &[(String, String)], pin: Option<Value>) -> Request {
        let sources = sources
            .iter()
            .map(|(o, h)| json!({"oid":oid(o),"retention_handle":h}))
            .collect::<Vec<_>>();
        let mut params = json!({"base":oid(base),"sources":sources,"commit":{"name":"Candidate","email":"candidate@example.test","message":"candidate"}});
        if let Some(pin) = pin {
            params["pin_update"] = pin;
        }
        request(&self.parent, "candidate.create", params)
    }
    /// The authorized A -> C request, built from the runnable wire fixture.
    fn pin_request(&self, base: &str, sources: &[(String, String)]) -> Request {
        let mut wire = example("candidate-create-pin-update.request.json");
        let mut created = self.create(base, sources, Some(self.pin_update()));
        wire["params"]["base"] = created.params["base"].clone();
        wire["params"]["sources"] = created.params["sources"].clone();
        wire["params"]["pin_update"] = created.params["pin_update"].clone();
        wire["repository_id"] = json!(self.parent);
        wire["operation_id"] = json!(created.operation_id.take().unwrap());
        aq_git_protocol::decode_request(&serde_json::to_vec(&wire).unwrap()).unwrap()
    }
    fn pin_update(&self) -> Value {
        let mut pin =
            example("candidate-create-pin-update.request.json")["params"]["pin_update"].clone();
        pin["parent_repository_id"] = json!(self.parent);
        pin["parent_commit"] = oid(&self.p0);
        pin["modules_blob_oid"] = oid(&self.modules);
        pin["path"] = json!(PATH);
        pin["old_oid"] = oid(&self.a);
        pin["child_repository_id"] = json!(self.child);
        pin["child_binding_generation"] = json!(1);
        pin["delivered_oid"] = oid(&self.c);
        pin["delivery_receipt_id"] = json!(self.receipt);
        pin
    }
    fn publish(&self, candidate: &Value, expected_old: &str) -> Request {
        request(
            &self.parent,
            "publish",
            json!({"candidate_id":candidate["candidate_id"],"target":"refs/heads/main","expected_old":oid(expected_old)}),
        )
    }
    fn remote_main(&self) -> String {
        git(&self.remote, &["rev-parse", "refs/heads/main"])
    }
}

#[test]
fn gitlinks_ordinary_parent_edits_keep_link_entries_on_every_path() {
    let f = Links::new();
    f.branch("task", &f.p0);
    f.edit("a", "ordinary\n");
    let task = f.commit("ordinary edit");
    let created = success(f.service.execute(f.create(&f.p0, &[f.source(&task)], None)));
    assert_eq!(created["state"], "ready");
    assert!(created["pin_update"].is_null());
    let candidate = created["candidate"]["hex"].as_str().unwrap().to_owned();
    assert_eq!(pin_at(&f.pool(), &candidate), f.a);
    assert_eq!(
        git(
            &f.pool(),
            &["rev-parse", &format!("{candidate}:.gitmodules")]
        ),
        f.modules
    );
    // The M1 parent read reports the same exact pin on the final candidate.
    let mut read = request(&f.parent, "submodules", json!({"commit":oid(&candidate)}));
    read.operation_id = None;
    let read = success(f.service.execute(read));
    assert_eq!(read["entries"][0]["oid"], oid(&f.a));
    assert_eq!(read["gitmodules_blob"], oid(&f.modules));
    // A checkout of a parent with gitlinks works; ordinary checkpoint edits pass.
    let workspace = success(f.service.execute(request(
        &f.parent,
        "workspace.create",
        json!({"base":oid(&f.p0)}),
    )));
    let path = PathBuf::from(workspace["path"].as_str().unwrap());
    std::fs::write(path.join("notes.txt"), "worker\n").unwrap();
    let checkpoint = success(f.service.execute(request(&f.parent, "workspace.checkpoint", json!({"workspace_id":workspace["workspace_id"],"expected_generation":workspace["generation"],"expected_head":oid(&f.p0),"quiescent":true,"mode":"all","commit":{"name":"Worker","email":"worker@example.test","message":"notes"}}))));
    let source = checkpoint["source"]["hex"].as_str().unwrap().to_owned();
    assert_eq!(pin_at(&f.pool(), &source), f.a);
    // A pin changed inside the workspace is refused; HEAD and the evidence stay.
    git(
        &path,
        &[
            "update-index",
            "--cacheinfo",
            &format!("160000,{},{PATH}", f.b),
        ],
    );
    git(&path, &["commit", "-q", "-m", "tamper"]);
    let tampered = git(&path, &["rev-parse", "HEAD"]);
    let refused = request(
        &f.parent,
        "workspace.checkpoint",
        json!({"workspace_id":workspace["workspace_id"],"expected_generation":checkpoint["workspace_generation"],"expected_head":oid(&tampered),"quiescent":true,"mode":"head"}),
    );
    let refused_id = refused.operation_id.clone().unwrap();
    let denied = error(f.service.execute(refused));
    assert_eq!(denied.code, "gitlink_protected");
    assert_eq!(denied.details["path"], PATH);
    assert_eq!(denied.details["reason"], "pin_moved");
    assert_eq!(denied.details["expected"], oid(&f.a));
    assert_eq!(denied.details["actual"], oid(&f.b));
    assert!(f.service.root.retention(&refused_id).unwrap().is_none());
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), tampered);
    // Final publication of the ordinary candidate keeps A.
    let published = success(f.service.execute(f.publish(&created, &f.p0)));
    assert_eq!(published["outcome"], "applied");
    assert_eq!(f.remote_main(), candidate);
    assert_eq!(pin_at(&f.remote, "refs/heads/main"), f.a);
}

#[test]
fn gitlinks_bundle_import_checks_history_before_installing_transfer() {
    use sha2::{Digest, Sha256};
    let f = Links::new();
    let receiver = crate::service_fixture::open(f.temp.path().join("receiver")).unwrap();
    success(receiver.execute(request(
        &f.parent,
        "repo.register",
        json!({"identity":"parent","mode":"worker"}),
    )));
    let notes = vec![0xa2_u8; 4096];
    let notes_hash = hex::encode(Sha256::digest(&notes));
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{notes_hash}\nsize {}\n",
        notes.len()
    );
    let seed_lfs = |objects: &Path| {
        let prefix = objects.join(&notes_hash[..2]).join(&notes_hash[2..4]);
        std::fs::create_dir_all(&prefix).unwrap();
        std::fs::write(prefix.join(&notes_hash), &notes).unwrap();
    };
    seed_lfs(&f.pool().join("lfs/objects"));
    let transfer = |tip: &str| {
        let (_, source_handle) = f.source(tip);
        let exported = success(f.service.execute(request(
            &f.parent,
            "artifact.export",
            json!({"source":oid(tip),"base":oid(&f.p0),"retention_handle":source_handle,"confirmed_prerequisites":[]}),
        )));
        let handle = exported["artifact_handle"].as_str().unwrap();
        let staged = receiver
            .root
            .create_dir(format!("artifacts/incoming/{handle}"))
            .unwrap();
        let source = f.service.root.path().join("artifacts").join(handle);
        for file in ["manifest.json", "objects.bundle"] {
            std::fs::copy(source.join(file), staged.join(file)).unwrap();
        }
        seed_lfs(&staged.join("lfs/objects"));
        receiver.execute(request(
            &f.parent,
            "artifact.import",
            json!({"artifact_handle":handle}),
        ))
    };
    f.branch("bundle", &f.p0);
    f.edit(
        ".gitattributes",
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    );
    f.edit("notes.bin", &pointer);
    let ordinary = f.commit("ordinary edit");
    let receipt = success(transfer(&ordinary));
    assert_eq!(receipt["source"], oid(&ordinary));
    let pool = receiver.repositories.pool_path(&f.parent);
    assert_eq!(pin_at(&pool, &ordinary), f.a);
    assert_eq!(
        git(&pool, &["rev-parse", &format!("{ordinary}:.gitmodules")]),
        f.modules
    );
    assert_eq!(
        git(&pool, &["show", &format!("{ordinary}:notes.bin")]),
        pointer.trim_end()
    );
    assert_eq!(
        std::fs::read(
            pool.join("lfs/objects")
                .join(&notes_hash[..2])
                .join(&notes_hash[2..4])
                .join(&notes_hash)
        )
        .unwrap(),
        notes
    );

    f.set_pin(PATH, &f.b);
    let forged = f.commit("forged pin");
    f.set_pin(PATH, &f.a);
    let tip = f.commit("revert pin");
    let denied = error(transfer(&tip));
    assert_eq!(denied.code, "gitlink_protected");
    assert_eq!(denied.details["commit"], oid(&forged));
    assert_eq!(denied.details["reason"], "pin_moved");
    assert!(
        !Command::new(crate::test_git::executable())
            .current_dir(&pool)
            .args(["cat-file", "-e", &tip])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn gitlinks_forged_tamper_revert_metadata_and_merge_drift_are_refused() {
    let f = Links::new();
    type Build<'a> = Box<dyn Fn() -> String + 'a>;
    let cases: Vec<(&str, &str, Build)> = vec![
        (
            "forged pin",
            "pin_moved",
            Box::new(|| {
                f.set_pin(PATH, &f.b);
                f.commit("forged")
            }),
        ),
        (
            "tamper then revert",
            "pin_moved",
            Box::new(|| {
                f.set_pin(PATH, &f.b);
                f.commit("tamper");
                f.set_pin(PATH, &f.a);
                f.edit("a", "reverted\n");
                f.commit("revert")
            }),
        ),
        (
            "metadata",
            "metadata_changed",
            Box::new(|| {
                f.edit(
                    ".gitmodules",
                    "[submodule \"shared\"]\n\tpath = deps/shared\n\turl = ../elsewhere.git\n",
                );
                f.commit("metadata")
            }),
        ),
        (
            "deleted link",
            "pin_deleted",
            Box::new(|| {
                git(&f.work, &["rm", "-q", "--cached", PATH]);
                f.edit(".gitmodules", "");
                f.commit("delete")
            }),
        ),
        (
            "file replaces link",
            "pin_replaced",
            Box::new(|| {
                git(&f.work, &["rm", "-q", "--cached", PATH]);
                std::fs::remove_dir(f.work.join(PATH)).unwrap();
                f.edit(PATH, "file\n");
                f.commit("replace")
            }),
        ),
        (
            "added declaration",
            "pin_added",
            Box::new(|| {
                f.edit(".gitmodules", "[submodule \"shared\"]\n\tpath = deps/shared\n\turl = ../child.git\n[submodule \"other\"]\n\tpath = deps/other\n\turl = ../child.git\n");
                f.set_pin("deps/other", &f.b);
                f.commit("add")
            }),
        ),
    ];
    for (name, reason, build) in cases {
        f.branch(name.replace(' ', "-").as_str(), &f.p0);
        let tip = build();
        let refused = error(f.service.execute(f.create(&f.p0, &[f.source(&tip)], None)));
        assert_eq!(refused.code, "gitlink_protected", "{name}: {refused:?}");
        let path = match reason {
            "metadata_changed" => ".gitmodules",
            "pin_added" => "deps/other",
            _ => PATH,
        };
        assert_eq!(refused.details["path"], path, "{name}");
        if name == "tamper then revert" {
            // The intermediate commit is reported although the tip reverted it.
            assert_ne!(refused.details["commit"], oid(&tip));
        }
        assert_eq!(refused.details["reason"], reason, "{name}: {refused:?}");
        // A task branch published directly is refused the same way.
        let task_ref = format!("refs/heads/aq/{}", name.replace(' ', "-"));
        git(&f.pool(), &["update-ref", &task_ref, &tip]);
        let direct = error(f.service.execute(request(&f.parent, "publish", json!({"source_ref":task_ref,"expected_source":oid(&tip),"target":"refs/heads/main","expected_old":oid(&f.p0)}))));
        assert_eq!(direct.code, "gitlink_protected", "{name}");
        assert_eq!(f.remote_main(), f.p0, "{name}");
    }

    // Main moves to M1 with an authorized pin C. An ordinary task based on P
    // merges onto M1 and keeps C (the merge takes main's pin).
    f.branch("m1", &f.p0);
    f.set_pin(PATH, &f.c);
    let m1 = f.commit("deliver C");
    git(
        &f.work,
        &["push", "-q", f.remote.to_str().unwrap(), "m1:main"],
    );
    success(
        f.service
            .execute(request(&f.parent, "repo.sync", json!({}))),
    );
    f.branch("old-task", &f.p0);
    f.edit("a", "old task\n");
    let task = f.commit("old task");
    let merged = success(f.service.execute(f.create(&m1, &[f.source(&task)], None)));
    assert_eq!(merged["state"], "ready");
    let candidate = merged["candidate"]["hex"].as_str().unwrap();
    assert_eq!(pin_at(&f.pool(), candidate), f.c);
    // A task that merged main but kept A drifts at candidate time.
    let tree = git(&f.work, &["rev-parse", &format!("{task}^{{tree}}")]);
    let drift = git(
        &f.work,
        &[
            "commit-tree",
            &tree,
            "-p",
            &task,
            "-p",
            &m1,
            "-m",
            "merge main keeping A",
        ],
    );
    let refused = error(f.service.execute(f.create(&m1, &[f.source(&drift)], None)));
    assert_eq!(refused.code, "gitlink_protected");
    assert_eq!(refused.details["reason"], "pin_moved");
    assert_eq!(refused.details["expected"], oid(&f.c));
    assert_eq!(refused.details["actual"], oid(&f.a));
    assert_eq!(f.remote_main(), m1);
}

#[test]
fn gitlinks_authorized_pin_update_applies_once_and_forgeries_cannot_advance() {
    let f = Links::new();
    let pinned = f.pin_request(&f.p0, &[]);
    let created = success(f.service.execute(pinned.clone()));
    assert_eq!(created["state"], "ready");
    assert_eq!(created["pin_update"]["old_oid"], oid(&f.a));
    assert_eq!(created["pin_update"]["delivered_oid"], oid(&f.c));
    let candidate = created["candidate"]["hex"].as_str().unwrap().to_owned();
    let pool = f.pool();
    assert_eq!(pin_at(&pool, &candidate), f.c);
    assert_ne!(pin_at(&pool, &candidate), f.b);
    assert_eq!(git(&pool, &["rev-parse", &format!("{candidate}^")]), f.p0);
    assert_eq!(
        git(
            &pool,
            &["diff-tree", "-r", "--name-only", &f.p0, &candidate]
        ),
        PATH
    );
    assert_eq!(success(f.service.execute(pinned)), created);
    // Ordinary edits in other files combine with the authorized transition.
    f.branch("with-edit", &f.p0);
    f.edit("a", "edit beside delivery\n");
    let edit = f.commit("edit");
    let combined = success(f.service.execute(f.pin_request(&f.p0, &[f.source(&edit)])));
    let combined_oid = combined["candidate"]["hex"].as_str().unwrap();
    assert_eq!(pin_at(&pool, combined_oid), f.c);
    assert_eq!(
        git(&pool, &["show", &format!("{combined_oid}:a")]),
        "edit beside delivery"
    );

    // An identical-looking receipt that the service never issued.
    let untrusted = example("candidate-create-pin-update-untrusted.request.json");
    let forged = untrusted["params"]["pin_update"]["delivery_receipt_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let child_pool = f.service.repositories.pool_path(&f.child);
    git(
        &child_pool,
        &["update-ref", &format!("refs/aq-git/fixture/{forged}"), &f.c],
    );
    f.service
        .root
        .create_retention(&RetentionRecord {
            version: 1,
            id: forged.clone(),
            repository_id: f.child.clone(),
            binding_generation: 1,
            generation: 1,
            resource: "retained_commit".into(),
            refs: vec![RetentionRef {
                name: format!("refs/aq-git/fixture/{forged}"),
                oid: f.c.clone(),
            }],
            state: RetentionState::Active,
            dependencies: BTreeSet::new(),
            release_operation: None,
            release_reason: None,
        })
        .unwrap();
    // A genuine receipt for another child commit (A, reachable from main).
    let other = request(
        &f.child,
        aq_git_protocol::REPO_RETAIN_COMMIT,
        json!({"repository_identity":"child","commit":oid(&f.a),"ref":"refs/heads/main"}),
    );
    let other_receipt = other.operation_id.clone().unwrap();
    success(f.service.execute(other));
    f.branch("metadata-and-pin", &f.p0);
    f.edit(
        ".gitmodules",
        "[submodule \"shared\"]\n\tpath = deps/shared\n\turl = ../moved.git\n",
    );
    let metadata = f.commit("metadata");
    let metadata_source = f.source(&metadata);
    let cases: Vec<(&str, Value, &str, Option<&str>)> = vec![
        (
            "stale expected pin",
            json!({"old_oid":oid(&f.b)}),
            "pin_conflict",
            None,
        ),
        (
            "extra path",
            json!({"path":"deps/other"}),
            "pin_update_denied",
            Some("path_not_declared"),
        ),
        (
            "wrong generation",
            json!({"child_binding_generation":2}),
            "binding_conflict",
            None,
        ),
        (
            "fabricated receipt",
            json!({"delivery_receipt_id":uuid::Uuid::new_v4().to_string()}),
            "pin_update_denied",
            Some("receipt_not_found"),
        ),
        (
            "untrusted receipt",
            json!({"delivery_receipt_id":forged}),
            "pin_update_denied",
            Some("receipt_untrusted"),
        ),
        (
            "receipt for another commit",
            json!({"delivery_receipt_id":other_receipt}),
            "pin_update_denied",
            Some("receipt_mismatch"),
        ),
        (
            "modified metadata blob",
            json!({"modules_blob_oid":oid(&f.c)}),
            "pin_update_denied",
            Some("metadata_mismatch"),
        ),
        (
            "other parent commit",
            json!({"parent_commit":oid(&metadata)}),
            "pin_update_denied",
            Some("parent_commit_mismatch"),
        ),
    ];
    for (name, change, code, reason) in cases {
        let mut pin = f.pin_update();
        for (key, value) in change.as_object().unwrap() {
            pin[key] = value.clone();
        }
        let refused = error(f.service.execute(f.create(&f.p0, &[], Some(pin))));
        assert_eq!(refused.code, code, "{name}: {refused:?}");
        if let Some(reason) = reason {
            assert_eq!(refused.details["reason"], reason, "{name}");
        }
        if code == "pin_conflict" {
            assert_eq!(refused.details["expected_old"], oid(&f.b));
            assert_eq!(refused.details["actual"], oid(&f.a));
        }
    }
    // Modified metadata in a source cannot ride along with a valid update.
    let refused = error(f.service.execute(f.pin_request(&f.p0, &[metadata_source])));
    assert_eq!(refused.code, "gitlink_protected");
    assert_eq!(refused.details["reason"], "metadata_changed");
    assert_eq!(f.remote_main(), f.p0);

    // The authorized candidate publishes once; both child receipts stay retained.
    let publish = f.publish(&created, &f.p0);
    let applied = success(f.service.execute(publish.clone()));
    assert_eq!(applied["outcome"], "applied");
    assert_eq!(pin_at(&f.remote, "refs/heads/main"), f.c);
    assert_eq!(success(f.service.execute(publish)), applied);
    for receipt in [&f.receipt, &other_receipt] {
        let handle = f.service.root.retention(receipt).unwrap().unwrap();
        assert_eq!(handle.state, RetentionState::Active);
    }
}

#[test]
fn gitlinks_stale_main_reports_both_pins_and_reconciles_uncertain_delivery() {
    let mut f = Links::new();
    let created = success(f.service.execute(f.pin_request(&f.p0, &[])));
    let candidate = created["candidate"]["hex"].as_str().unwrap().to_owned();
    // Another writer moves main to P1, pinning B.
    f.branch("p1", &f.p0);
    f.set_pin(PATH, &f.b);
    let p1 = f.commit("someone pins B");
    git(
        &f.work,
        &["push", "-q", f.remote.to_str().unwrap(), "p1:main"],
    );
    let moved = success(f.service.execute(f.publish(&created, &f.p0)));
    let mut expected = example("publish-pin-update-target-moved.response.json")["result"].clone();
    expected["observed_target"] = oid(&p1);
    expected["observed_at"] = moved["observed_at"].clone();
    expected["expected_old"] = oid(&f.p0);
    expected["divergent_pin"]["path"] = json!(PATH);
    expected["divergent_pin"]["expected_old"] = oid(&f.a);
    expected["divergent_pin"]["observed"] = oid(&f.b);
    expected["divergent_pin"]["delivered"] = oid(&f.c);
    assert_eq!(moved, expected);
    assert_eq!(f.remote_main(), p1);

    // A matching replacement lease does not authorize replacing B with C.
    let replacement_ref = "refs/heads/aq/replacement";
    git(&f.remote, &["update-ref", replacement_ref, &p1]);
    let replacement = error(f.service.execute(request(
        &f.parent,
        "publish",
        json!({"candidate_id":created["candidate_id"],"target":replacement_ref,"update":"replace","expected_old":oid(&p1)}),
    )));
    assert_eq!(replacement.code, "pin_conflict");
    assert_eq!(replacement.details["expected_old"], oid(&f.a));
    assert_eq!(replacement.details["actual"], oid(&f.b));
    assert_eq!(git(&f.remote, &["rev-parse", replacement_ref]), p1);

    // The candidate work is preserved for a later attempt.
    let mut show = request(
        &f.parent,
        "candidate.show",
        json!({"candidate_id":created["candidate_id"]}),
    );
    show.operation_id = None;
    assert_eq!(success(f.service.execute(show)), created);
    let handle = created["retention_handle"].as_str().unwrap();
    assert_eq!(
        f.service.root.retention(handle).unwrap().unwrap().state,
        RetentionState::Active
    );
    // Against P1 the old pin is stale: both pins are reported, nothing moves.
    success(
        f.service
            .execute(request(&f.parent, "repo.sync", json!({}))),
    );
    let stale = error(f.service.execute(f.pin_request(&p1, &[])));
    assert_eq!(stale.code, "pin_update_denied");
    let mut against_p1 = f.pin_update();
    against_p1["parent_commit"] = oid(&p1);
    let stale = error(f.service.execute(f.create(&p1, &[], Some(against_p1))));
    assert_eq!(stale.code, "pin_conflict");
    let mut fixture = example("errors/pin_conflict.json")["error"].clone();
    fixture["details"]["expected_old"] = oid(&f.a);
    fixture["details"]["actual"] = oid(&f.b);
    assert_eq!(serde_json::to_value(&stale).unwrap(), fixture);
    assert_eq!(f.remote_main(), p1);

    // Restore main; an uncertain dispatch is reconciled, never re-pushed.
    git(&f.remote, &["update-ref", "refs/heads/main", &f.p0]);
    f.service.repositories.runner = {
        let wrapper = f.temp.path().join("git-wrapper");
        std::fs::write(&wrapper,crate::test_git::script("#!/bin/sh\nfor arg in \"$@\"; do\n if [ \"$arg\" = push ]; then @GIT@ \"$@\" >/dev/null 2>/dev/null; exit $?; fi\ndone\nexec @GIT@ \"$@\"\n")).unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        GitRunner::new(wrapper)
    };
    let publish = f.publish(&created, &f.p0);
    let id = publish.operation_id.clone().unwrap();
    assert_eq!(
        error(f.service.execute(publish)).code,
        "operation_indeterminate"
    );
    let target = f.service.root.operation(&id).unwrap().unwrap();
    let reconciled = success(f.service.execute(request(
        &f.parent,
        "operation.reconcile",
        json!({"target_operation_id":id,"expected_generation":target.generation}),
    )));
    let mut expected = example("operation-reconcile-pin-update.response.json")["result"].clone();
    expected["target_operation_id"] = json!(id);
    expected["resolution"]["observed_target"] = oid(&candidate);
    expected["resolution"]["observed_at"] = reconciled["resolution"]["observed_at"].clone();
    assert_eq!(reconciled, expected);
    assert_eq!(pin_at(&f.remote, "refs/heads/main"), f.c);
}

#[test]
fn gitlinks_interrupted_pin_update_replays_once_and_rechecks_authority() {
    let mut f = Links::new();
    let pool = f.pool();
    let child = f.child.clone();
    let original = success(f.service.execute(request(
        &child,
        aq_git_protocol::REPO_RETAIN_COMMIT,
        json!({"repository_identity":"child","commit":oid(&f.a),"ref":"refs/heads/main"}),
    )));
    let checkout = |service: &RepositoryService, commit: &Value, bytes: &str| {
        let workspace =
            success(service.execute(request(&child, "workspace.create", json!({"base":commit}))));
        let path = Path::new(workspace["path"].as_str().unwrap());
        assert_eq!(oid(&git(path, &["rev-parse", "HEAD"])), *commit);
        assert_eq!(std::fs::read_to_string(path.join("file")).unwrap(), bytes);
    };
    assert_eq!(original["commit"], oid(&pin_at(&pool, &f.p0)));
    checkout(&f.service, &original["commit"], "A bytes\n");
    // Fail the durable write that records the proven delivery, before the
    // trusted index update; the operation stays pending for exact replay.
    let interrupt = |request: &Request| {
        let id = request.operation_id.clone().unwrap();
        for writes in 0..64 {
            let attempt = Request {
                operation_id: Some(uuid::Uuid::new_v4().to_string()),
                ..request.clone()
            };
            let attempt_id = attempt.operation_id.clone().unwrap();
            f.service
                .root
                .inject_write_failure_after(writes, WriteFault::AfterRename);
            let response = f.service.execute(attempt);
            assert_eq!(error(response).code, "io_error");
            let record: Option<Value> = f
                .service
                .root
                .read_json(format!(
                    "repositories/{}/candidates/{attempt_id}.json",
                    f.parent
                ))
                .unwrap();
            if record
                .as_ref()
                .is_some_and(|r| r["pin_phase"] == "authorized")
            {
                return (attempt_id, writes);
            }
        }
        panic!("no interruption point for {id}");
    };
    let template = f.pin_request(&f.p0, &[]);
    let (id, writes) = interrupt(&template);
    let pin_ref = format!("refs/aq-git/candidates/{id}/pin");
    let probe = Command::new(crate::test_git::executable())
        .current_dir(&pool)
        .args(["rev-parse", "--verify", "--quiet", &pin_ref])
        .output()
        .unwrap();
    assert!(!probe.status.success(), "index changed before interruption");
    let replay = Request {
        operation_id: Some(id.clone()),
        ..template.clone()
    };
    drop(f.service);
    f.service = crate::service_fixture::open(f.temp.path().join("state")).unwrap();
    let created = success(f.service.execute(replay.clone()));
    let candidate = created["candidate"]["hex"].as_str().unwrap().to_owned();
    assert_eq!(git(&pool, &["rev-parse", &pin_ref]), candidate);
    assert_eq!(pin_at(&pool, &candidate), f.c);
    checkout(
        &f.service,
        &created["pin_update"]["delivered_oid"],
        "C bytes\n",
    );
    assert_eq!(git(&pool, &["rev-parse", &format!("{candidate}^")]), f.p0);
    assert_eq!(success(f.service.execute(replay)), created);
    // The child repository is never republished: its remote is unchanged.
    let child_remote = f.temp.path().join("child.git");
    assert_eq!(git(&child_remote, &["rev-parse", "refs/heads/main"]), f.b);
    assert_eq!(
        git(&child_remote, &["rev-parse", "refs/heads/aq/delivery"]),
        f.c
    );

    // A second interruption at the same point, then the receipt is released:
    // replay rechecks authority and never mounts the delivery.
    f.service
        .root
        .inject_write_failure_after(writes, WriteFault::AfterRename);
    let second = Request {
        operation_id: Some(uuid::Uuid::new_v4().to_string()),
        ..template
    };
    assert_eq!(error(f.service.execute(second.clone())).code, "io_error");
    let receipt = f.service.root.retention(&f.receipt).unwrap().unwrap();
    success(f.service.execute(request(&f.child, "retention.release", json!({"handle_id":receipt.id,"expected_generation":receipt.generation,"refs":receipt.refs,"reason":"delivery withdrawn"}))));
    let denied = error(f.service.execute(second.clone()));
    assert_eq!(denied.code, "pin_update_denied");
    assert_eq!(denied.details["reason"], "receipt_released");
    let probe = Command::new(crate::test_git::executable())
        .current_dir(&pool)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!(
                "refs/aq-git/candidates/{}/pin",
                second.operation_id.unwrap()
            ),
        ])
        .output()
        .unwrap();
    assert!(!probe.status.success());
}
