# Operating aq-git

aq-git runs on Linux, Linux containers, and WSL2 using a Linux local filesystem. Install the Rust-built `aq-git` executable and `/usr/bin/git`, or select an administrator-controlled absolute executable with `--git-executable`. Use a filesystem with working advisory locks, atomic rename, and file/directory synchronization. NFS/SMB state roots and native Windows/macOS durability are unsupported. No AQ installation or remote account is needed for local operation.

Create a private state directory for one OS identity. Do not grant worker processes access to the runtime state, socket, shared pool, or credentials. Writable workspaces are separate directories. This trusted local interface does not isolate hostile processes sharing unrestricted OS credentials.

```sh
install -d -m 700 /path/to/aq-git-state
cargo build --release -p aq-git-cli
target/release/aq-git --state-dir /path/to/aq-git-state --json capabilities
```

Every normal direct invocation uses a lifecycle guard. The guard retains the root advisory lock, records an active incarnation before starting the engine, adopts descendants as a Linux subreaper, and terminates/reaps descendants before recording clean ownership. A second owner returns `state_busy`; use the existing service socket. Engine loss does not authorize replacement mutations while descendants remain. Guard loss leaves a durable fence that returns `recovery_blocked` even if the advisory lock becomes available.

Start the optional foreground service and use its Unix socket for repeated requests:

```sh
target/release/aq-git --state-dir /path/to/aq-git-state --listen /path/to/aq-git-state/runtime.sock serve
target/release/aq-git --socket /path/to/aq-git-state/runtime.sock --json capabilities
```

The wire format is versioned newline-delimited JSON. For operations with parameters, submit the complete envelope through standard input or `--input FILE`. Mutations require a fresh operation ID, repository ID, and expected binding generation. Reuse the same operation ID and identical payload after an interrupted response; changed mutation inputs require another ID. Terminal acknowledgements are historical records, not a fresh remote observation or renewed retention promise. Inspect current retention before using an old resource.

```sh
printf '%s\n' '{"protocol_version":1,"request_id":"example","operation":"capabilities","params":{}}' |
  target/release/aq-git --socket /path/to/aq-git-state/runtime.sock --json request
```

Registration initializes an empty managed pool without remote contact. An interrupted `repo.binding-update` keeps that repository’s admission fenced in the current owner until the exact transition is completed. Retry the same operation ID and identical payload, or restart the owner to finish its durable transition before admission. Unrelated repositories continue normally; rejected fresh mutations receive no journal intent. A proven failure before any transition intent was installed leaves the old binding authoritative. Central bindings may configure explicit allowed refs and publication targets; worker bindings carry no remote credentials. Synchronization is explicit. Exact OID reads never fetch. A failed refresh preserves the previous observation, and freshness requirements return a stale result rather than silently contacting a remote. Baseline repositories use complete SHA-1 history. Submodule checkout, shallow/partial history, custom checkout/merge attributes, and credential/signing workflows without an implemented profile must be refused for affected operations. Committed direct gitlinks are protected metadata: ordinary work cannot change them on any write path, and only an authorized `candidate.create` `pin_update` can move one (see the "Protected gitlinks" section of `api.md`). Consult actual `capabilities`; unsupported features do not become available through repository configuration.

`repo.retain_ref` (central bindings only) replaces the manual sequence `workspace.create`, `workspace.checkpoint` with `mode:"head"`, `workspace.retire` for keeping a remote branch head available: one idempotent mutation syncs the named allowed ref and pins its head. Callers poll it on an interval and keep the returned `retention_handle` for as long as they need the commit, then release it with `retention.release`; aq-git never releases earlier handles itself. The per-ref record of the last retained head lives in the state root under `repositories/<id>/retained-refs/`, and a released or binding-generation-stale handle is never reused.

A workspace is privately writable, but callers must stop writers before checkpoint/retirement and supply expected generation/HEAD. A checkpoint or transfer handle retains work independently of the workspace. Retire clean workspaces only after a retained checkpoint exists. Release handles explicitly using `retention.release` with `handle_id`, `expected_generation`, the inspected exact `refs`, and a reason. Live dependents block release. Explicitly releasing an independently pinned pending local creation durably cancels that creator before removing its pins, preventing a retry from recreating the resource. Publication uncertainty remains protected by its dependency and is never automatically abandoned.  Released tombstones and operation receipts remain; release does not erase history. Pool eviction is worker-only and requires expected storage generation, `reconstructible:true`, and a reason. It refuses active handles, workspaces, or unresolved operations. A new transfer can rehydrate an evicted pool; historical transfer replay cannot.

`serve` opens its sockets and builds a pending-import lookup from the operation journal in the background. The capabilities endpoint can respond while the scan runs. Transfer releases scan the journal until `pending_import_index_ready` is logged, after `pending_import_index_failed`, and in direct mode. Indexed releases verify candidates against durable operation records. The lookup is rebuilt on each service restart and requires no state migration.

Artifact export accepts `source`, `base`, `retention_handle`, `confirmed_prerequisites`, optional `reference_only`, and opaque `caller_correlation`. OIDs use `{"algorithm":"sha1","hex":"<full-40-character-oid>"}`. Confirmed prerequisites mean the receiver explicitly acknowledged retaining those histories. A reference-only export requires confirmation of the exact source. An export returns its artifact handle and independently retained transfer handle. Preserve the producing handle until transport/handoff policy permits release.

The trusted transport copies complete `manifest.json` and `objects.bundle` files from `state/artifacts/<export-operation-id>/` to the receiver's configured staging root at `state/artifacts/incoming/<new-UUID>/`. Reference-only manifests omit the bundle. The import request contains only `artifact_handle`; manifests cannot select paths, configuration, hooks, remotes, or destination branches. Never expose partial transport downloads as completed staged artifacts. Independent installations must use the same logical repository identity and binding generation.

Import checks identity, size, SHA-256, exact advertised transfer ref/source, actual prerequisites, object connectivity, base ancestry, and supported tree features in quarantine. It snapshots verified bytes before invoking Git. Acceptance pins the source in the receiving managed pool and persists a receipt containing receiver installation ID, transfer ID, manifest digest, source, and retention handle. A digest detects corruption, not producer authorization; authentication and attempt acceptance belong to the transport/caller. Missing prerequisites require a fuller bundle. Retrying the same transfer manifest returns historical acceptance and current retention state without recreating released pins.

Default artifact limits are 1 GiB compressed bundle bytes, 10 GiB additional managed storage, and 256 MiB disk reserve. An administrator can install `state/artifact_limits.json` while admission is stopped:

```json
{"max_bundle_bytes":1073741824,"max_expanded_bytes":10737418240,"disk_reserve_bytes":268435456}
```

Compressed output is streamed with an exact byte cap. Import monitors cumulative files during Git execution and applies inherited per-file size limits. Aggregate disk monitoring samples between Git execution steps and can temporarily overshoot while Git writes; it is not a hard filesystem quota. Quota failures cannot acknowledge a retention receipt. Use a filesystem-enforced quota when a strict aggregate disk ceiling is required. Quarantine is removed after normal success/rejection; a killed process can leave an operation-owned directory for replay/inspection. Transport staging and completed output artifacts require caller-managed bounded storage; deleting artifact files does not release source pins.

Import writes its pool pack through a private staging object directory (`objects/incoming-aq-<operation>` inside the pool) and links the finished pack into `objects/pack` only after Git succeeded. A Git child stopped at its deadline, or failing, leaves no `tmp_pack_*`/`tmp_idx_*`/`tmp_rev_*` file in the pool: the staging directory is removed before the request returns. `serve` also sweeps every pool on start and then periodically: it removes `objects/pack/tmp_pack_*`, `tmp_idx_*` and `tmp_rev_*` files older than the configured age that no running process holds open, plus staging directories of that age left by a crashed owner. Real packs (`pack-*`), loose objects and refs are never touched. Each sweep writes one JSON line (`"event":"temp_pack_sweep"`, with `files_removed`, `bytes_removed`, `files_kept_open`, `staging_directories_removed` and `errors`) to the service log on stderr. Defaults are a 15-minute interval and a 1-hour age; `state/temp_pack_sweep.json` overrides either field (both must be positive; an invalid file refuses `serve` startup):

```json
{"interval_secs":900,"max_age_secs":3600}
```

Git children have bounded concurrent admission, output, stdin, execution time, and Linux address space. The default address-space ceiling is 1 GiB per child, including persistent object readers; decompression that exceeds it fails without an acceptance receipt. Administrator overrides in `state/git_limits.json` use the fields reported in `capabilities.process_limits`; unspecified fields keep their defaults. For example:

```json
{"max_children":16,"max_address_space_bytes":1073741824,"max_output_bytes":16777216,"timeout":{"secs":300,"nanos":0}}
```

The admission limits are not in that file. The caller that owns the settings (aq-server, from its database) hands them over with `service.limits`; they apply at once, are kept in memory only, and are reported in `capabilities.limits.admission`. A field that is not given has its default, so a service that was never told, or was restarted, runs with the defaults until the caller sends its values again:

```json
{"max_child_waiters":64,"max_connections":64,"max_admitted_requests":64,"max_read_requests":32,
 "max_sync_requests":32,"max_mutation_requests":4,"max_heavy_operations":4}
```

The fields are, in order: callers queued for a Git child, socket connections, socket requests admitted at once, admitted reads, admitted `repo.sync`/ref-retention requests, admitted other mutations, and heavy Git work running at once (fetches, received pushes, `gc`, LFS hydration). 0 means no limit. A limit lowered below the work that already runs stops nothing; it admits again when enough of that work has ended.

Commands that write refs (`update-ref`, `fetch`, `gc`, `pack-refs`, and the Git HTTP `receive-pack`) are stopped with SIGTERM, so Git removes its own lock files. One that still runs after the configured Git `timeout` is killed with SIGKILL, and its ref locks are removed as soon as no other ref writer runs in that repository. A local `update-ref` has no execution deadline: its input is complete and it only writes local disk, so it runs until Git exits; the deadline still bounds its admission. Other commands keep the deadline and are killed at once. A ref lock that a dead writer left behind (`packed-refs.lock`, `packed-refs.new`, `HEAD.lock`, `refs/**/*.lock`) is removed at startup in every pool, and when a pool Git command fails on an existing file while no ref-writing child of this process runs in that pool; the command then runs once more. Each removal writes one JSON line (`"event":"stale_ref_lock_removed"`, with `trigger` and `path`) to the service log. A failing pool command's error carries the start of Git's stderr in `details.stderr`, so a lock that stays is named.

Every `repo.sync` pins the heads it observed under `refs/aq-git/observations/<observation-id>/`. The periodic `gc` pass deletes each such ref whose commit another observation ref still reaches, so one ref remains per distinct history (usually one per repository) and no observed object becomes unreachable. Observation records are kept; `lfs.fetch` and `repo.observation` use the record and the objects, not the ref. It deletes at most 1000 refs at a time and lets waiting work on the repository run in between. A pass that deletes refs logs `"event":"observation_refs_pruned"` with `repository_id` and `removed`; a failed one logs `"event":"observation_ref_prune_failed"` and is tried again by the next pass.

Request budgets further shorten the configured process ceiling. Ordinary subprocesses wait in a FIFO with at most `max_child_waiters` queued callers, within the service’s request admission bound. Queue time consumes the same request/command deadline; an expired waiter starts no Git child. Persistent-reader creation remains nonblocking, with idle readers capped below the process limit and transient readers used when only one child is allowed. The service uses four I/O workers; its advertised read, heavy-work, and output admission bounds remain separate. The owner snapshots the selected executable identity and checks it before every new Git child, including persistent-reader startup. Replacing that executable while the owner is live requires draining and restarting the owner; new spawns refuse until a fresh runner can perform the compatibility probes. Existing immutable cache hits do not add executable-stat checks.  Request deadlines constrain commands and persistent object reads. The managed pack profile fixes `pack.threads=2`, `pack.windowMemory=16m`, and `pack.deltaCacheSize=16m`, keeping pack work within the unchanged address-space ceiling. The local execution profile clears inherited Git/environment injection, disables prompting, user/global configuration, replacement refs, hooks, automatic maintenance, and executable external protocols, and requests object/reference fsync. Public errors do not include authenticated URLs or helper stderr. Remote credential profiles beyond the implemented feature set must not be assumed available.

After a guard crash, stop the old execution environment and all descendants through a trusted operator/runtime mechanism. Preserve the active incarnation record and diagnostics. Clear only that exact incarnation with `recovery clear-fence`, an explicit reason, and cleanup evidence; this is an audited local attestation. Do not infer cleanup from a missing PID or delete `owner.lock`/incarnation files. Local process cleanup never proves that an already dispatched remote push had no effect. Inspect the command's documented input envelope and retain the audit operation ID.

Completing or replaying an older publication receipt releases only that operation’s own destination hold. A successor publication’s hold and generation remain unchanged, including when an old terminal journal acknowledgement is recovered. Historical replay does not establish current target availability.

An indeterminate publication is never automatically pushed again. Reconcile through a read-only authoritative remote observation. Current absence or return to the old revision cannot prove a timed-out push never applied. Preserve candidate dependencies and journal evidence until an explicit reconciliation/resolution permits further target mutations. Historical acknowledgements remain historical even after external rewrites.

Stop admission and shut down the owner before backups, upgrades, or restores. Back up bindings, journal, incarnation evidence, retention records/refs, retained Git objects, workspaces, and artifacts required by transport policy together. Derived query caches may be discarded. Journal deletion loses idempotency and is not cache clearing. Unknown future state formats refuse startup; never install an older binary on an unsupported format. Restore into an isolated root, inspect ownership evidence, object connectivity, exact retention refs, and unresolved operations before permitting writes.

`doctor` and `maintenance` expose implemented local checks. The rolling operation journal and policy-driven Git object pruning remain planned. The repository service provides explicit LFS collection through `maintenance` with `{"kind":"lfs"}`. It clears staging for terminal imports first and removes only unreferenced LFS objects. Pending imports, active or releasing retention handles, and visible task and try refs with covering receipts protect their objects. Do not run arbitrary pruning, replace managed refs, or edit pool configuration externally. SIGKILL tests demonstrate process-crash ordering. Host power-loss durability requires a separate VM/filesystem crash rehearsal and is not established by these tests. Performance and hosted compatibility require separate evidence; passing local correctness tests does not establish either.

Capture an LFS backup with its own `artifact.export` handle for the required base and exact revision. Keep that handle active through backup verification and for as long as the backup depends on this store. Retain the Git bundle and all verified bytes from its range together. Release of another consumer leaves the backup's bytes available. Release the backup handle once its retention obligation ends. Collection and backup capture share repository coordination. Startup discards unfinished upload scratch files while preserving completed staging and retained objects.

## Local release manifests and upgrades

Generate a development manifest for an existing binary without committing or publishing anything:

```sh
mkdir -p .local
scripts/release-manifest --binary target/release/aq-git --output .local/release-manifest.json
```

The manifest records the executable's SHA-256/size, workspace version, selected Rust toolchain, Git requirement and observed version, independent protocol/state/artifact/merge versions, and supported Linux/local-filesystem profile. Source identity is a SHA-256 over the actual sorted file inventory, including nonignored untracked implementation files, file modes and symlink targets. `HEAD` is recorded separately and is never substituted for current source. A checkout before its first commit is explicitly `unversioned`; modified or untracked source is `dirty`. `--require-clean` refuses both states. Ignored files and Git metadata are excluded and the policy is recorded. Stop edits before generation; the script rejects detected concurrent changes but does not claim an atomic filesystem snapshot.

Every generated manifest is `development_not_certified`. Hashing an existing binary and the current source independently does not prove that binary was built from that snapshot; `binary_source_binding.status` remains `not_attested`. Keep build logs, exact toolchain/configuration, test evidence and source snapshot with any candidate installation. The script does not build, package, publish, sign, install, or certify an artifact. Put output outside the source tree or in an ignored directory to avoid a self-referential source hash. Source inventory hashes and executable hashes can be compared between local copies; preserve the full manifest with the candidate binary.

CI builds the Linux x86-64 release bundle in the pinned Rust 1.96.1 Bookworm image. A separate Debian 12 Bookworm runtime hosts verification, using glibc 2.36 and the Git 2.56.0 and Git LFS 3.6.1 clients installed from checksum-verified inputs. Run the following commands from a clean checkout of the exact revision on an x86-64 Docker host.

```bash
set -euo pipefail
commit="$(git rev-parse HEAD)"
bundle_dir="$(mktemp -d)"
for stage in builder runtime; do
  docker build --platform linux/amd64 --target "$stage" --tag "aq-git-release-$stage" \
    --file .github/release-bookworm.Dockerfile .github/actions/setup-git-clients
done
docker run --rm --user "$(id -u):$(id -g)" --env CARGO_HOME=/tmp/aq-cargo \
  --mount "type=bind,src=$PWD,dst=/source,readonly" \
  --mount "type=bind,src=$bundle_dir,dst=/release" \
  aq-git-release-builder python3 /source/scripts/release-bundle build \
  --source-dir /source --output-dir /release --expected-commit "$commit" \
  --target x86_64-unknown-linux-gnu --require-pinned-clients \
  --git-executable /usr/local/bin/git --git-lfs-executable /usr/local/bin/git-lfs
(cd "$bundle_dir" && sha256sum -c SHA256SUMS && sha256sum -c ./*.sha256)

run_bookworm() {
  docker run --rm --network none --read-only --tmpfs /tmp:rw,exec,mode=1777,size=12g \
    --user "$(id -u):$(id -g)" \
    --mount "type=bind,src=$PWD,dst=/source,readonly" \
    --mount "type=bind,src=$bundle_dir,dst=/release,readonly" \
    aq-git-release-runtime python3 "$@"
}
run_bookworm /source/scripts/release-bundle verify --bundle-dir /release \
  --expected-commit "$commit" --require-bookworm --run-live-scenarios \
  --git-executable /usr/local/bin/git --git-lfs-executable /usr/local/bin/git-lfs
run_bookworm /source/scripts/check-m8-source-exchange \
  --binary "/release/aq-git-${commit}-linux-x86_64" --revision "$commit" \
  --git /usr/local/bin/git --git-lfs /usr/local/bin/git-lfs
```

`scripts/release-bundle build` clones a clean detached checkout of `HEAD`, produces the deterministic `aq-git-<commit>-source.tar.gz` (`git archive | gzip -n`), builds the locked Linux executable with `CARGO_INCREMENTAL=0`, records pre/post-build clean source inventory hashes and `Cargo.lock` inventory alongside `scripts/release-manifest --require-clean`, validates exact protocol examples and live CLI capabilities/scenarios, and writes `SHA256SUMS`, per-asset `.sha256` sidecars, `aq-git-<commit>-capabilities.json`, `aq-git-<commit>-build-record.json`, and sanitized `verification-summary.json`. `scripts/release-bundle verify` rejects moving tags, hash-only manifests, missing capabilities, stale or mismatched files, and corrupt archives.

The runtime launches the checked, read-only bundle executable directly with Bookworm's dynamic loader. The ordinary Git, gitlink, LFS and combined checkout scenarios and the M8 source exchange all exercise that packaged file. CI keeps `image-verification.json` (revision, binary checksum, runtime, client probe and scenario results) and `m8-source-exchange.jsonl` in `aq-git-verification-<commit>`. The workflow runs the Ubuntu correctness suite and the Bookworm release checks on pull requests. Publication of `aq-git-release-<commit>` requires both jobs to pass on a push to protected `main`.

Run `python3 -m unittest discover -s scripts -p 'test_release_bundle.py'` for local verifier tests, including rejection of substituted bytes and a binary requiring an unavailable glibc symbol version. The hosted workflow supplies evidence for the pinned build and packaged runtime fixtures.

For replacement or rollback, first stop new caller admission, drain or explicitly classify active operations, terminate/reap owned Git/helper descendants, and stop the service owner before replacing its executable. Preserve any active-incarnation fence and unresolved publication evidence. Take a consistent backup of bindings, journals, retention records/refs, retained objects, workspaces and required artifacts before changing versions. Inspect the candidate's format support and capability/behavior probes against an isolated restored copy before reopening writes. Unknown future state formats must refuse startup; a lower version number is never permission to migrate or delete records.

Rollback requires an older binary that explicitly supports every persisted format and in-flight operation/profile involved. Restore a compatible consistent backup into an isolated root when that cannot be established; never point an unsupported older binary at upgraded state, erase operation IDs, or clear an ownership fence to force startup. Local rollback cannot undo a remote publication. Reconcile indeterminate pushes separately, and retain historical acknowledgements even if a destination later moves. Upgrade/rollback rehearsals, previous-compatible-client checks after the first release, hosted behavior, power-loss durability and full performance acceptance remain release gates rather than properties granted by a checksum.

## Remote credential profiles

Provision `credential_profiles.json` in the private state root, or pass `--credential-profiles /absolute/path.json` to `serve` and direct commands to load an operator-held file such as a read-only vault mount, before selecting a name in a central repository binding. When the flag is given, the state-root file is ignored. The file is read on every authenticated call, so a replaced file takes effect without a restart. It must be a regular file owned by the service identity or root that group and others cannot write. This is administrator configuration, not a remote API for storing or rotating secrets. The file maps names to profiles containing paths only:

```json
{
  "github-deploy": {
    "kind": "ssh_deploy_key",
    "remote_url": "ssh://git@github.com/example/project.git",
    "private_key_path": "/private/aq-git/project-deploy-key",
    "known_hosts_path": "/private/aq-git/github-known-hosts"
  },
  "github-token": {
    "kind": "https_token",
    "remote_url": "https://github.com/example/project.git",
    "token_path": "/private/aq-git/project-token"
  }
}
```

The URL must exactly match the binding. HTTPS token URLs cannot contain query strings or fragments. Credential paths must be absolute regular files owned by the service identity, with no final symlink. Private keys and token files must have no group/other permissions (for example `0600`); pinned known-hosts files must not be writable by group/others and may be owned by the service identity or root. Keep parent directories administrator controlled. The runtime validates files at invocation time. Drain active operations before replacing SSH files. An HTTPS refresher can atomically replace the token file at the same path during service operation. Bindings record the selected profile name, and credential material stays out of journals, bindings, workspaces and artifacts.

SSH uses OpenSSH at `/usr/bin/ssh`, an explicit deploy key, `IdentitiesOnly`, no agent, no inherited SSH configuration, batch authentication and strict pinned host verification. Provision the known-hosts entry from an independently verified host key; there is no trust-on-first-use or host-key update fallback. Keys requiring an interactive passphrase are unsupported. The host entry must match the remote hostname and optional nondefault port.

HTTPS reads a one-line printable token (an optional final LF is allowed) from its private file. Each Git invocation snapshots the validated token in memory for the scoped credential helper. Later invocations pick up the current file without restarting aq-git. The helper returns `x-access-token` and the token only for credential `get` for the configured HTTPS host and repository path. User/global helpers, interactive prompts, inherited Git tracing and HTTP redirects are disabled. Normal TLS verification remains enabled. Token permissions and branch protection on GitHub remain administrator responsibilities. The [central GitHub App rollout](../deploy/github-app/README.md) uses this profile with a host-side installation token refresher.

Both transports apply to advertisement, fetch, push and reconciliation. New branches use the explicit absent-ref lease documented in [the API](api.md#remote-authentication-and-branch-creation). A failed authentication or host-key check returns `remote_auth_failed`; a dispatched publication remains fenced until reconciliation or explicit resolution. Never interpret a credential error as permission to resend a pending push.

## Verifying rejection classification

`publication_rejection_classification_v1` (see [API](api.md)) is verified in two separate steps. Source tests: `cargo test -p aq-git-core --test publication rejection` exercises exact-target matching, ambiguity, sanitization, old-record replay and non-redispatch against canned porcelain output. Deployed capability: only the running service's own `capabilities` response (`capability_tokens` contains the token, `publication.rejection_classes` lists the closed set) shows that it is enabled; a passing source test, a merged change or an image tag does not. A historical `remote_rejected` result without `rejection_class` was never classified, and its cause cannot be inferred later; do not redispatch a publication to obtain one.

## Process health and supervisor alerts

`service.health` runs a Git spawn probe with a two-second budget (also bounded by
its request deadline). It returns `status`, `git_error_code`, and `process`:
visible process count, total visible threads, engine threads, cgroup
`pids_current` and `pids_limit`, and `warning_percent` (80). Threads and zombies
consume cgroup PID slots; visible process count alone cannot diagnose exhaustion.
`pids_limit: null` means unlimited when `pids_current` is available; missing
cgroup telemetry yields `unknown`, never an invented 512 limit. The same process
snapshot is included in `service.metrics` without a spawn probe.

The foreground server samples health every 30 seconds on a separate monitor
thread, independent of socket admission and Tokio's blocking executor. At 80%
PID usage it logs `service_health` warnings. After 60 continuous seconds of
warning, unhealthy, or unknown status it emits `service_health_alert` with
`severity: critical` and `attention_required: true`; it repeats every five
minutes until recovery. A successful spawn alone does not clear task pressure.
Recovery emits `service_health_recovered`. The first alert occurs on the first
sample at or after 60 seconds; probe duration can add sampling delay.

Set `AQ_GIT_ALERT_SOCKET` to a supervisor-owned Unix datagram socket, mounted
inside the container, to deliver these JSON alert/recovery events directly to
the supervisor's attention/notification receiver. Sends are nonblocking and do
not create subprocesses. Delivery failure emits
`service_health_alert_delivery_failed` and retries on the next alert interval.
Always route critical `service_health_alert` stderr events to the operator's
notification system as well. The default is structured stderr; this repository
cannot provision or attest the external pager or its routing. Test the receiver
and paging route during deployment; a container health label alone does not
notify anyone.

The lifecycle guard reaps adopted helpers continuously while preserving the
engine PID for signal forwarding, then terminates/reaps remaining descendants
on shutdown. The GitHub App Compose overlay also enables `init: true` for
orphans after guard death. An init process alone cannot fix zombies retained by
a live subreaper. Tokio's blocking executor is capped at 64 threads and releases
idle threads after one second; cancellation retains admission permits until
synchronous work actually finishes. Accepted mutations still complete or reach
their execution deadline when the client disconnects.

`repo.retain_commit` retains an exact direct child revision using the trusted
repository binding. Supply `repository_identity`, `commit` (a typed SHA-1 OID),
and exactly one of `ref` or `retention_handle`, together with the repository ID,
expected binding generation and operation ID in the envelope. An allowed central
branch is synchronized through the existing authenticated transport; the commit
must be reachable from that observed head. Alternatively a live handle in the
same repository and generation must cover the commit by ancestry. No arbitrary
OID fetch, declaration URL lookup, recursive initialization or update hook runs.
A historical commit outside those authorized histories needs an existing retained
handle; its presence as an unrelated loose object is insufficient.

The result keeps `repository_id`, `repository_identity`, `binding_generation`,
`commit` and `retention_handle` together. The handle is the operation ID and
retains that exact commit after connectivity and feature checks. Nested gitlinks
are unsupported. Each consumer receives an independently releasable handle over
shared child objects; a source handle can be released after the new pin succeeds.
A retry replays its frozen receipt, and `resource_status` separately reports the
current handle state. Use existing `retention.release` preconditions and operation
IDs for idempotent release. Export uses existing `artifact.export` with
`source == base == commit`, the returned handle, and no prerequisites for a cold
receiver. The existing manifest binds the child identity and generation. Import
into a worker binding for that child, then create the workspace at that exact
commit. A parent bundle contains only the gitlink and cannot restore child bytes.

Wrong identity or generation returns `binding_conflict`; a source handle for
another repository returns `retention_conflict`; absent or uncovered commits and
incomplete object closure return `object_unavailable`. Missing or released source
handles return `retention_not_found` or `retention_released`. Disallowed refs and
ambiguous source parameters return `invalid_request`. Transport errors retain the
existing `remote_unavailable` / `remote_auth_failed` classification. Error text
contains no declared URL. The server separately authorizes each child binding
and associates the sibling with its parent identity, parent commit, metadata blob,
literal destination and gitlink OID; declarations supply no authority. Parent
lifetime tracking and multi-service orchestration remain server responsibilities.

Disposable core artifact fixtures and the CLI trusted-socket scenario cover a
cold child restoration at A after main advances to B and the upstream disappears.
They run in `scripts/check-all` in the existing test binaries; no hosted service
or container is needed for these Git primitives.
