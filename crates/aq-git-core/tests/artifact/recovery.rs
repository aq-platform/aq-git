use super::*;
use aq_git_core::state::{OperationStatus, WriteFault};
#[test]
fn interrupted_receipt_and_export_manifest_resume_exact_intent() {
    let f = Fixture::new();
    let (export_id, export) = resume_interrupted_export(&f);
    let (handle, _) = f.stage(&export);
    let import_request = f.import(&handle);
    let import_id = import_request.operation_id.clone().unwrap();
    assert_import_interrupted(&f, &import_request, &export_id, &import_id);
    let receipt = run(&f.receiver, import_request.clone());
    assert_eq!(receipt["transfer_id"], export_id);
    assert_eq!(run(&f.receiver, import_request), receipt);
}
fn resume_interrupted_export(f: &Fixture) -> (String, Value) {
    let export_request = request(
        &f.repo,
        "artifact.export",
        json!({"source":oid(&f.second),"base":oid(&f.first),"retention_handle":f.source_handle}),
    );
    let export_id = export_request.operation_id.clone().unwrap();
    f.source
        .root
        .inject_write_failure_after(4, WriteFault::BeforeRename);
    assert_eq!(
        f.source.execute(export_request.clone()).error.unwrap().code,
        "io_error"
    );
    assert_eq!(
        f.source.root.operation(&export_id).unwrap().unwrap().status,
        aq_git_core::state::OperationStatus::Pending
    );
    let retained = f.source.root.retention(&f.source_handle).unwrap().unwrap();
    assert!(!retained.dependencies.contains(&export_id));
    assert!(f.source.root.retention(&export_id).unwrap().is_some());
    let export = run(&f.source, export_request);
    (export_id, export)
}
fn assert_import_interrupted(
    f: &Fixture,
    import_request: &Request,
    export_id: &str,
    import_id: &str,
) {
    f.receiver
        .root
        .inject_write_failure_after(4, WriteFault::BeforeRename);
    assert_eq!(
        f.receiver
            .execute(import_request.clone())
            .error
            .unwrap()
            .code,
        "io_error"
    );
    assert_eq!(
        f.receiver.root.operation(import_id).unwrap().unwrap().phase,
        "artifact_validated"
    );
    assert!(
        f.receiver.root.retention(export_id).unwrap().is_some(),
        "import state: {:?}; files {:?}",
        f.receiver.root.operation(import_id).unwrap(),
        fs::read_dir(f.receiver.root.path().join("retention"))
            .map(|r| r.map(|e| e.unwrap().path()).collect::<Vec<_>>())
    );
    assert!(
        !f.receiver
            .root
            .path()
            .join(format!(
                "repositories/{}/transfers/{export_id}.json",
                f.repo
            ))
            .exists()
    );
}
#[test]
fn interrupted_eviction_fences_import_before_intent_and_preserves_generations() {
    for (writes, point, expected_phase) in [
        (2, WriteFault::AfterRename, "evicting"),
        (3, WriteFault::BeforeRename, "evicting"),
        (4, WriteFault::BeforeRename, "absent"),
    ] {
        let f = Fixture::new();
        let export = f.export(json!([]), false);
        let (handle, _) = f.stage(&export);
        let evict = request(
            &f.repo,
            "repo.cache-evict",
            json!({"expected_storage_generation":1,"reconstructible":true,"reason":"interrupted eviction before new import"}),
        );
        let eviction = evict.operation_id.clone().unwrap();
        f.receiver.root.inject_write_failure_after(writes, point);
        assert_eq!(
            f.receiver.execute(evict.clone()).error.unwrap().code,
            "io_error"
        );
        let before: Value = f
            .receiver
            .root
            .read_json(format!("repositories/{}/pool.json", f.repo))
            .unwrap()
            .unwrap();
        assert_eq!(before["lifecycle"], expected_phase);
        assert_eq!(before["operation_id"], eviction);
        let import = f.import(&handle);
        assert_fenced_import(&f, &import, &eviction, &before);
        let done = run(&f.receiver, evict);
        assert_eq!(done["storage_generation"], 2);
        assert_eq!(done["lifecycle"], "absent");
        let imported = run(&f.receiver, import);
        assert_eq!(imported["source"], oid(&f.second));
        let pool: Value = f
            .receiver
            .root
            .read_json(format!("repositories/{}/pool.json", f.repo))
            .unwrap()
            .unwrap();
        assert_eq!(pool["storage_generation"], 3);
        assert_eq!(pool["lifecycle"], "present");
    }
}
fn assert_fenced_import(f: &Fixture, import: &Request, eviction: &str, before: &Value) {
    let pool_existed = f.receiver.repositories.pool_path(&f.repo).exists();
    let import_id = import.operation_id.clone().unwrap();
    let spawns = f.receiver.repositories.runner.metrics().spawns;
    let response = f.receiver.execute(import.clone());
    let error = response.error.unwrap();
    assert_eq!(error.code, "recovery_blocked");
    assert_eq!(error.details["blocking_operation_id"], eviction);
    assert_eq!(f.receiver.repositories.runner.metrics().spawns, spawns);
    assert!(f.receiver.root.operation(&import_id).unwrap().is_none());
    assert_eq!(
        f.receiver.repositories.pool_path(&f.repo).exists(),
        pool_existed
    );
    assert_eq!(
        f.receiver
            .root
            .read_json::<Value>(format!("repositories/{}/pool.json", f.repo))
            .unwrap()
            .unwrap(),
        *before
    );
    assert_eq!(
        f.receiver.root.operation(eviction).unwrap().unwrap().status,
        OperationStatus::Pending
    );
}
#[test]
fn malformed_or_missing_pool_state_is_not_silently_rehydrated() {
    let f = Fixture::new();
    let export = f.export(json!([]), false);
    let (handle, _) = f.stage(&export);
    let path = format!("repositories/{}/pool.json", f.repo);
    for malformed in [
        json!({"format_version":99,"storage_generation":1,"lifecycle":"present"}),
        json!({"format_version":1,"storage_generation":0,"lifecycle":"present"}),
        json!({"format_version":1,"storage_generation":"one","lifecycle":"present"}),
        json!({"format_version":1,"storage_generation":1,"lifecycle":"future"}),
    ] {
        f.receiver.root.write_json(&path, &malformed).unwrap();
        let import = f.import(&handle);
        let operation = import.operation_id.clone().unwrap();
        let before = f.receiver.repositories.runner.metrics().spawns;
        assert_eq!(
            f.receiver.execute(import).error.unwrap().code,
            "state_incompatible"
        );
        let after = f.receiver.repositories.runner.metrics().spawns;
        assert_eq!(after, before);
        assert!(f.receiver.root.operation(&operation).unwrap().is_none());
        assert_eq!(
            f.receiver.root.read_json::<Value>(&path).unwrap().unwrap(),
            malformed
        );
    }
    std::fs::remove_file(f.receiver.root.path().join(&path)).unwrap();
    let import = f.import(&handle);
    let operation = import.operation_id.clone().unwrap();
    assert_eq!(
        f.receiver.execute(import).error.unwrap().code,
        "recovery_blocked"
    );
    assert!(f.receiver.root.operation(&operation).unwrap().is_none());
    assert!(f.receiver.root.read_json::<Value>(&path).unwrap().is_none());
}

#[test]
fn indexed_transfer_release_cancels_only_matching_pending_imports() {
    let f = Fixture::new();
    assert!(f.receiver.index_pending_imports(|| false).unwrap());
    let export = f.export(json!([]), false);
    let (handle, _) = f.stage(&export);
    let transfer = export["artifact_handle"].as_str().unwrap();
    let import = f.import(&handle);
    assert_import_interrupted(
        &f,
        &import,
        transfer,
        import.operation_id.as_deref().unwrap(),
    );

    // An installed-but-unacknowledged journal update must still be found in this owner.
    let second_import = f.import(&handle);
    f.receiver
        .root
        .inject_write_failure_after(1, WriteFault::AfterRename);
    assert_eq!(
        f.receiver
            .execute(second_import.clone())
            .error
            .unwrap()
            .code,
        "io_error",
    );
    let unrelated = [
        import_intent(&f, "other-repo", transfer, "artifact.import"),
        import_intent(&f, &f.repo, "other-transfer", "artifact.import"),
        import_intent(&f, &f.repo, transfer, "artifact.export"),
    ];
    let terminal = import_intent(&f, &f.repo, transfer, "artifact.import");
    f.receiver
        .root
        .complete_operation(&terminal.id, terminal.generation, json!({"stored":true}))
        .unwrap();

    let before = f.receiver.root.retention(transfer).unwrap().unwrap();
    let mut wrong_refs = transfer_release(&f, transfer);
    wrong_refs.params["refs"] = json!([]);
    assert_eq!(
        f.receiver.execute(wrong_refs).error.unwrap().code,
        "retention_conflict",
    );
    let mut stale = transfer_release(&f, transfer);
    stale.params["expected_generation"] = json!(before.generation + 1);
    assert_eq!(
        f.receiver.execute(stale).error.unwrap().code,
        "generation_conflict",
    );
    let dependent = f
        .receiver
        .root
        .acquire_dependency(transfer, "consumer")
        .unwrap();
    assert_eq!(
        f.receiver
            .execute(transfer_release(&f, transfer))
            .error
            .unwrap()
            .code,
        "retention_in_use",
    );
    assert_eq!(
        f.receiver.root.retention(transfer).unwrap().unwrap(),
        dependent
    );
    assert_transfer_ref(&f, transfer, true);
    for creator in [&import, &second_import] {
        let record = f
            .receiver
            .root
            .operation(creator.operation_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(record.status, OperationStatus::Pending);
    }

    f.receiver
        .root
        .release_dependency(transfer, "consumer")
        .unwrap();
    let release = transfer_release(&f, transfer);
    let released = run(&f.receiver, release.clone());
    assert_eq!(run(&f.receiver, release.clone()), released);
    assert_eq!(released["state"], "released");
    for creator in [import, second_import] {
        let replay = f.receiver.execute(creator);
        assert_eq!(replay.operation_state.as_deref(), Some("failed"));
        let error = replay.error.unwrap();
        assert_eq!(error.code, "retention_released");
        assert_eq!(
            error.details["release_operation_id"],
            json!(release.operation_id)
        );
    }
    for expected in unrelated {
        let actual = f.receiver.root.operation(&expected.id).unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
    }
    assert_eq!(
        f.receiver
            .root
            .operation(&terminal.id)
            .unwrap()
            .unwrap()
            .status,
        OperationStatus::Complete,
    );
    assert_eq!(
        f.receiver.execute(f.import(&handle)).error.unwrap().code,
        "idempotency_conflict"
    );
    assert_transfer_ref(&f, transfer, false);
}

#[test]
fn pending_import_recorded_during_index_scan_is_cancelled() {
    let f = Fixture::new();
    let export = f.export(json!([]), false);
    let (handle, _) = f.stage(&export);
    let transfer = export["artifact_handle"].as_str().unwrap();
    let import = f.import(&handle);
    let import_id = import.operation_id.as_deref().unwrap();

    std::thread::scope(|scope| {
        let (index_started, started) = std::sync::mpsc::channel();
        let (resume_index, resume) = std::sync::mpsc::channel();
        let receiver = &f.receiver;
        let worker = scope.spawn(move || {
            let mut index_started = Some(index_started);
            receiver.index_pending_imports(|| {
                if let Some(index_started) = index_started.take() {
                    index_started.send(()).unwrap();
                    resume.recv().unwrap();
                }
                false
            })
        });
        started.recv().unwrap();
        // The import isn't in the directory snapshot. It records its transfer
        // during the scan and stops before writing its receipt.
        assert_import_interrupted(&f, &import, transfer, import_id);
        resume_index.send(()).unwrap();
        assert!(worker.join().unwrap().unwrap());
    });

    let release = transfer_release(&f, transfer);
    assert_eq!(run(&f.receiver, release)["state"], "released");
    let retry = f.receiver.execute(import);
    assert_eq!(retry.operation_state.as_deref(), Some("failed"));
    assert_eq!(retry.error.unwrap().code, "retention_released");
    assert_transfer_ref(&f, transfer, false);
}

#[test]
fn indexed_transfer_release_recovers_intent_cancellation_and_ref_deletion() {
    let f = Fixture::new();
    let export = f.export(json!([]), false);
    let (handle, _) = f.stage(&export);
    let transfer = export["artifact_handle"].as_str().unwrap();
    let import = f.import(&handle);
    let import_id = import.operation_id.as_deref().unwrap();
    assert_import_interrupted(&f, &import, transfer, import_id);

    // Rebuild from a preexisting pending import on disk before entering release.
    let f = reopen_with_index(f);
    let release = transfer_release(&f, transfer);
    f.receiver
        .root
        .inject_write_failure_after(1, WriteFault::AfterRename);
    let interrupted = f.receiver.execute(release.clone());
    assert_eq!(interrupted.error.unwrap().code, "io_error");
    assert_eq!(interrupted.operation_state.as_deref(), Some("pending"));
    let durable_intent = f.receiver.root.retention(transfer).unwrap().unwrap();
    assert_eq!(durable_intent.state, RetentionState::Releasing);
    assert_eq!(durable_intent.release_operation, release.operation_id);
    assert_eq!(
        durable_intent.release_reason.as_deref(),
        Some("consumer finished")
    );
    assert_transfer_ref(&f, transfer, true);
    assert_eq!(
        f.receiver
            .root
            .operation(import_id)
            .unwrap()
            .unwrap()
            .status,
        OperationStatus::Pending,
    );
    let competing = f.receiver.execute(transfer_release(&f, transfer));
    assert_eq!(competing.error.unwrap().code, "retention_conflict");

    let f = reopen_with_index(f);
    f.receiver
        .root
        .inject_write_failure_once(WriteFault::AfterRename);
    assert_eq!(
        f.receiver.execute(release.clone()).error.unwrap().code,
        "io_error"
    );
    assert_eq!(
        f.receiver
            .root
            .operation(import_id)
            .unwrap()
            .unwrap()
            .status,
        OperationStatus::Failed,
    );
    assert_transfer_ref(&f, transfer, true);

    // The unacknowledged cancellation left an index candidate. Rechecking the
    // journal skips the terminal record and reaches ref removal and the tombstone.
    f.receiver
        .root
        .inject_write_failure_once(WriteFault::BeforeRename);
    assert_eq!(
        f.receiver.execute(release.clone()).error.unwrap().code,
        "io_error"
    );
    assert_transfer_ref(&f, transfer, false);
    assert_eq!(
        f.receiver.root.retention(transfer).unwrap().unwrap(),
        durable_intent
    );

    let f = reopen_with_index(f);
    let released = run(&f.receiver, release.clone());
    assert_eq!(released["state"], "released");
    assert_eq!(run(&f.receiver, release), released);
    assert_eq!(
        f.receiver.execute(import).error.unwrap().code,
        "retention_released"
    );
    assert_eq!(
        f.receiver.execute(f.import(&handle)).error.unwrap().code,
        "idempotency_conflict"
    );
    assert_transfer_ref(&f, transfer, false);
}

fn import_intent(
    f: &Fixture,
    repository: &str,
    transfer: &str,
    operation: &str,
) -> aq_git_core::state::OperationRecord {
    let id = uuid::Uuid::new_v4().to_string();
    let intent = f.receiver.root.begin_operation(
        &id,
        &json!({"repository_id":repository,"operation":operation,"expected_binding_generation":1,"params":{}}),
    ).unwrap();
    f.receiver
        .root
        .advance_operation(
            &id,
            intent.generation,
            "artifact_validated",
            json!({"transfer_id":transfer}),
        )
        .unwrap()
}

fn transfer_release(f: &Fixture, transfer: &str) -> Request {
    let record = f.receiver.root.retention(transfer).unwrap().unwrap();
    request(
        &f.repo,
        "retention.release",
        json!({"handle_id":transfer,"expected_generation":record.generation,"refs":record.refs,"reason":"consumer finished"}),
    )
}

fn assert_transfer_ref(f: &Fixture, transfer: &str, exists: bool) {
    let reference = format!("refs/aq-git/transfers/{transfer}");
    let output = f
        .receiver
        .repositories
        .runner
        .run(
            &f.receiver.repositories.pool_path(&f.repo),
            &[
                "rev-parse".into(),
                "--verify".into(),
                "--quiet".into(),
                reference,
            ],
        )
        .unwrap();
    assert_eq!(output.status.code(), Some(if exists { 0 } else { 1 }));
    if exists {
        assert_eq!(output.stdout, format!("{}\n", f.second).as_bytes());
    }
}

fn reopen_with_index(mut f: Fixture) -> Fixture {
    let path = f.receiver.root.path().to_owned();
    drop(f.receiver);
    f.receiver = crate::service_fixture::open(path).unwrap();
    assert!(f.receiver.index_pending_imports(|| false).unwrap());
    f
}
