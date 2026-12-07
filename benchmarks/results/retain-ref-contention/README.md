# Retain-ref contention measurements

The baseline is `2312441cb5026acc1511b07688a7809fd4177f83`. The workload calls `RepositoryService::execute` with distinct `repo.retain_ref` operation IDs against a local file remote. Each trial starts with a fresh repository, a seeded 1,001-file tree and an established pin. The advancing cases push one additional commit before the timed call. The concurrent cases pause a real same-repository `workspace.create` at its first connectivity check after it acquires the mutation lock. The fixture opens the gate 300 ms after starting the timed retain request, and workspace allocation then runs to completion. Controls run the retain request alone. Each build ran five trials in each of the four cases.

The runs used the test profile on Linux 6.18.58.1 WSL2, with an Intel i7-6700K, a two-CPU cgroup quota, a 6 GiB cgroup memory limit and temporary repositories on overlayfs. The fixture warms the pool and filesystem cache by syncing and pinning before each sample. Git was 2.56.0 and Rust was 1.96.1. The sandbox Git executable lives at `/opt/git/bin/git`, so the runs temporarily substituted that path for the fixture and service defaults of `/usr/bin/git`. The first attempt exited before measurement because `/usr/bin/git` was absent.

## Results

Medians in milliseconds from the final implementation and the baseline repeat run immediately afterward. The [operation-correlated samples](samples.csv) include these runs, the original baseline and the intermediate implementation. Each of the four 1,001-file runs returned the expected head and handle relationship in all 20 trials.

| Build | Head | Workspace contention | Advertise to sync return | Post-sync setup | Mutation wait | Lock to permit | Reuse or pin | Finish to return | Sync completion to return | Advertisement to return |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Baseline repeat | Unchanged | Control | 63.0 | 0.05 | 0.01 | 0.01 | 11.2 | 7.1 | 46.7 | 84.8 |
| Revised | Unchanged | Control | 71.9 | 0.16 | — | — | 15.0 | 10.9 | 56.5 | 97.3 |
| Baseline repeat | Unchanged | Competing | 64.2 | 0.05 | 425.1 | 0.03 | 13.4 | 7.1 | 470.1 | 507.5 |
| Revised | Unchanged | Competing | 74.4 | 0.16 | — | — | 15.3 | 7.3 | 54.2 | 97.1 |
| Baseline repeat | Advancing | Control | 93.5 | 0.06 | 0.02 | 0.02 | 43.1 | 7.6 | 76.0 | 143.2 |
| Revised | Advancing | Control | 102.3 | 0.28 | 0.02 | 0.11 | 48.9 | 7.2 | 88.2 | 160.8 |
| Baseline repeat | Advancing | Competing | 93.5 | 0.05 | 395.7 | 0.04 | 46.4 | 6.8 | 478.2 | 553.0 |
| Revised | Advancing | Competing | 107.4 | 0.23 | 398.3 | 0.21 | 52.3 | 8.2 | 493.1 | 579.5 |

Post-sync setup ends at the mutation wait or at the start of reuse verification when the request bypasses the lock. On the revised new-pin path, lock-to-permit includes reacquiring the lifecycle lease, checking the binding and rechecking reuse eligibility. Reuse or pin ends when the retention code has the successful answer. Finish-to-return includes journal completion and response construction. Each column is an independent median.

The unchanged-head concurrent median fell 81%. The baseline spent 425 ms waiting for repository mutation coordination and 0.03 ms reaching heavy admission after the lock. The revised reuse path verifies the exact ref and commit before atomically rechecking the pin state and binding generation against release. Advancing requests still queue for mutation coordination and harden the newly pinned objects. The revised advancing cohorts and uncontended reuse had slightly higher measured medians than the baseline repeat.

The [correctness suite](../../../crates/aq-git-core/tests/workspace/retained_refs.rs) covers reuse during a held mutation lock and a full heavy budget, release during verification, an active record with a missing Git ref, a shared observation surviving a deadline, and replay of a recorded advertisement aged beyond 30 seconds. The measured queue is inside Git's service code. Attribution for Marketplace operation `3651c2ca-c5dd-463f-8f6e-4dd76d58b8da` remains open because the sandbox has no production stage trace and the test uses a file remote and in-process calls.

## Reproduce

Run the [ignored workspace test](../../../crates/aq-git-core/tests/workspace/retained_refs.rs) on the revised source and again with the same test module copied into a checkout of the baseline. Use a private target directory for each checkout.

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=1 cargo test -p aq-git-core --test workspace retain_ref_contention_timings -- --ignored --nocapture
```

The test prints the operation ID, competing workspace ID, elapsed request time, durable sync completion time, returned observation time and response return time. For the stage breakdown, use temporary microsecond probes of the form `eprintln!("retain_stage operation={op} stage={stage} at_us={}", chrono::Utc::now().timestamp_micros())` at these boundaries and join the output with the test's `retain_trial` rows by operation ID.

| Stage | Probe placement |
| --- | --- |
| Advertisement | In `Sync::run`, immediately after `advertise()` succeeds (after capturing `advertised_at_ms` on revised source), using the sync operation ID. |
| Sync return | Immediately after the successful `sync_shared` or `sync_for_retention` call in the retain operation. |
| Mutation wait | Immediately before and after `lock_with_deadline` on `mutation_locks`. |
| Heavy admission | Immediately after the pin-phase `heavy_budget.acquire()`. |
| Reuse or pin | Before the first `reuse_retained_head` state read on revised source, and immediately before returning the successful reuse or pin answer in both builds. |

Use the response timestamp from the test to include journal completion and response construction. Age from sync completion uses the persisted `completed_at_ms` on both builds. Age from advertisement uses the probe in both builds, regardless of the timestamp returned on the wire. The old response uses sync completion and the new response uses advertisement completion. Incomplete legacy syncs that lack an advertisement timestamp use the recorded sync start as a conservative bound.

## Preliminary runs

An initial one-file baseline measured 420 ms from advertisement to return under unchanged-head contention, including 336 ms at the mutation lock. The first 1,001-file baseline increased those medians to 925 ms and 622 ms. An intermediate implementation that journaled all observations, including those already durable in their own sync records, measured 345 ms under the same contention. It added 23 ms median after sync returned and before the first reuse check. A separate journal entry is now needed only when a retain request shares another operation's sync result. The final implementation and a baseline repeat ran on the same fixture to show variation across runs.
