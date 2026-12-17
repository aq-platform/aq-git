use super::*;
use std::time::{Duration, Instant};

fn retain_request(f: &Fixture) -> aq_git_protocol::Request {
    request(
        &f.repository,
        "repo.retain_ref",
        json!({"ref":"refs/heads/main"}),
    )
}

fn retain_ref(f: &Fixture, name: &str) -> aq_git_protocol::Response {
    f.service.execute(request(
        &f.repository,
        "repo.retain_ref",
        json!({"ref":name}),
    ))
}

fn advance_main(f: &Fixture) -> String {
    std::fs::write(f.source.join("file.txt"), "next\n").unwrap();
    git(&f.source, &["commit", "-am", "next"]);
    git(&f.source, &["push", f.remote.to_str().unwrap(), "main"]);
    git(&f.source, &["rev-parse", "HEAD"])
}

struct GitGate {
    entered: std::path::PathBuf,
    resume: std::path::PathBuf,
}

impl GitGate {
    fn install(f: &mut Fixture, command: &str) -> Self {
        let wrapper = f.temp.path().join("git-wrapper");
        let entered = wrapper.with_extension("entered");
        let resume = wrapper.with_extension("resume");
        std::fs::write(
            &wrapper,
            crate::test_git::script(format!(
                "#!/bin/sh\nfor arg do\n  if [ \"$arg\" = '{command}' ] && /bin/mkdir \"$0.claim\" 2>/dev/null; then\n    : > \"$0.entered\"\n    while [ ! -e \"$0.resume\" ]; do /bin/sleep 0.005; done\n    break\n  fi\ndone\nexec @GIT@ \"$@\"\n"
            )),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        f.service.repositories.runner = aq_git_core::git::GitRunner::new(wrapper);
        Self { entered, resume }
    }

    fn wait(&self) {
        let start = Instant::now();
        while !self.entered.exists() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "Git did not enter gate"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn open(&self) {
        std::fs::write(&self.resume, "").unwrap();
    }
}

impl Drop for GitGate {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.resume, "");
    }
}

fn workspace_request(f: &Fixture) -> aq_git_protocol::Request {
    request(
        &f.repository,
        "workspace.create",
        json!({"base":oid(&f.base)}),
    )
}

fn release_request(f: &Fixture, handle: &serde_json::Value) -> aq_git_protocol::Request {
    let record = handle_state(f, handle);
    request(
        &f.repository,
        "retention.release",
        json!({"handle_id":handle,"expected_generation":record["generation"],"refs":record["refs"],"reason":"test"}),
    )
}

#[test]
fn retain_ref_reuses_unchanged_head_during_workspace_mutation() {
    let mut f = Fixture::new();
    let first = success(&f.service, retain_request(&f));
    let gate = GitGate::install(&mut f, "fsck");
    let mut retain = retain_request(&f);
    retain.deadline_ms = Some(2_000);
    let workspace = workspace_request(&f);
    std::thread::scope(|scope| {
        let gate = gate;
        let competing = scope.spawn(|| success(&f.service, workspace));
        gate.wait();
        let reused = success(&f.service, retain);
        assert_eq!(reused["retention_handle"], first["retention_handle"]);
        assert_eq!(reused["head"], first["head"]);
        assert!(reused["synced_at_ms"].as_i64().unwrap() > first["synced_at_ms"].as_i64().unwrap());
        gate.open();
        competing.join().unwrap();
    });
}

#[test]
fn retain_ref_reuses_verified_pin_with_heavy_budget_full() {
    let mut f = Fixture::new();
    let first = success(&f.service, retain_request(&f));
    let gate = GitGate::install(&mut f, "cat-file");
    let retain = retain_request(&f);
    std::thread::scope(|scope| {
        let gate = gate;
        let retaining = scope.spawn(|| success(&f.service, retain));
        gate.wait();
        let budget = &f.service.repositories.heavy_budget;
        let permits: Vec<_> = (0..budget.limit())
            .map(|_| budget.acquire().unwrap())
            .collect();
        gate.open();
        let reused = retaining.join().unwrap();
        assert_eq!(reused["retention_handle"], first["retention_handle"]);
        assert_eq!(budget.active(), permits.len());
    });
}

#[test]
fn retain_ref_rechecks_pin_after_concurrent_release() {
    let mut f = Fixture::new();
    let original = retain_request(&f);
    let first = success(&f.service, original.clone());
    let release = release_request(&f, &first["retention_handle"]);
    let gate = GitGate::install(&mut f, "cat-file");
    let retaining = retain_request(&f);
    let new_handle = retaining.operation_id.clone().unwrap();
    std::thread::scope(|scope| {
        let gate = gate;
        let retaining = scope.spawn(|| success(&f.service, retaining));
        gate.wait();
        // Reuse has read the active record and started verifying its Git pin.
        // Complete release before it can accept that pre-release snapshot.
        let released = success(&f.service, release);
        assert_eq!(released["state"], "released");
        gate.open();
        let latest = retaining.join().unwrap();
        assert_eq!(latest["retention_handle"], new_handle);
        assert_pinned_head(&f, &latest);
    });
    let historical = f.service.execute(original);
    assert_eq!(historical.result, Some(first));
    assert_eq!(historical.resource_status.unwrap()["state"], "released");
}

#[test]
fn retain_ref_replaces_active_record_with_missing_pin() {
    let f = Fixture::new();
    let first = success(&f.service, retain_request(&f));
    let old = handle_state(&f, &first["retention_handle"]);
    git(
        &f.service.repositories.pool_path(&f.repository),
        &[
            "update-ref",
            "-d",
            old["refs"][0]["name"].as_str().unwrap(),
            &f.base,
        ],
    );
    let current = success(&f.service, retain_request(&f));
    assert_ne!(current["retention_handle"], first["retention_handle"]);
    assert_pinned_head(&f, &current);
}

#[test]
fn retain_ref_deadline_after_sync_preserves_observation_for_replay() {
    let mut f = Fixture::new();
    let first = success(&f.service, retain_request(&f));
    let advanced = advance_main(&f);
    let gate = GitGate::install(&mut f, "fsck");
    let workspace = workspace_request(&f);
    let retain = retain_request(&f);
    let op = retain.operation_id.as_deref().unwrap();
    let mut short = retain.clone();
    short.deadline_ms = Some(800);
    let advertised = std::thread::scope(|scope| {
        let gate = gate;
        let competing = scope.spawn(|| success(&f.service, workspace));
        gate.wait();
        let admitted = Instant::now();
        let shared = success(
            &f.service,
            request(
                &f.repository,
                "repo.sync",
                json!({"refs":["refs/heads/main"]}),
            ),
        );
        let timed_out = f.service.execute_admitted(short, admitted);
        assert_eq!(timed_out.error.unwrap().code, "deadline_exceeded");
        assert_eq!(timed_out.operation_state.as_deref(), Some("pending"));
        assert!(f.service.root.retention(op).unwrap().is_none());
        let saved = f.service.root.operation(op).unwrap().unwrap();
        assert_eq!(saved.metadata["head"], advanced);
        assert_eq!(saved.metadata["synced_at_ms"], shared["advertised_at_ms"]);
        assert!(
            !f.service
                .root
                .path()
                .join(format!("repositories/{}/sync/{op}.json", f.repository))
                .exists()
        );
        gate.open();
        competing.join().unwrap();
        saved.metadata["synced_at_ms"].clone()
    });

    // Move back to the already-retained base before retrying the pending ID.
    git(
        &f.source,
        &[
            "push",
            "--force",
            f.remote.to_str().unwrap(),
            &format!("{}:refs/heads/main", f.base),
        ],
    );
    let fresh = success(&f.service, retain_request(&f));
    assert_eq!(fresh["retention_handle"], first["retention_handle"]);
    let replay = success(&f.service, retain.clone());
    assert_eq!(replay["head"], oid(&advanced));
    assert_eq!(replay["retention_handle"], op);
    assert_eq!(replay["synced_at_ms"], advertised);
    assert!(replay["synced_at_ms"].as_i64().unwrap() < fresh["synced_at_ms"].as_i64().unwrap());
    let pinned = handle_state(&f, &replay["retention_handle"]);
    assert_eq!(pinned["refs"][0]["oid"], advanced);
    assert_eq!(pinned["binding_generation"], 1);
    assert_eq!(success(&f.service, retain), replay);
    assert_eq!(
        success(&f.service, retain_request(&f))["retention_handle"],
        first["retention_handle"]
    );
}

#[test]
fn retain_ref_resumes_interrupted_advertisement_with_original_time() {
    use aq_git_core::state::WriteFault;
    let f = Fixture::new();
    let retain = retain_request(&f);
    let op = retain.operation_id.as_deref().unwrap();
    let path = format!("repositories/{}/sync/{op}.json", f.repository);
    f.service
        .root
        .inject_write_failure_after(1, WriteFault::AfterRename);
    assert_eq!(
        f.service.execute(retain.clone()).error.unwrap().code,
        "io_error"
    );
    let mut intent: serde_json::Value = f.service.root.read_json(&path).unwrap().unwrap();
    assert!(intent.get("result").is_none());
    // Model a recorded advertisement older than the caller's freshness window.
    for field in ["started_at_ms", "advertised_at_ms"] {
        intent[field] = json!(intent[field].as_i64().unwrap() - 60_000);
    }
    f.service.root.write_json(&path, &intent).unwrap();
    let advanced = advance_main(&f);
    let fresh = success(&f.service, retain_request(&f));
    let replay = success(&f.service, retain);
    assert_eq!(fresh["head"], oid(&advanced));
    assert_eq!(replay["head"], oid(&f.base));
    assert_eq!(replay["synced_at_ms"], intent["advertised_at_ms"]);
    assert!(
        chrono::Utc::now().timestamp_millis() - replay["synced_at_ms"].as_i64().unwrap() > 30_000
    );
    assert_eq!(
        git(
            &f.service.repositories.pool_path(&f.repository),
            &["rev-parse", "refs/heads/main"]
        ),
        advanced
    );
}

fn seed_worktree(f: &mut Fixture) {
    for index in 0..1_000 {
        std::fs::write(
            f.source.join(format!("file-{index}.txt")),
            format!("file {index}\n"),
        )
        .unwrap();
    }
    git(&f.source, &["add", "."]);
    git(&f.source, &["commit", "-m", "seed workspace files"]);
    git(&f.source, &["push", f.remote.to_str().unwrap(), "main"]);
    f.base = git(&f.source, &["rev-parse", "HEAD"]);
}

#[test]
#[ignore = "controlled hold for retain_ref timing comparison"]
fn retain_ref_contention_timings() {
    for advancing in [false, true] {
        for competing in [false, true] {
            for trial in 1..=5 {
                let mut f = Fixture::new();
                seed_worktree(&mut f);
                let first = success(&f.service, retain_request(&f));
                let expected = if advancing {
                    advance_main(&f)
                } else {
                    f.base.clone()
                };
                let retain = retain_request(&f);
                let operation = retain.operation_id.clone().unwrap();
                let competitor = workspace_request(&f);
                let competitor_id = competitor.operation_id.clone().unwrap();
                let gate = competing.then(|| GitGate::install(&mut f, "fsck"));
                let (result, elapsed, returned_at_us) = std::thread::scope(|scope| {
                    let contender = gate.as_ref().map(|gate| {
                        let service = &f.service;
                        let worker = scope.spawn(move || success(service, competitor));
                        gate.wait();
                        worker
                    });
                    let started = Instant::now();
                    let service = &f.service;
                    let retaining = scope.spawn(move || {
                        let result = success(service, retain);
                        (
                            result,
                            started.elapsed(),
                            chrono::Utc::now().timestamp_micros(),
                        )
                    });
                    if let Some(gate) = &gate {
                        std::thread::sleep(Duration::from_millis(300));
                        gate.open();
                    }
                    let answer = retaining.join().unwrap();
                    if let Some(worker) = contender {
                        worker.join().unwrap();
                    }
                    answer
                });
                let observation: serde_json::Value = f
                    .service
                    .root
                    .read_json(format!(
                        "repositories/{}/observations/{operation}.json",
                        f.repository
                    ))
                    .unwrap()
                    .unwrap();
                let completed = observation["completed_at_ms"].as_i64().unwrap();
                eprintln!(
                    "retain_trial operation={operation} competitor={competitor_id} advancing={advancing} competing={competing} trial={trial} total_us={} sync_completed_at_ms={completed} synced_at_ms={} returned_at_us={returned_at_us}",
                    elapsed.as_micros(),
                    result["synced_at_ms"]
                );
                assert_eq!(result["head"], oid(&expected));
                assert_eq!(
                    result["retention_handle"] == first["retention_handle"],
                    !advancing
                );
            }
        }
    }
}
fn handle_state(f: &Fixture, handle: &serde_json::Value) -> serde_json::Value {
    success(
        &f.service,
        request(
            &f.repository,
            "retention.inspect",
            json!({"handle_id":handle}),
        ),
    )
}

fn assert_pinned_head(f: &Fixture, first: &serde_json::Value) {
    assert_eq!(first["ref"], "refs/heads/main");
    assert_eq!(first["head"], oid(&f.base));
    assert!(first["synced_at_ms"].as_i64().unwrap() > 0);
    let record = handle_state(f, &first["retention_handle"]);
    assert_eq!(record["state"], "active");
    assert_eq!(record["refs"][0]["oid"], f.base);
    // The handle holds the head in the central pool.
    let pinned = f
        .service
        .repositories
        .git(
            &f.repository,
            vec![
                "rev-parse".into(),
                record["refs"][0]["name"].as_str().unwrap().into(),
            ],
        )
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&pinned).trim(), f.base);
}

fn assert_repinned_after_release(f: &Fixture, moved: &serde_json::Value, next_head: &str) {
    // A released handle is not reused for the same head.
    let old = handle_state(f, &moved["retention_handle"]);
    success(
        &f.service,
        request(
            &f.repository,
            "retention.release",
            json!({"handle_id":moved["retention_handle"],"expected_generation":old["generation"],"refs":old["refs"],"reason":"test"}),
        ),
    );
    let repinned = success(
        &f.service,
        request(
            &f.repository,
            "repo.retain_ref",
            json!({"ref":"refs/heads/main"}),
        ),
    );
    assert_eq!(repinned["head"], oid(next_head));
    assert_ne!(repinned["retention_handle"], moved["retention_handle"]);
    assert_eq!(
        handle_state(f, &repinned["retention_handle"])["state"],
        "active"
    );
}

#[test]
fn retain_ref_pins_synced_head_replays_and_reuses_unchanged_handle() {
    let f = Fixture::new();
    let first_request = request(
        &f.repository,
        "repo.retain_ref",
        json!({"ref":"refs/heads/main"}),
    );
    let first = success(&f.service, first_request.clone());
    assert_pinned_head(&f, &first);
    let handle = first["retention_handle"].as_str().unwrap();
    // Replay with the same operation id returns the same answer.
    assert_eq!(first, success(&f.service, first_request.clone()));
    // A new operation with an unchanged head reuses the live handle.
    let again_request = request(
        &f.repository,
        "repo.retain_ref",
        json!({"ref":"refs/heads/main"}),
    );
    let again = success(&f.service, again_request.clone());
    assert_eq!(again["retention_handle"], handle);
    assert_eq!(again["head"], first["head"]);
    assert!(again["synced_at_ms"].as_i64().unwrap() > first["synced_at_ms"].as_i64().unwrap());
    assert_eq!(first, success(&f.service, first_request));
    assert_eq!(again, success(&f.service, again_request));
    // A moved remote head pins a new handle; the old one stays live.
    let next_head = advance_main(&f);
    let moved = success(
        &f.service,
        request(
            &f.repository,
            "repo.retain_ref",
            json!({"ref":"refs/heads/main"}),
        ),
    );
    assert_eq!(moved["head"], oid(&next_head));
    assert_ne!(moved["retention_handle"], first["retention_handle"]);
    assert_eq!(
        handle_state(&f, &moved["retention_handle"])["refs"][0]["oid"],
        next_head
    );
    assert_eq!(
        handle_state(&f, &first["retention_handle"])["state"],
        "active"
    );
    assert_repinned_after_release(&f, &moved, &next_head);
}

#[test]
fn retain_ref_failed_fetch_does_not_advance_the_retained_observation() {
    let f = Fixture::new();
    let first_request = request(
        &f.repository,
        "repo.retain_ref",
        json!({"ref":"refs/heads/main"}),
    );
    let first = success(&f.service, first_request.clone());
    let retained_refs = f
        .temp
        .path()
        .join(format!("state/repositories/{}/retained-refs", f.repository));
    let state = std::fs::read_dir(retained_refs)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let before = std::fs::read(&state).unwrap();
    std::fs::rename(&f.remote, f.remote.with_extension("offline")).unwrap();

    let failed = retain_ref(&f, "refs/heads/main");
    assert_eq!(
        (failed.error.unwrap().code.as_str(), failed.result),
        ("remote_unavailable", None)
    );
    assert_eq!(std::fs::read(&state).unwrap(), before);
    assert_eq!(success(&f.service, first_request), first);
}

#[test]
fn retain_ref_refuses_unlisted_ref_worker_binding_and_missing_remote_ref() {
    let f = Fixture::new();
    let not_allowed = retain_ref(&f, "refs/heads/other");
    assert_eq!(not_allowed.error.unwrap().code, "invalid_request");
    let malformed = retain_ref(&f, "main");
    assert_eq!(malformed.error.unwrap().code, "invalid_request");
    let unknown = f.service.execute(request(
        &f.repository,
        "repo.retain_ref",
        json!({"ref":"refs/heads/main","extra":true}),
    ));
    assert_eq!(unknown.error.unwrap().code, "invalid_request");

    let worker = uuid::Uuid::new_v4().to_string();
    let mut register = request(
        &worker,
        "repo.register",
        json!({"identity":"worker-fixture","mode":"worker","allowed_refs":["refs/heads/main"]}),
    );
    register.expected_binding_generation = Some(0);
    success(&f.service, register);
    let refused = f.service.execute(request(
        &worker,
        "repo.retain_ref",
        json!({"ref":"refs/heads/main"}),
    ));
    assert_eq!(refused.error.unwrap().code, "unsupported_feature");

    let absent = uuid::Uuid::new_v4().to_string();
    let mut register = request(
        &absent,
        "repo.register",
        json!({"binding":{"identity":"absent-fixture","mode":"central","allowed_refs":["refs/heads/missing"],"remote_url":f.remote,"allow_file_transport":true}}),
    );
    register.expected_binding_generation = Some(0);
    success(&f.service, register);
    let missing = f.service.execute(request(
        &absent,
        "repo.retain_ref",
        json!({"ref":"refs/heads/missing"}),
    ));
    assert_eq!(missing.error.unwrap().code, "object_unavailable");
}

#[test]
fn retain_ref_replay_keeps_receipt_and_reports_refreshed_unchanged_main_ownership() {
    let f = Fixture::new();
    let first_request = retain_request(&f);
    let first_response = f.service.execute(first_request.clone());
    let first = first_response.result.clone().unwrap();
    let status = &first_response.resource_status.unwrap()["retained_ref"];
    assert_eq!(status["replayed"], false);
    assert_eq!(status["current"], true);
    assert_eq!(status["synced_at_ms"], first["synced_at_ms"]);

    // A completed retain replays its exact receipt and says it is a replay.
    let replay = f.service.execute(first_request.clone());
    assert_eq!(replay.result.as_ref(), Some(&first));
    let status = &replay.resource_status.unwrap()["retained_ref"];
    assert_eq!(status["replayed"], true);
    assert_eq!(status["synced_at_ms"], first["synced_at_ms"]);

    // A fresh retain of unchanged main observes the remote again and keeps the handle.
    let again_request = retain_request(&f);
    let again_response = f.service.execute(again_request.clone());
    let again = again_response.result.clone().unwrap();
    assert_eq!(again["retention_handle"], first["retention_handle"]);
    assert!(again["synced_at_ms"].as_i64().unwrap() > first["synced_at_ms"].as_i64().unwrap());
    let status = &again_response.resource_status.unwrap()["retained_ref"];
    assert_eq!(
        (&status["replayed"], &status["current"]),
        (&json!(false), &json!(true))
    );
    assert_eq!(status["synced_at_ms"], again["synced_at_ms"]);

    // Retrying either completed operation keeps its receipt, while the
    // separate ownership evidence carries the later verified observation.
    for (request, receipt) in [(&first_request, &first), (&again_request, &again)] {
        let replay = f.service.execute(request.clone());
        assert_eq!(replay.result.as_ref(), Some(receipt));
        assert_eq!(replay.operation_state.as_deref(), Some("complete"));
        let status = &replay.resource_status.unwrap()["retained_ref"];
        assert_eq!(status["replayed"], true);
        assert_eq!(status["current"], true);
        assert_eq!(status["synced_at_ms"], again["synced_at_ms"]);
    }
    assert_pinned_head(&f, &first);

    // Once main moves, the old handle no longer owns the ref but still retains its source.
    let next_head = advance_main(&f);
    let moved = success(&f.service, retain_request(&f));
    assert_eq!(moved["head"], oid(&next_head));
    let replay = f.service.execute(first_request);
    assert_eq!(replay.result.as_ref(), Some(&first));
    let status = &replay.resource_status.unwrap()["retained_ref"];
    assert_eq!(status["replayed"], true);
    assert_eq!(status["current"], false);
    assert_eq!(status["synced_at_ms"], serde_json::Value::Null);
    assert_pinned_head(&f, &first);
}
