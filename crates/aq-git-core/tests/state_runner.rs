#[path = "../../test-support/mod.rs"]
mod test_git;
use aq_git_core::{
    git::{GitLimits, GitRunner},
    state::{RetentionRecord, RetentionRef, RetentionState, StateRoot},
};
use serde_json::json;
use std::{
    collections::BTreeSet,
    os::unix::fs::{PermissionsExt, symlink},
    time::Duration,
};
#[path = "state_runner/admission.rs"]
mod admission;
#[path = "state_runner/durability.rs"]
mod durability;
#[test]
fn real_git_scrubbed_and_metrics() {
    let dir = tempfile::tempdir().unwrap();
    let runner = GitRunner::new(crate::test_git::executable().into());
    let out = runner.run(dir.path(), &["--version".into()]).unwrap();
    assert!(out.status.success());
    assert!(out.stdout.starts_with(b"git version"));
    let metrics = runner.metrics();
    assert_eq!((metrics.spawns, metrics.active), (1, 0));
}
#[test]
fn bounded_runner_timeout_output_and_spawn() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("fake-git");
    std::fs::write(
        &script,
        "#!/bin/sh\nwhile :; do printf 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'; done\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let limits = GitLimits {
        max_children: 1,
        max_address_space_bytes: 1024 * 1024 * 1024,
        timeout: Duration::from_millis(100),
        max_output_bytes: 1024,
        ..GitLimits::default()
    };
    let runner = GitRunner::with_limits(script.clone(), limits.clone());
    assert_eq!(
        runner.run(dir.path(), &[]).unwrap_err().code,
        "output_limit"
    );
    std::fs::write(&script, "#!/bin/sh\nsleep 30\n").unwrap();
    let runner = GitRunner::with_limits(script.clone(), limits);
    assert_eq!(runner.run(dir.path(), &[]).unwrap_err().code, "git_timeout");
    assert_eq!(runner.metrics().active, 0);
    let missing = GitRunner::new(dir.path().join("missing"));
    assert_eq!(missing.run(dir.path(), &[]).unwrap_err().code, "git_spawn");
    assert_eq!(missing.metrics().active, 0);
}
#[test]
fn git_input_and_environment_are_explicit() {
    let dir = tempfile::tempdir().unwrap();
    let runner = GitRunner::new(crate::test_git::executable().into());
    let out = runner
        .run_with(
            dir.path(),
            &["hash-object".into(), "--stdin".into()],
            b"hello\n",
            &[],
            Duration::from_secs(1),
        )
        .unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, b"ce013625030ba8dba906f756967f9e9ca394464a\n");
    assert_eq!(
        runner
            .run_with(
                dir.path(),
                &[],
                &[],
                &[("GIT_CONFIG_COUNT".into(), "99".into())],
                Duration::from_secs(1)
            )
            .unwrap_err()
            .code,
        "invalid_environment"
    );
}
#[test]
fn streamed_output_and_managed_disk_budgets() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("fake-git");
    std::fs::write(
        &script,
        "#!/bin/sh\nwhile :; do printf xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx; done\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let runner = GitRunner::new(script.clone());
    let sink_path = dir.path().join("sink");
    let sink = std::fs::File::create(&sink_path).unwrap();
    assert_eq!(
        runner
            .run_to_file(dir.path(), &[], sink, 128)
            .unwrap_err()
            .code,
        "output_limit"
    );
    assert_eq!(std::fs::metadata(sink_path).unwrap().len(), 128);
    let storage = dir.path().join("storage");
    std::fs::create_dir(&storage).unwrap();
    std::fs::write(&script,"#!/bin/sh\nfor n in 1 2 3 4 5 6 7 8 9 10; do dd if=/dev/zero of=file$n bs=4096 count=1 2>/dev/null; done\n").unwrap();
    let runner = GitRunner::new(script.clone());
    assert_eq!(
        runner
            .run_with_disk_budget(&storage, &[], &storage, 8192)
            .unwrap_err()
            .code,
        "storage_limit"
    );
    assert_eq!(runner.metrics().active, 0);
}
#[test]
fn request_deadlines_nest_and_refuse_before_spawn() {
    use aq_git_core::git::{DeadlineScope, remaining_deadline};
    let dir = tempfile::tempdir().unwrap();
    let runner = GitRunner::new(crate::test_git::executable().into());
    assert!(remaining_deadline().is_none());
    {
        let _outer = DeadlineScope::new(Duration::ZERO);
        let _inner = DeadlineScope::new(Duration::from_secs(60));
        assert_eq!(remaining_deadline(), Some(Duration::ZERO));
        assert_eq!(
            runner
                .run(dir.path(), &["--version".into()])
                .unwrap_err()
                .code,
            "deadline_exceeded"
        );
        assert_eq!(runner.metrics().spawns, 0);
    }
    assert!(remaining_deadline().is_none());
    assert!(
        runner
            .run(dir.path(), &["--version".into()])
            .unwrap()
            .status
            .success()
    );
}
#[test]
fn coordinated_lock_waits_obey_deadlines_and_preserve_poison() {
    use aq_git_core::git::{
        DeadlineScope, lock_with_deadline, read_with_deadline, write_with_deadline,
    };
    let mutex = std::sync::Mutex::new(1);
    let held = mutex.lock().unwrap();
    {
        let _deadline = DeadlineScope::new(Duration::from_millis(2));
        assert_eq!(
            lock_with_deadline(&mutex).unwrap_err().code,
            "deadline_exceeded"
        );
    }
    drop(held);
    assert_eq!(*lock_with_deadline(&mutex).unwrap(), 1);
    let lock = std::sync::RwLock::new(2);
    let held = write_with_deadline(&lock).unwrap();
    {
        let _deadline = DeadlineScope::new(Duration::ZERO);
        assert_eq!(
            read_with_deadline(&lock).unwrap_err().code,
            "deadline_exceeded"
        );
    }
    drop(held);
    assert_eq!(*read_with_deadline(&lock).unwrap(), 2);
    let poisoned = std::sync::Arc::new(std::sync::Mutex::new(0));
    let copy = poisoned.clone();
    assert!(
        std::thread::spawn(move || {
            let _guard = copy.lock().unwrap();
            panic!("fixture poison")
        })
        .join()
        .is_err()
    );
    assert_eq!(
        lock_with_deadline(&poisoned).unwrap_err().code,
        "recovery_blocked"
    );
}
#[test]
fn memory_allocation_helper() {
    if std::env::var_os("AQ_GIT_ALLOCATION_HELPER").is_some() {
        let mut bytes = Vec::<u8>::new();
        assert!(
            bytes.try_reserve_exact(512 * 1024 * 1024).is_err(),
            "configured address-space ceiling must reject allocation"
        );
    }
}
#[test]
fn child_address_space_budget_rejects_large_allocation() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("fake-git");
    let test_binary = std::env::current_exe().unwrap();
    let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    std::fs::write(&script,format!("#!/bin/sh\nexport AQ_GIT_ALLOCATION_HELPER=1\nexec {} --exact memory_allocation_helper --test-threads 1\n",quote(test_binary.to_str().unwrap()))).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let limits = GitLimits {
        max_address_space_bytes: 128 * 1024 * 1024,
        ..GitLimits::default()
    };
    let runner = GitRunner::with_limits(script, limits);
    let output = runner.run(dir.path(), &[]).unwrap();
    assert!(
        output.status.success(),
        "allocation helper failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(runner.metrics().active, 0);
}
#[test]
fn executable_replacement_requires_fresh_runner_and_behavior_reprobe() {
    let temp = tempfile::tempdir().unwrap();
    let script = temp.path().join("git");
    std::fs::write(
        &script,
        crate::test_git::script("#!/bin/sh\n# initial installation\nexec @GIT@ \"$@\"\n"),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let runner = GitRunner::new(script.clone());
    assert!(
        runner
            .run(temp.path(), &["--version".into()])
            .unwrap()
            .status
            .success()
    );
    let replacement = temp.path().join("replacement");
    std::fs::write(
        &replacement,
        crate::test_git::script("#!/bin/sh\n# updated installation\nexec @GIT@ \"$@\"\n"),
    )
    .unwrap();
    std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::rename(replacement, &script).unwrap();
    let before = runner.metrics().spawns;
    let error = runner.run(temp.path(), &["--version".into()]).unwrap_err();
    assert_eq!(error.code, "unsupported_feature");
    assert!(error.message.contains("restart"));
    let metrics = runner.metrics();
    assert_eq!((metrics.spawns, metrics.active), (before, 0));
    let replacement_runner = GitRunner::new(script);
    let root = StateRoot::open(temp.path().join("state")).unwrap();
    let report = aq_git_core::git::capabilities::probe(
        &root,
        &replacement_runner,
        &uuid::Uuid::new_v4().to_string(),
    )
    .unwrap();
    assert_eq!(report["features"].as_array().unwrap().len(), 7);
    let missing = temp.path().join("initially-missing");
    let missing_runner = GitRunner::new(missing.clone());
    std::fs::write(&missing, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&missing, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        missing_runner.run(temp.path(), &[]).unwrap_err().code,
        "git_spawn"
    );
    assert_eq!(missing_runner.metrics().spawns, 0);
}

#[test]
fn event_driven_fallback_handles_bidirectional_pipe_pressure_and_timeout() {
    let temp = tempfile::tempdir().unwrap();
    let script = temp.path().join("fake-git");
    std::fs::write(&script,"#!/bin/sh\ndd if=/dev/zero bs=4096 count=32 2>/dev/null\ndd if=/dev/zero bs=4096 count=32 1>&2 2>/dev/null\ncat\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let runner = GitRunner::new(script.clone()).without_pidfd_for_testing();
    let input = vec![b'x'; 512 * 1024];
    let output = runner
        .run_with(temp.path(), &[], &input, &[], Duration::from_secs(3))
        .unwrap();
    assert!(output.status.success());
    let (zeros, echo) = output.stdout.split_at(128 * 1024);
    assert_eq!(zeros, vec![0; 128 * 1024]);
    assert_eq!(echo, input);
    assert_eq!(output.stderr, vec![0; 128 * 1024]);
    let metrics = runner.metrics();
    assert_eq!((metrics.waiter_fallback_runs, metrics.pidfd_runs), (1, 0));
    assert_eq!(metrics.active, 0);
    std::fs::write(&script, "#!/bin/sh\nexec sleep 30\n").unwrap();
    let runner = GitRunner::new(script).without_pidfd_for_testing();
    assert_eq!(
        runner
            .run_with(temp.path(), &[], &input, &[], Duration::from_millis(50))
            .unwrap_err()
            .code,
        "git_timeout"
    );
    assert_eq!(runner.metrics().waiter_fallback_runs, 1);
    assert_eq!(runner.metrics().active, 0);
}
#[test]
fn controlled_pack_profile_is_bounded() {
    let temp = tempfile::tempdir().unwrap();
    let runner = GitRunner::new(crate::test_git::executable().into());
    for (name, value) in [
        ("pack.threads", "2\n"),
        ("pack.windowMemory", "16m\n"),
        ("pack.deltaCacheSize", "16m\n"),
    ] {
        let output = runner
            .run(temp.path(), &["config".into(), "--get".into(), name.into()])
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, value.as_bytes());
    }
}

#[test]
fn repeated_runs_reap_children_and_join_fallback_threads_on_all_outcomes() {
    // Sibling tests spawn their own Git children and threads. Measure process-wide
    // counts in a separate copy of this test binary running only this fixture.
    const ISOLATED: &str = "AQ_GIT_RUNNER_LIFECYCLE_TEST";
    if std::env::var_os(ISOLATED).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "repeated_runs_reap_children_and_join_fallback_threads_on_all_outcomes",
            ])
            .env(ISOLATED, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "isolated runner lifecycle test failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let script = temp.path().join("git-fixture");
    std::fs::write(&script, "#!/bin/sh\nwhile [ \"${1-}\" = -c ]; do shift 2; done\ncase \"$1\" in ok) exit 0;; fail) exit 1;; output) while :; do printf xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx; done;; wait) exec sleep 30;; esac\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let threads = || std::fs::read_dir("/proc/self/task").unwrap().count();
    // This test thread spawns Git. Its children must be gone as soon as run returns.
    let owned_children = || std::fs::read_to_string("/proc/thread-self/children").unwrap();
    let (baseline_threads, baseline_children) = (threads(), owned_children());
    let assert_idle = |runner: &GitRunner| {
        assert_eq!(runner.metrics().active, 0);
        assert_eq!(owned_children(), baseline_children);
        // pthread_join can return before Linux removes the exited TID from procfs.
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        loop {
            let current = threads();
            if current == baseline_threads {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "threads did not return to baseline: {current} vs {baseline_threads}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    for fallback in [false, true] {
        let runner = GitRunner::with_limits(
            script.clone(),
            GitLimits {
                max_output_bytes: 64,
                timeout: Duration::from_secs(2),
                ..GitLimits::default()
            },
        );
        let runner = if fallback {
            runner.without_pidfd_for_testing()
        } else {
            runner
        };
        for _ in 0..30 {
            assert!(
                runner
                    .run(temp.path(), &["ok".into()])
                    .unwrap()
                    .status
                    .success()
            );
            assert!(
                !runner
                    .run(temp.path(), &["fail".into()])
                    .unwrap()
                    .status
                    .success()
            );
            assert_eq!(
                runner
                    .run(temp.path(), &["output".into()])
                    .unwrap_err()
                    .code,
                "output_limit"
            );
            {
                let _cancelled = aq_git_core::git::DeadlineScope::new(Duration::ZERO);
                assert_eq!(
                    runner.run(temp.path(), &["ok".into()]).unwrap_err().code,
                    "deadline_exceeded"
                );
            }
            assert_idle(&runner);
        }
        // Allow for scheduled-out preflight or spawn work. Check that the
        // deadline actually cleaned up a spawned child in each notification mode.
        let spawns_before_timeout = runner.metrics().spawns;
        assert_eq!(
            runner
                .run_with(
                    temp.path(),
                    &["wait".into()],
                    &[],
                    &[],
                    Duration::from_secs(1)
                )
                .unwrap_err()
                .code,
            "git_timeout"
        );
        let metrics = runner.metrics();
        assert_eq!(metrics.spawns, spawns_before_timeout + 1);
        if fallback {
            assert_eq!(metrics.waiter_fallback_runs, metrics.spawns);
        }
        assert_idle(&runner);
    }
}
#[test]
fn ref_writers_are_stopped_with_sigterm_and_reads_with_sigkill() {
    let dir = tempfile::tempdir().unwrap();
    let (lock, term) = (dir.path().join("ref.lock"), dir.path().join("got-term"));
    let script = dir.path().join("fake-git");
    // Takes a lock, then overruns the output limit; on SIGTERM it removes the lock as Git does.
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\ntrap 'rm -f {lock:?}; touch {term:?}; exit 143' TERM\ntouch {lock:?}\nhead -c 1000000 /dev/zero\nwhile :; do sleep 1; done\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let runner = GitRunner::with_limits(
        script,
        GitLimits {
            max_output_bytes: 1024,
            ..GitLimits::default()
        },
    );
    let error = runner
        .run(dir.path(), &["update-ref".into(), "--stdin".into()])
        .unwrap_err();
    assert_eq!(error.code, "output_limit");
    assert!(term.exists() && !lock.exists());
    std::fs::remove_file(&term).unwrap();
    let error = runner
        .run(dir.path(), &["cat-file".into(), "--batch".into()])
        .unwrap_err();
    assert_eq!(error.code, "output_limit");
    assert!(!term.exists() && lock.exists());
    assert_eq!(runner.metrics().active, 0);
}
#[test]
fn a_local_ref_update_runs_past_its_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let (started, release) = (dir.path().join("started"), dir.path().join("release"));
    let script = dir.path().join("fake-git");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\ntouch {started:?}\nwhile [ ! -e {release:?} ]; do sleep 0.01; done\nprintf updated\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let timeout = Duration::from_millis(50);
    let runner = GitRunner::new(script);
    let update = {
        let (runner, cwd) = (runner.clone(), dir.path().to_owned());
        std::thread::spawn(move || {
            runner.run_with(
                &cwd,
                &["update-ref".into(), "--stdin".into()],
                &[],
                &[],
                timeout,
            )
        })
    };
    while !started.exists() {
        std::thread::yield_now();
    }
    // The deadline was set before the spawn, so it has passed once this holds.
    let seen = std::time::Instant::now();
    while seen.elapsed() <= timeout {
        std::thread::yield_now();
    }
    std::fs::write(&release, "").unwrap();
    let output = update.join().unwrap().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"updated");
}
