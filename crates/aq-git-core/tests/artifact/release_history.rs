use super::*;
use std::time::{Duration, Instant};

#[test]
#[ignore = "scaled operation history benchmark"]
fn transfer_release_with_large_operation_history() {
    let f = Fixture::new();
    let export = f.export(json!([]), false);
    let (handle, _) = f.stage(&export);
    let import = f.import(&handle);
    let sample_id = import.operation_id.clone().unwrap();
    let receipt = run(&f.receiver, import);
    let transfer = receipt["transfer_id"].as_str().unwrap();
    let count = std::env::var("AQ_GIT_RELEASE_HISTORY")
        .unwrap_or_else(|_| "50000".into())
        .parse::<usize>()
        .unwrap();
    let samples = std::env::var("AQ_GIT_RELEASE_SAMPLES")
        .unwrap_or_else(|_| "3".into())
        .parse::<usize>()
        .unwrap();

    // Generate unrelated history from a real receiver journal entry. Keep fixture
    // writes outside the startup and release measurements.
    let mut record = f.receiver.root.operation(&sample_id).unwrap().unwrap();
    let directory = f.receiver.root.path().join("operations");
    for n in 0..count {
        record.id = format!("history-{n:08}");
        record.payload["repository_id"] = json!(format!("repo-{:03}", n % 362));
        fs::write(
            directory.join(format!("{}.json", record.id)),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
    }

    let start = Instant::now();
    assert!(f.receiver.index_pending_imports(|| false).unwrap());
    eprintln!(
        "history={count} startup_index_ms={:.2}",
        start.elapsed().as_secs_f64() * 1000.0
    );
    for deadline_ms in [None, Some(5_000)] {
        for _ in 0..samples {
            let export = f.export(json!([]), false);
            let (handle, _) = f.stage(&export);
            let receipt = run(&f.receiver, f.import(&handle));
            let transfer = receipt["transfer_id"].as_str().unwrap();
            let record = f.receiver.root.retention(transfer).unwrap().unwrap();
            let mut release = request(
                &f.repo,
                "retention.release",
                json!({"handle_id":transfer,"expected_generation":record.generation,"refs":record.refs,"reason":"scaled fixture"}),
            );
            release.deadline_ms = deadline_ms;
            let (send, receive) = std::sync::mpsc::channel();
            std::thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    let start = Instant::now();
                    let response = f.receiver.execute(release);
                    send.send((start.elapsed(), response)).unwrap();
                });
                let start = Instant::now();
                let result = receive.recv_timeout(Duration::from_secs(5));
                let caller_ms = start.elapsed().as_secs_f64() * 1000.0;
                let caller_timed_out = result.is_err();
                let (duration, response) = result.unwrap_or_else(|_| receive.recv().unwrap());
                eprintln!(
                    "history={count} request_ms={deadline_ms:?} caller_ms={caller_ms:.2} caller_timed_out={caller_timed_out} service_ms={:.2} ok={} operation_state={:?} error={:?}",
                    duration.as_secs_f64() * 1000.0,
                    response.ok,
                    response.operation_state,
                    response.error,
                );
                worker.join().unwrap();
            });
        }
    }
    assert_eq!(
        f.receiver.root.retention(transfer).unwrap().unwrap().state,
        RetentionState::Active,
    );
}
