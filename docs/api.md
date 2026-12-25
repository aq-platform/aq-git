# aq-git protocol v1

The executable accepts the same request envelope directly or over a private Unix socket. Read `capabilities` before selecting operations. The operation list describes this build; unsupported operations return `unsupported_feature`. Protocol, state, artifact and merge-profile versions are independent. Performance acceptance remains unmeasured until the benchmark gate passes.

```sh
cargo build --release
# Direct invocation owns the state root exclusively.
target/release/aq-git --state-dir /absolute/state capabilities --json
# A service is started explicitly and owns the same root for its lifetime.
target/release/aq-git --state-dir /absolute/state --listen /absolute/aq-git.sock serve
# A thin client never starts a daemon implicitly.
target/release/aq-git --socket /absolute/aq-git.sock --input request.json request --json
```

Commands can also name their operation: `repo register`, `workspace checkpoint`, `candidate create`, `operation reconcile`. `--input FILE` contains a complete request envelope, including a matching operation; `--input -` reads stdin. `request` reads stdin by default. `--json` writes response envelopes to stdout; the default human mode prints named result fields and useful next commands. Diagnostic text goes to stderr. Exit codes are 0 for success (including false ancestry and a candidate conflict result), 2 for invalid input/protocol/configuration, 3 for domain or precondition refusal, 4 for temporary resource/availability failure, 5 for indeterminate mutations, and 1 for unexpected internal failure. `--json` also renders startup failures as response envelopes. `--git-executable /absolute/path` selects a trusted administrator-controlled executable, and is excluded from request parameters.

A request is one JSON object followed by a newline:

```json
{"protocol_version":1,"request_id":"query-42","operation":"contains","repository_id":"11111111-1111-4111-8111-111111111111","params":{"ancestor":{"algorithm":"sha1","hex":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},"descendant":{"algorithm":"sha1","hex":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}}
```

Envelope fields are `protocol_version`, `request_id`, `operation`, optional `repository_id`, `operation_id`, `expected_binding_generation`, `params` (default `{}`), and optional positive `deadline_ms`. Unknown envelope fields and unknown mutation parameters are refused. IDs are canonical lowercase hyphenated UUIDs, except request IDs, which are caller strings of 1–128 characters without control characters. Object IDs require `{algorithm:"sha1",hex:"<40 lowercase hex digits>"}`. Full refs are validated independently of binding allowlists. No shell fragments, revision expressions, arbitrary Git flags, remote URL overrides or credentials are accepted as operation inputs.

Repository mutations require an operation UUID and expected binding generation; registration uses zero for local absence. Read requests may specify a generation to reject stale bindings. Root capability/service/recovery requests omit repository fields. Mutations use durable operation identities across the entire installation. Exact retries keep the same operation ID and payload; changed payloads return `idempotency_conflict`. Request IDs and deadlines can change on retry.

Responses contain `protocol_version`, `request_id`, `ok`, and exactly one of `result` or `error`. Mutation responses include `operation_id` and journal `operation_state` where available. `resource_status` contains separately timestamped current local retention evidence; historical result receipts remain unchanged. Error objects contain stable `code`, concise `message`, structured `details`, and `retry` (`safe_same_operation`, `refresh_inputs`, `reconcile_first`, or `manual`). False ancestry is an ordinary successful result. Clients reject unsupported response versions and contradictory success/error envelopes. An explicit null success result is valid; a missing result is not. Present operation IDs must match the request, while a pre-dispatch failure may omit one. For a malformed or incompatible mutation reply, the CLI preserves the caller’s operation ID and reports its outcome as unknown rather than assuming no write occurred.

| Operation | Parameters |
| --- | --- |
| `capabilities`, `service.metrics`, `service.health`, `doctor` | `{}`; no implicit remote access |
| `service.limits` | `{max_child_waiters?,max_connections?,max_admitted_requests?,max_read_requests?,max_sync_requests?,max_mutation_requests?,max_heavy_operations?}`; nonnegative integers, 0 means no limit. Replaces all admission limits; an omitted field gets its default. Returns the complete set now in force, which `capabilities.limits.admission` also reports. Not journaled and not stored: repeat it after the service restarts. Takes no repository or operation ID |
| `repo.register` | `{binding:{identity,mode,binding_generation?,object_format?,allowed_refs?,allowed_targets?,allowed_target_prefixes?,remote_url?,credential_profile?,allow_file_transport?,feature_profile?}}`; the flat binding form is also accepted |
| `repo.show` | `{}` |
| `repo.binding-update` | `{binding:<complete replacement including repository_id>,reason}`; drained transition with live-resource blockers |
| `repo.sync` | `{refs?:[full_ref]}`; explicit remote synchronization |
| `repo.retain_ref` | `{ref:"refs/heads/<name>"}`. Central-mode mutation that syncs one ref from `allowed_refs` and returns `{ref,head:{algorithm,hex},retention_handle,synced_at_ms}` for the exact observed commit. `synced_at_ms` records when the remote advertisement completed and stays fixed on replay. Every successful answer also carries current ownership evidence in `resource_status.retained_ref`: `{replayed,current,synced_at_ms}`. `replayed` is true when the answer is the journaled result of an already completed operation ID, and false when this request completed the operation (a retried pending operation keeps the observation it saved before the interruption). `current` is true when the answer's handle still holds the ref's last retained head and its pin verifies in the pool. Only then is `synced_at_ms` set (otherwise null): it is the latest verified advertisement time of that head, which a later retain of the unchanged ref under a new operation ID may have moved past the frozen `result.synced_at_ms`. A replay never contacts the remote; to refresh ownership with a new observation, call again with a new operation ID. A live pin for the last retained head is reused when its head and binding generation match. A new pin uses the operation ID as its handle, with resource `retained_ref` and private ref `refs/aq-git/retained/<operation_id>`. Earlier pins stay active until `retention.release`. A failed sync preserves the previous retained observation. Refusals include `invalid_request` (invalid or disallowed branch ref or unknown parameter), `unsupported_feature` (worker binding), and `object_unavailable` (ref absent from the advertisement). Sync and remote failures keep their `repo.sync` codes. |
| `repo.observation` | `{refs?:[full_ref],max_age_ms?:integer}`; stale observations never trigger a fetch |
| `inspect`, `tree` | `{oid}`; tree additionally accepts `limit`, `recursive`, or literal `entry` with `limit:1` (see below) |
| `diff` | `{base,target,limit?}`; exact typed OIDs |
| `diff.patch` | `{base,target,max_bytes?}`; exact typed commit OIDs of the repository's retained pool, and an optional byte ceiling from 1 to 4194304 (the default and maximum). Read-only and uncached; see below |
| `diff.patch.paths` | `{base,target,paths,selection_sha256,max_bytes?}`; exact typed commits and a complete set of literal file paths. Requires `repository_id` and a positive `expected_binding_generation` in the envelope. See below |
| `blob` | `{commit,path,max_bytes}`; the repository is the envelope's `repository_id`. An exact typed commit OID, a repository-relative file path, and a required byte ceiling from 1 to 1048576. Read-only and uncached; see below |
| `lfs.probe` | `{}`. Reports the versions of the selected Git and official Git LFS executables and verifies strict pointer parsing |
| `lfs.fetch` | `{commit,inventory_sha256,source}`. Verifies the exact inventory in the central repository and hydrates missing assets from an authorized upstream observation or verifies existing local custody |
| `lfs.read` | `{commit,inventory_sha256,source,sha256,size?,attempt_id?}`. Verifies and streams one authorized object from central custody over the trusted Unix socket. An attempt-scoped read requires a retained source and explicit size |
| `lfs.inventory` | `{commit}`; exact typed commit OID. Requires `repository_id` and a positive `expected_binding_generation` in the envelope. Returns deterministic per-revision LFS pointer entries and unique object totals without smudging or contacting any remote; see below |
| `contains` | `{ancestor,descendant}`; exact typed commit OIDs |
| `query.batch` | `{items:[{operation,params}]}`; up to 100 independent immutable queries |
| `workspace.create` | `{base}` |
| `workspace.inspect` | `{workspace_id}` |
| `workspace.checkpoint` | `{workspace_id,expected_generation,expected_head,quiescent:true,mode?:"head"|"all",commit?:{name,email,message,author?:{name,email}}}`. Mode `all` requires explicit commit metadata. |
| `workspace.retire` | `{workspace_id,expected_generation,expected_head,quiescent:true}`; clean retained checkpoint required |
| `workspace.snapshot` | `{workspace_id,expected_generation,expected_head,quiescent:true}`; writes `ROOT/artifacts/<artifact_handle>/snapshot.bundle` (ref `refs/aq-git/snapshot`, prerequisite = workspace base) holding tracked edits plus untracked non-ignored files, and returns `{artifact_handle,bundle,base,head,snapshot,tree,prerequisites,bundle_size,bundle_sha256}`. HEAD, index and refs are untouched. The commit identity/date/message are fixed and packing is single-threaded, so an unchanged tree on unchanged object storage yields the same digest. Unsupported tree content (submodules, `.gitattributes`) is refused |
| `artifact.export` | `{source,base,retention_handle,confirmed_prerequisites?:[OID],reference_only?:bool,caller_correlation?:value}` |
| `artifact.import` | `{artifact_handle}` for a staged manifest and bundle. The source exchange also supplies `attempt_id`, `base`, `source`, `task_ref` and optional `try_ref` |
| `candidate.create` | `{base,sources:[{oid,retention_handle}],commit:{name,email,message},merge_profile?:"git-ort-v1",supersedes?:UUID,pin_update?:{...}}`; up to 64 frozen ordered sources; `pin_update` is the one authorized submodule pin transition described under "Protected gitlinks" |
| `candidate.show` | `{candidate_id}`; returns ready/conflicted state and frozen evidence |
| `publish` | `{candidate_id,target,expected_old,update?:"fast_forward"|"replace"}`; ready retained candidate, configured central branch or prefix-scoped branch, explicit typed old OID (forty zeroes requires an absent branch); `replace` only for prefix-scoped branches |
| `ref.delete` | `{ref,expected_old:OID|null,remote:bool}`; central mode only. Deletes a branch under an `allowed_target_prefixes` namespace after its pull request merges or closes, or (locally only, `remote:false`) a try ref `refs/heads/aq-try/<attempt-id>`; exact `allowed_targets` and `allowed_refs` are refused with `unsupported_feature` before any Git runs |
| `operation.show` | `{target_operation_id}` |
| `operation.reconcile` | `{target_operation_id,expected_generation}`; new command operation UUID, explicit remote observation, no push |
| `operation.resolve` | `{target_operation_id,expected_generation,disposition:"abandon"|"permit_new_operation",reason,old_publishers_stopped:true,evidence}`; nonempty reason and string/object evidence |
| `retention.inspect` | `{handle_id?,after?,limit?}` |
| `retention.release` | `{handle_id,expected_generation,refs:[{name,oid}],reason}`; here refs use exact private ref names and raw 40-digit hex values returned by inspection |
| `repo.cache-evict` | `{expected_storage_generation,reconstructible:true,reason}`; worker-only after explicit retention release |
| `maintenance` | `{kind?}`; inspect capabilities and named refusals before selecting work |

For a commit created by `workspace.checkpoint` in mode `all`, `commit.name` and `commit.email` identify the committer. They also identify the author if `commit.author` is omitted or null. Each identity requires a nonempty name and email without LF, CR, NUL, or angle brackets. The timestamps use the durable operation's creation time. A checkpoint with no tree changes preserves the existing commit and its identities. The `capabilities` result advertises support with `git.checkpoint_author: true`. Clients should omit `commit.author` unless this flag is present and true. Keep the exact journaled payload on retry, including the author if supplied.

`diff.patch` returns the complete output of `git diff --binary --full-index --no-ext-diff --no-textconv <base> <target> --`, run in the repository pool under the scrubbed Git environment (no user configuration, so the defaults apply, including rename detection). Result: `{format:"git_diff_binary_full_index_v1",base:OID,target:OID,size:integer,sha256:hex,patch:{encoding:"base64",value:string}}`. `patch.value` is standard padded base64 of the raw patch bytes, which may contain non-UTF-8 paths and binary hunks. `size` is the raw byte length and `sha256` is the lowercase SHA-256 of the raw bytes. Identical commits give `size` 0, an empty value and the SHA-256 of the empty string. A reviewer verifies by decoding the value, comparing `size` and `sha256`, and, with the same commits, comparing the bytes with that `git diff` in an independent clone. The answer is never partial: a patch larger than `max_bytes` (or than the Git output ceiling) fails with `limit_exceeded` and `details.max_bytes`. A missing commit gives `object_unavailable`, a non-commit object or unknown parameter gives `invalid_request`, and a stale binding generation is refused like any read. `diff.patch` is not allowed inside `query.batch`, is not cached, and writes nothing. Capabilities list the operation and `limits.diff_patch_bytes`. The existing `diff` name-status query is unchanged. Examples: `protocol/v1/examples/diff-patch.request.json` and `diff-patch.response.json`.

`diff.patch.paths` runs `git --literal-pathspecs diff --binary --full-index --no-ext-diff --no-textconv <base> <target> -- <paths...>` in the same pool and environment. Pass both names to let Git detect a rename within the selection. Selecting just the old or new name gives Git's deletion or addition for that side. Paths are UTF-8 strings or objects of the form `{"encoding":"hex","value":"<raw path bytes as hex>"}`. Each decoded path must have 1–4096 bytes and be relative to the repository root, with no NUL, empty, `.` or `..` component. A path must name a non-directory entry in at least one of the two commits and cannot name a directory in either commit. The service refuses duplicate or overlapping paths, even if their wire encodings differ.

Compute `selection_sha256` as lowercase hex SHA-256 over the decoded paths sorted lexicographically by unsigned bytes, with a NUL after each path, including the last. Unchanged paths count toward the selection and its digest. A missing or mismatched digest, or any unverifiable path in the selection, fails the entire request. An explicit empty array with the SHA-256 of zero bytes returns an empty patch after checking the binding and both commits.

The result has the `diff.patch` fields plus `repository_id`, `binding_generation` and `selection_sha256`. The same 4 MiB patch ceiling and optional `max_bytes` apply. Capabilities list `diff.patch.paths`, `limits.diff_patch_max_paths` (2048), and `limits.diff_patch_path_bytes` (65536 decoded bytes including terminators). Both reads are uncached and excluded from `query.batch`. Example request and response are in `protocol/v1/examples/diff-patch-paths.request.json` and `diff-patch-paths.response.json`.

The `tree` operation optionally accepts `entry:{"encoding":"utf8","value":"literal-name"}`
or `entry:{"encoding":"hex","value":"ff"}` with a typed full commit or tree `oid`.
When `entry` is present, `limit:1` is required and `recursive` must be omitted.
The decoded name must be one literal component (1–4096 bytes, excluding NUL,
slash, "." and ".."). Hex encodes raw bytes, including non-UTF8 names.
Wildcards, colons, tabs, newlines and leading dashes have no special meaning.

The response remains `{"entries":[...],"truncated":false}`: one exact
mode/type/OID/path record or an empty array after proving absence. Executable,
symlink, directory and gitlink metadata are returned without reading or following
the referenced object. Directory mode is `040000`, matching ordinary tree listings.
No file content or pathspec lookup occurs. Both the input object and a commit's
root tree are bounded to 16 MiB by the existing persistent object reader and
request deadline. Oversized, incomplete, malformed or duplicate-name tree
evidence fails instead of returning partial metadata or claiming absence.
Ordinary requests without `entry` retain their existing listing behavior and
response limits.

`blob` returns one regular file from a commit of the repository's retained pool: `{oid:OID,size:integer,content_base64:string}`, where `oid` is the file's blob ID, `size` its raw byte length and `content_base64` standard padded base64 of the exact stored bytes (no filters, attributes or end-of-line conversion). The path is resolved entry by entry through the commit's trees with the persistent object readers under the request deadline; it is not a pathspec, so no globbing or magic applies. `path` is `/`-separated with no leading `/` and no empty, `.` or `..` component, at most 4096 bytes; anything else is `invalid_request`. Refusals: `not_found` (no entry at that path, including a path through a file or submodule; `details.path`), `not_a_file` (the entry is a tree, a submodule gitlink or a symbolic link; `details.path`, `details.mode`), `too_large` (the file is larger than `max_bytes`; `details.size`, `details.max_bytes` and `details.oid`, no content). `max_bytes` is required; a missing or non-integer value is `invalid_request`, and a value of 0 or above 1048576 is `limit_exceeded` with `details.max_bytes` 1048576. A missing commit gives `object_unavailable`, a non-commit object `invalid_request`, and a stale binding generation is refused like any read. `blob` is not allowed inside `query.batch`, is not cached, and writes nothing. Capabilities list the operation and `limits.blob_bytes`. Examples: `protocol/v1/examples/blob.request.json` and `blob.response.json`.

`lfs.inventory` inspects one committed tree in the repository's pool using Git's effective attributes (`git check-attr --source=<commit> --stdin -z -a` over regular file paths, supporting root and nested `.gitattributes`, negation, and spaces) and the official Git LFS parser (`pointer --check --strict --stdin`) without smudging, hooks, repository-selected commands, global attributes, or `.lfsconfig` endpoint overrides. Result: `{repository_id,binding_generation,commit:OID,tree:OID,inventory_sha256,entries:[{path:{encoding,value},mode,blob_oid:OID,sha256,size}],objects:[{sha256,size}],totals:{entries,unique_objects,unique_bytes}}`. Entries are sorted deterministically by raw path bytes; `objects` deduplicates by SHA-256 and `totals.unique_bytes` sums distinct object byte lengths. History and diff operations (`diff`, `diff.patch`, `diff.patch.paths`, `blob`) continue to operate on pointer bytes. Distinct actionable refusals: `invalid_path` (malformed or traversal path in tree), `lfs_pointer_invalid` (empty, oversized, non-UTF-8, CRLF, out-of-order, or otherwise noncanonical tracked pointer), `lfs_pointer_inconsistent` (same SHA-256 declaring conflicting sizes), and `unsupported_feature` (arbitrary filters, external diff/merge drivers, macros, `.lfsconfig` endpoint overrides, or explicit `feature_profile: "no_attributes_v1"`). `repo.register` and `repo.binding-update` accept `feature_profile: null | "no_attributes_v1" | "lfs_v1"`. Capabilities advertise `lfs.inventory`, `git.metadata_attributes: ["whitespace_diagnostics_v1","lfs_pointers_v1"]`, `git.feature_profiles: ["no_attributes_v1","lfs_v1"]`, `git.lfs: {pointer_discovery:true,smudge:false,fetch:true,read:"verified_raw_v1",push:true,source_exchange:"verified_range_v1"}`, and `limits.lfs_inventory_bytes` / `limits.lfs_pointer_bytes`. Examples: `protocol/v1/examples/lfs-inventory.request.json`, `lfs-inventory.response.json`, `repo-register-lfs.request.json`, and `protocol/v1/examples/errors/lfs-*.json`.

The administrator selects the official client with `--git-lfs-executable /absolute/path/to/git-lfs`; library callers use `GitRunner::with_lfs_executable`. The default is `git-lfs` beside the selected Git executable. Pointer validation runs from `/` with a scrubbed environment and the existing child, memory, I/O and request deadline limits. Repository config cannot select this executable. Missing or replaced clients return `unsupported_feature` with reason `lfs_client_unavailable`; ordinary repositories do not require Git LFS. Textual size-zero pointers are noncanonical according to the official parser. This inventory profile requires explicit nonempty v1 pointer blobs.

### Central LFS fetch and read

Use the trusted central socket or a direct process owning the central state. The inventory digest is the lowercase SHA-256 of the inventory result without `inventory_sha256`, serialized as compact UTF-8 JSON with object keys sorted recursively and array order preserved. It binds the repository ID, binding generation, exact commit and tree, entry metadata, and unique object totals. Both operations require the current positive `expected_binding_generation`. `lfs.fetch` also requires a persistent `operation_id`. Its receipt records the scoped digest and verified object and byte counts. Replaying a completed fetch rechecks the current source and credentials and verifies the stored bytes again.

Set `source` to one of the following.

- `{"kind":"observation","observation_id":"…","ref":"refs/heads/main"}` uses a durable observation of a currently allowed ref. The exact commit must be an ancestor of that observed head, including the head itself. The binding supplies the HTTPS remote and credential profile. Git LFS receives only the missing or corrupt objects in the authorized inventory. It handles Batch and signed actions using the remote's TLS origin and the scoped Git credential helper. The pinned client strips Authorization across origins and refuses HTTPS-to-HTTP redirects.
- `{"kind":"retention","retention_handle":"…"}` uses an active central handle whose recorded refs or verified range cover the exact commit. For example, use a checkpoint handle for unpublished content already in central custody. This source uses local storage exclusively.

The repository store uses `objects.git/lfs/objects/<first two hex digits>/<next two>/<sha256>` under the private central repository directory. Trusted local producers supply objects through the source exchange or the artifact staging contract. Central opens the file through no-follow directories and verifies length and SHA-256. Upstream repair stages a new download and atomically replaces the object after independent verification. Both streaming read and upstream fetch require a central binding. Git bundles carry pointer blobs, alongside a separate raw object transfer.

A streaming success consists of one newline-terminated JSON response followed immediately by exactly `result.size` raw bytes. The response includes `repository_id`, `binding_generation`, `commit`, `inventory_sha256`, `sha256`, and `encoding: "raw"`. Servers should consume the exact body before reading the next frame and treat a truncated body as failed. An error contains only its JSON frame. A direct invocation uses `--lfs-output /path/to/new-file --input request.json lfs.read` and prints the JSON response separately. The [request](../protocol/v1/examples/lfs-read.request.json), [framed stream](../protocol/v1/examples/lfs-read.stream), and [denial](../protocol/v1/examples/errors/lfs_scope_denied.json) show both cases.

Expect `lfs_scope_denied` for an unauthorized source or object, `lfs_inventory_mismatch` for a different inventory, `lfs_grant_revoked` when the GitHub App grant file is absent, `lfs_credentials_unavailable` when the grant is expired or invalid, `lfs_remote_denied` when upstream denies access, and `lfs_object_unavailable` or `lfs_object_corrupt` for missing or invalid bytes. The existing endpoint override error has `details.reason: "endpoint_override"`.

Candidate IDs equal their creation operation IDs. `ready` results expose `candidate`, `clean_prefix`, `retention_handle`, Git version, profile and frozen sources. `conflicted` results expose a null candidate, zero-based `conflict_step`, retained clean prefix and bounded paths encoded as `{encoding:"hex",value}`. Conflict paths are capped at 10,000 entries and 1 MiB of encoded path data; `conflict_paths_truncated` and `conflict_path_count` disclose omissions and the number observed. A conflict is an operation result, and cannot be published. New source order or repair requires a new operation ID. Parent workspaces leave direct gitlinks unpopulated and validate them against committed `.gitmodules` declarations. Write paths enforce the [gitlink protection rules](#protected-gitlinks-gitgitlink_protection--authorized_pin_update_v1). Gitlinks without matching declarations fail with `invalid_submodules`. `workspace.snapshot` and child retention (`repo.retain_commit`) refuse gitlinks. `.gitattributes` files containing only comments, built-in `whitespace=` diagnostic flags, and (unless `feature_profile` is explicitly `"no_attributes_v1"`) canonical LFS attribute rules (`filter=lfs`, `diff=lfs`, `merge=lfs`, `-text`, `!text`, `text`, and filter/diff/merge negation) are preserved byte-for-byte without running clean/smudge filters; capabilities advertise `metadata_attributes: ["whitespace_diagnostics_v1","lfs_pointers_v1"]`. Arbitrary filters, `text=auto`, `eol=`, encodings, custom diff/merge drivers, `.lfsconfig`, and attribute macros remain refused. Attribute metadata is bounded to 32 regular files of 64 KiB each per tree.

Publication outcomes are `applied`, `already_present`, `rejected`, and an `operation_indeterminate` error for unknown dispatched outcomes. Only parsed successful target-update output creates `applied`. Up-to-date or containment observations produce `already_present`, with a timestamp and no causation claim. Missing acknowledgement blocks the target, retains the candidate, and never causes automatic re-push. Reconciliation observes current presence; an unchanged old target preserves uncertainty. Audited resolution preserves historical ambiguity and permits a separately identified later operation.

### Protected LFS publication (`git.lfs.push = true`)

Before dispatching `git push` for either a candidate (`candidate_id`) or a task branch (`source_ref`), `publish` verifies the exact candidate revision, the expected destination head, and every newly reachable commit in the publication range (including intermediate asset versions before a revert). For ordinary repositories with no effective LFS-tracked files in that range, publication uses the ordinary Git path and does not require Git LFS or HTTPS. When LFS objects are required, central custody verifies every object's size and SHA-256 locally, records the pending range so collection cannot drop required bytes, and runs the pinned official `git-lfs push --object-id` client against the bound HTTPS remote with fresh scoped credentials and no repository hooks or `.lfsconfig` overrides. All required objects are uploaded and confirmed upstream before Git moves the ref. On `applied`, the receipt includes `result.lfs` (`{coverage_sha256,revisions,objects,bytes}`).

A missing local object (`lfs_object_unavailable` / `lfs_object_corrupt`), expired/revoked grant (`lfs_credentials_unavailable` / `lfs_grant_revoked`), denied upload (`lfs_remote_denied`), or interrupted transfer leaves the remote ref untouched, retains the candidate and target hold, and keeps the publication operation `pending` before dispatch. After recovery or credential rotation, replaying the same `operation_id` rechecks the live remote head (rejecting with `target_moved` if the target advanced), confirms any objects already uploaded on an earlier partial attempt, uploads remaining objects, and dispatches Git once. An ambiguous Git push response stays `operation_indeterminate` after dispatch and must be reconciled separately per target via `operation.reconcile`; remote `ref.delete` refuses to clean up a branch while a publication on that branch remains unresolved. See [branch publication](../protocol/v1/examples/publish-branch.request.json).

### Rejection classification (`publication_rejection_classification_v1`)

A `rejected` result with `reason:"remote_rejected"` (status and wording unchanged) additionally carries the optional field `rejection_class`, one of the closed v1 values `unknown`, `non_fast_forward`, `stale_lease`, `hook_declined`. It is derived only from the fixed reason text of the single well-formed porcelain line that acknowledges the exact requested `<candidate>:<target>` refspec: `[rejected] (non-fast-forward)` gives `non_fast_forward`, `[rejected] (stale info)` gives `stale_lease`, and `[remote rejected] (hook declined)` or `[remote rejected] (pre-receive hook declined)` gives `hook_declined`. Matching is exact; any other reason, extra text or extra field gives `unknown`. Lines for other refs, standard error and hook output are never consulted, and no remote text is copied into a result, journal or log, so the field is a bounded enum and nothing else. The class describes the acknowledgement only, not the underlying policy, credentials or permissions, and never authorizes a retry, force, permission change or redispatch. Missing, duplicate, mismatched or malformed acknowledgements still produce the existing `operation_indeterminate` error (no result, no class), which needs original-operation reconciliation.

Additive and migration behaviour: capabilities advertise the token in the top-level `capability_tokens` array and the finite set in `publication.rejection_classes`; `protocol_version` stays 1. Consumers distinguish three states: token absent means unsupported (an older service never writes the field); token present with the field absent means the record predates the field and the cause was not recorded; the field present as `unknown` means the rejection was captured but not classifiable. Results written by earlier builds are neither rewritten nor given an invented class: an old operation ID replays its stored result byte for byte without running Git, whatever the current capabilities say, and an unrecognized future class must be treated as a non-actionable `unknown`. Source tests prove the code path only; whether a deployed service supports the feature must be read from that service's own `capabilities` response.

The transport bounds requests at 1 MiB, responses at 8 MiB, connections at 64, concurrent immutable requests at 32, and concurrent mutation computations at four, and total admitted requests (including response output) at 64. Computation slots are released before response bytes become visible; a separate admission permit bounds queued output. A connection may pipeline requests, and responses may arrive out of order; correlate by `request_id`. Frames are bounded while reading, including frames without a newline. A partial frame has a 30-second assembly deadline. A silent connection closes after 30 idle seconds only once its pending requests and responses have finished; a stalled response writer is bounded at ten seconds. Overload returns a structured refusal. Read admission remains available while mutation slots are full. Synchronization has a separate 32-caller lane for coalescing, while its leaders share the core heavy-operation budget with other heavy work. Clients must reconnect and replay durable mutations after a disconnect rather than inventing a new operation identity.

The service binds a mode-0600 socket. Existing live sockets are never replaced. Stale removal requires this root's durable matching path/device/inode ownership record; an unknown socket is refused. Socket reuse is verified before shutdown removal. The state root stays private to the runtime OS identity.

`recovery clear-fence` is direct-only and intentionally bypasses normal guarded startup. Supply a complete envelope with its own operation UUID, no repository fields, and params `{expected_incarnation,reason,evidence,old_environment_stopped:true}`. The operator first stops the old execution environment and gathers evidence. Clearance checks the exact active incarnation and journals the attestation; it does not prove or resolve any remote push outcome. Normal commands use an internal same-executable guard: the guard owns the lock, records an active incarnation, supervises the engine as a Linux subreaper, kills/reaps surviving descendants, records clean evidence, then releases ownership. A missing guard with no cleanup proof returns `recovery_blocked`.

Schemas live in [`protocol/v1`](../protocol/v1/), with request fixtures under [`examples`](../protocol/v1/examples/). The envelope references `operations.schema.json` for every advertised operation, including nested bindings, OIDs and commit metadata. Regenerate declarations and deterministic request/response/error fixtures with `python3 protocol/generate-schemas.py`. `cargo test -p aq-git-protocol --test contracts` checks the maintained schema vocabulary and fixture catalogue, and core fixtures verify every advertised handler rejects unknown parameters before invoking Git. This structural checker is deliberately limited to the vocabulary used here; it is not a general JSON Schema implementation. The checked-in documents also validate with a Draft 2020-12 validator. Rust handlers enforce further semantic conditions including ref syntax, allowlists, retention dependencies and ancestry.

## Remote authentication and branch creation

Central bindings select an administrator-defined `credential_profile` name. Names contain 1–128 ASCII letters, digits, underscores, dots or hyphens. Omitted/null selectors preserve unauthenticated HTTPS and explicitly enabled file transport. SSH requires a configured `ssh_deploy_key` profile. Worker bindings cannot contain remotes or credential selectors. Profiles are exact-URL scoped; neither operation parameters nor a binding update can use a profile for another URL. Unknown names return `unsupported_feature`; invalid, unavailable or mismatched configuration returns `invalid_configuration`. The binding persists only the label. A profile matches only its own transport: `ssh_deploy_key` serves `ssh://` remotes and `https_token` serves `https://` remotes. URLs with embedded credentials are refused whether or not a profile is selected.

`capabilities.git.credential_profiles` is `true`. `capabilities.git.credential_profile_labels` lists the configured labels in sorted order and reports no paths, remote scopes or material. `capabilities.git.credential_profile_config` is `available` when the configuration is absent or valid. It is `invalid_configuration` when the file is unreadable, unsafe or malformed, and then the label list is empty. Callers can check that a label is listed before sending it in `repo.register`. See [profile setup](operations.md#remote-credential-profiles).

`publish.expected_old` retains the v1 typed SHA-1 shape. Set `hex` to forty zeroes to create a branch only when absent; the target must still appear in `allowed_targets`. Existing branches require an explicit old commit and a fast-forward candidate. A racing creation is rejected by Git's exact absent-ref lease. Historical replay returns the recorded outcome and never pushes again.

## Pull-request head branches

Central bindings may list `allowed_target_prefixes`, branch namespaces such as `refs/heads/aq/` (a `refs/heads/` path of at least one component ending in `/`; bare `refs/heads/` is refused, as are worker bindings with prefixes). Any branch under a prefix is a publication target, for example a pull-request head `refs/heads/aq/<candidate>`. Exact `allowed_targets` remain protected fast-forward-only branches even when a prefix also covers them. Empty prefix lists are omitted from binding responses, so existing bindings and fixtures are unchanged.

`publish.update` defaults to `fast_forward`, which keeps the existing containment rule. `replace` is accepted only for prefix-scoped targets and points the branch at the candidate under the same exact `expected_old` lease (forty zeroes still means create-only), so a candidate rebuilt on a newer base can replace a stale head. The old head need not be local or an ancestor. A replacement counts as `already_present` only when the observed head equals the candidate exactly, both at preflight and during reconciliation; containment is not enough. A moved head returns `rejected`/`target_moved` without a push. Hold, dispatch, uncertainty and resolution rules are unchanged. Capabilities advertise `publication.target_prefixes` and `publication.update_modes`. Opening the pull request remains the caller's responsibility. See the [prefix registration](../protocol/v1/examples/repo-register-target-prefixes.request.json) and [head replacement](../protocol/v1/examples/publish-replace-head.request.json) fixtures.

`ref.delete` removes `ref` from the central pool and, with `remote:true`, from the authoritative remote (`remote:true` needs a configured remote). `expected_old` is an exact lease: both the pool value and the remote value must equal it, otherwise the operation fails with `target_moved` (`details.side` is `local` or `remote`) and nothing is deleted. A `null` lease deletes whichever head is observed. The remote is observed first and then pushed with `--force-with-lease=<ref>:<observed>` and the same credential handling as publication; a lost push acknowledgement returns `operation_indeterminate`, and replaying the same operation ID observes the remote again before any new push. A ref already absent on a side counts as success. Results are `{outcome:"deleted"|"already_absent",ref,old,remote:{requested,outcome:"deleted"|"already_absent"|"not_requested"},local:{outcome:"deleted"|"already_absent"},acknowledged_at}`, and a completed operation ID replays its recorded result without running Git. Retention handles hold only private `refs/aq-git/` refs, never branch heads, so retention is left untouched. Capabilities list `ref.delete` and `publication.ref_delete`. Branch heads in the pool are not otherwise created by aq-git itself, so a missing pool ref is normal. See the [request fixture](../protocol/v1/examples/ref-delete.request.json).

`remote_auth_failed` means authentication, remote authorization or SSH host verification failed. Messages omit credential material and raw remote diagnostics. GitHub can hide inaccessible repositories as “repository not found”; this response is classified as authentication/access failure. Other transport failures remain `remote_unavailable` before dispatch or `operation_indeterminate` after dispatch.

When a remote Git child (`ls-remote`, `fetch`, `push`) fails, `remote_unavailable` (and `remote_auth_failed` / `operation_indeterminate` on a failed remote child, plus additive `observation_error_details` on indeterminate reconciliation or preflight observation failures) populates additive diagnostic fields in `error.details`:

| Field | Type | Meaning |
| --- | --- | --- |
| `cause_class` | string | Stable machine-readable failure class derived from exit status/signal and sanitized stderr: `auth_failed`, `not_found`, `network`, `dns`, `tls`, `timeout`, `killed`, `protocol`, or `unknown`. |
| `exit_code` | integer (optional) | Process exit status when the child exited normally. |
| `signal` | integer (optional) | Terminating POSIX signal number when the child was killed by a signal (for example `9` for SIGKILL/OOM -> `killed`, `14` for SIGALRM -> `timeout`). |
| `stderr_tail` | string | Bounded tail of stderr (at most 20 lines and 2048 bytes, UTF-8 lossy, ANSI/control characters stripped), redacted before storage or return: URL userinfo, sensitive query parameters, Authorization/token headers, key/value secrets, known token shapes, PEM private keys, spawn-helper nonces, and all secret material/paths known to the credential layer are replaced with `[REDACTED]`. Raw stderr is never logged or returned. |
| `stderr_truncated` | boolean | `true` when lines or bytes were dropped from the start of stderr to enforce the tail bound. |

Existing error codes (`remote_unavailable` -> CLI exit code `4`, `operation_indeterminate` -> `5`) and retry advice are unchanged, and consumers that ignore the additive detail fields remain compatible.

An authentication error before publication dispatch has retry advice `manual` and a terminal failed journal. Correct configuration, then use a new operation ID. An authentication error after dispatch has `details.remote_effect_unknown=true`, `details.dispatched=true`, retry advice `reconcile_first`, and a pending journal. The target stays held: restore access and reconcile or explicitly resolve it before another publication. The error alone does not establish that a dispatched operation had no remote effect.

[Authenticated registration](../protocol/v1/examples/repo-register-authenticated.request.json), [branch creation](../protocol/v1/examples/publish-new-branch.request.json), and [dispatched authentication failure](../protocol/v1/examples/errors/remote-auth-dispatched.json) are additive v1 fixtures. Existing unauthenticated registration and existing-branch fixtures remain valid.

## Git smart HTTP for the project repository

`aq-git --state-dir DIR --listen SOCK --git-http-socket PATH serve` also listens on a second Unix socket speaking HTTP/1.1. Only aq-server reaches it: it authenticates the worker and forwards each request with a **grant** in headers. aq-git trusts the socket and validates the grant's shape, not a token.

The central bare repository serves standard Git fetch and push. The branch ref records the result of an ordinary push to `refs/heads/aq/<task-id>`. An LFS source also needs a covering artifact receipt before Git can move a task or try ref.

| Header | Meaning |
| --- | --- |
| `AQ-Repository` | repository UUID; must equal the first URL segment |
| `AQ-Base` | 40-hex commit the task started from; validated for shape, not enforced |
| `AQ-Task-Ref` | `refs/heads/aq/<task-id>`, the task branch a push may update |
| `AQ-Try-Ref` | optional, at most once: `refs/heads/aq-try/<attempt-id>` (canonical UUID), the attempt's try ref a push may also create or force-update; any other value is `invalid_grant` |
| `AQ-Retained-Refs` | optional comma-separated canonical UUIDs of active branch retention handles on this repository binding, supplied by the trusted server for upload-pack |
| `AQ-Max-Push-Bytes` | largest accepted push (decoded request body and Git `receive.maxInputSize`) |
| `AQ-Operation` | operation UUID identifying the request |

The source exchange below adds attempt and binding headers. The standard Git routes are `GET /<repository>/info/refs?service=git-upload-pack|git-receive-pack`, `POST /<repository>/git-upload-pack`, `POST /<repository>/git-receive-pack`. They run `git upload-pack` / `git receive-pack --stateless-rpc` on the repository and advertise `refs/heads/main`, every `refs/heads/aq/*` task branch and every `refs/heads/aq-try/*` try ref. Only upload-pack also advertises the exact `refs/aq-git/retained/<handle>` entries authorized by the server for this request. All other refs stay hidden.

`refs/heads/main` is a real branch of the repository: `repo.sync` and `repo.retain_ref` point it at the synced head of the remote's `refs/heads/main` (when `refs/heads/main` is in the binding's `allowed_refs`). A sync that started before the one that last moved it does not move it back.

Git receives a push using `receive.fsckObjects=true`, `receive.maxInputSize` from the grant, and Git's object quarantine, which discards everything a rejected push sent. A `pre-receive` hook refuses the whole push unless every updated ref is the grant's task ref or, when granted, its try ref, and nothing is deleted (`receive.denyDeletes=true` as well). A push to `refs/heads/main`, to another task's branch, to another attempt's try ref or outside `refs/heads/aq/` and the granted try ref is refused. Non-fast-forward updates of the task ref are allowed, so a returned task can rebuild its branch; the worker protects them with `git push --force-with-lease`. Updates of the try ref may start from any old value (creation, or a forced update to a sibling commit): every try of an attempt moves it.

A try ref `refs/heads/aq-try/<attempt-id>` exists only in the central repository. It is never published: `publish` refuses it as `source_ref` (`invalid_request`) and as `target` (`unsupported_feature`, whatever the binding's prefixes), and registration or replacement refuses `allowed_refs`/`allowed_targets` entries under `refs/heads/aq-try/` and `allowed_target_prefixes` starting with `refs/heads/aq-try` (`invalid_request`). `ref.delete` of an exact try ref name skips the publication-scope check and deletes locally only: `remote:true` is `unsupported_feature`, the remote is never contacted, `expected_old` works as for other refs, and a missing ref or pool answers `already_absent`.

`ref.show` (read; `params: {"ref":"refs/heads/<name>"}`, envelope `repository_id`, central bindings only) returns `{ref, oid}`, where `oid` is the branch's typed commit in the repository or `null` when it is absent. aq-server uses it to confirm that a task branch is at a given commit.

With this feature, `publish` also accepts `source_ref` instead of `candidate_id`: a task branch `refs/heads/aq/*` of the repository, published at its current commit (`{source_ref,target,expected_old,expected_source?,update?}`; giving both is `invalid_request`, and a missing branch is `object_unavailable`). When supplied, the typed SHA-1 OID `expected_source` must match the task commit resolved for this publication. A mismatch returns `source_moved` before a push. Retries use the selected commit in the recorded operation. Target, lease, update-mode, hold and reconciliation rules are those of a candidate publication; the branch itself keeps the commit, so no retention dependency is taken. `ref.delete` removes a published task branch from the repository and from the remote when its target prefix (for example `refs/heads/aq/`) is in `allowed_target_prefixes`.

Settings in `git_http_limits.json` in the state root (all optional): `max_header_bytes`, `max_upload_request_bytes`, `max_connections`, `io_timeout_secs`, `git_timeout_secs`, `gc_interval_secs` (default 3600; `0` disables the periodic `git gc --auto` of every present repository, which runs with the repository drained like `maintenance`), and `gc_auto_objects` (Git's `gc.auto` for that pass; default 6700, Git's own default). Git's default prune expiry applies, so unreachable objects (for example from overwritten task branches) are removed after two weeks.

### Authenticated LFS source exchange

When capabilities advertise `git.lfs.source_exchange: "verified_range_v1"`, aq-server can negotiate objects on the same private Unix HTTP socket. Authenticate and authorize each call before opening the socket. Construct the grant, candidate identity and read scope from trusted attempt state. In particular, map a read to an approved retention handle, revision, inventory digest, SHA-256 and size. The socket accepts these fields as an assertion from aq-server.

Send the standard grant headers plus `AQ-Attempt` (a canonical UUID) and `AQ-Binding-Generation` (a positive integer). Any granted try ref must belong to that attempt. Stage the Git artifact using the existing runtime transport. The exchange uses opaque artifact and retention handles.

| Route | Request and result |
| --- | --- |
| `POST /<repository>/aq-lfs/candidate` | Send `{artifact_handle, source}` with a typed SHA-1 source commit and the assignment base in `AQ-Base`. The service verifies the Git bundle and every revision in the candidate range, including the base. HTTP 409 with `lfs_object_unavailable` lists the missing `{sha256,size}` pairs. The operation stays pending. HTTP 200 returns the immutable import receipt and the verified coverage digest and counts when the range uses LFS. |
| `PUT /<repository>/aq-lfs/objects/<sha256>` | Send raw `application/octet-stream` bytes with `AQ-LFS-Source` (the candidate commit's hex OID) and `AQ-LFS-Size`. HTTP 200 confirms the exact scope, SHA-256 and size. Wrong scope returns 403. A short or corrupt object returns 422. Concurrent identical uploads verify and return the same result. |
| `POST /<repository>/aq-lfs/read` | Send `{commit,retention_handle,inventory_sha256,sha256,size}` with a typed SHA-1 commit. HTTP 200 streams exactly `Content-Length` raw bytes. The response echoes `AQ-Attempt`, `AQ-Repository`, `AQ-Binding-Generation`, `AQ-LFS-Source`, `AQ-LFS-Inventory` and `AQ-LFS-SHA256`. Validate these headers and the received bytes before use. |

Keep the same `AQ-Operation`, attempt, repository, generation, base, task and try refs, and source throughout the candidate exchange. Repeat the candidate request after uploading missing objects. A successful retry returns the recorded receipt. A different candidate with the same operation ID is an idempotency conflict. Pass the same grant on the Git push. The hook checks the exact accepted commit and the service checks that its coverage is still available before Git can change either ref.

#### Retained revision metadata

`git.lfs.source_inventory: "retained_revision_v1"` advertises two private source exchange operations. Both accept `{commit,retention_handle}` with a typed SHA-1 commit and a canonical UUID handle. The forwarder authenticates with the existing private read grant and rechecks the current attempt's authority over the exact repository identity, binding generation, commit and handle. It derives `AQ-Source-Commit` (the authorized commit's hex OID) and `AQ-Source-Retention-Handle` from that authority and adds them to the private socket request. The supplemental grant keeps its existing layout and 32 KiB bound at the forwarder. The service checks the body against these headers and verifies the current central binding and live retention refs under repository coordination. A different handle, a revision merely reachable from a pin, or a released handle is refused. When sent on `/read`, both additional headers must also match the body.

| Operation and route | Successful response |
| --- | --- |
| `source.inspect` via `POST /<repository>/aq-lfs/inspect` | `{attempt_id,repository_id,repository_identity,binding_generation,commit,tree,retention_handle,submodules,lfs_inventory}`. `submodules` is `{gitmodules_blob,entries}` from the validated direct declarations. The entries identify mode `160000` gitlinks and their pinned child OIDs. `lfs_inventory` is the complete `lfs.inventory` result for this revision. |
| `source.lfs_manifest` via `POST /<repository>/aq-lfs/lfs-manifest` | The complete `lfs.inventory` result plus `attempt_id`, `repository_identity` and `retention_handle`. It carries pointer metadata only. Retained LFS object bytes can be verified separately through `/read`. |

Both responses use compact UTF-8 JSON with keys sorted recursively and no trailing newline. `Content-Length` and `AQ-Manifest-SHA256` describe those exact response bytes, including scope. Verify both and compare the response identity to the current grant before use. `inventory_sha256` still hashes the `lfs.inventory` fields without `inventory_sha256` and is the digest to send on `/read`. The same live scope returns identical bytes, including for empty inventories. Ordinary repositories return empty LFS entries, objects and zero totals. Revisions without submodules return `gitmodules_blob: null` and an empty `entries` array. Inventory and metadata responses are bounded to 4 MiB of LFS inventory and 8 MiB of total JSON. Submodule URLs in inspection are inert committed declarations. Child selection, authority and retention are separate from parent inspection and transfer.

The executable peer example verifies raw reads and revision metadata. For either metadata operation, pass the expected `--repository-identity`. The command writes the exact verified bytes to standard output, so a redirected manifest still matches the response digest and length. The [pending response](../protocol/v1/examples/source-exchange/candidate.pending.json) and [verified upload](../protocol/v1/examples/source-exchange/object.verified.json) show the bound identities. [Peer command](../protocol/v1/examples/source-exchange/peer.py)

### Service process health

`service.health` takes empty `params` and no repository ID. It returns a bounded
Git spawn check and Linux task pressure. `status` is `healthy`, `warning`
(at least 80% of the cgroup PID limit), `unhealthy` (spawn check fails or PID
limit reached), or `unknown` (task accounting unavailable). `git_error_code`
is null on a successful probe. `process` includes `processes`, `threads`,
`own_threads`, `pids_current`, `pids_limit`, `warning_percent`, and pressure
`status`. `service.metrics.process` exposes the same accounting without the
Git probe. These counts are snapshots, and `/proc` visibility can differ from
the cgroup's scope. See [supervisor alerts](operations.md#process-health-and-supervisor-alerts)
for sustained-health notifications.

`submodules` is a read of direct gitlinks and committed declarations. Params are
`{commit:OID}`; both `repository_id` and a positive
`expected_binding_generation` are required. The result contains
`repository_id`, `repository_identity`, `binding_generation`, the exact `commit`,
`gitmodules_blob` (typed blob OID, or null for an ordinary repository), and
`entries` sorted by literal destination. Each entry contains `path`, the exact
gitlink `oid`, declaration `name`, and a `declaration` map with `path`, `url` and
any committed optional settings. The query reads the selected commit from the
parent pool, including retained branch heads and merge commits. Callers must
query the actual retained head and the final merge commit rather than reusing
metadata from an earlier input. It never resolves a child branch or reads child
objects, so advancing child main cannot change a pin.

Git parses the committed `.gitmodules` blob with `--no-includes`. Relative URLs
are accepted as inert metadata. Missing/orphan declarations, duplicate keys or
destinations, includes, unsupported config, unsafe update strategies, path
escapes, overlapping destinations, ASCII case aliases and non-tree ancestors
(including symlinks) fail with `invalid_submodules` and sanitized `details.path`
and `details.reason`; errors do not echo URLs or commands. Destinations must be
UTF-8 relative paths, at most 4096 bytes, without empty, dot, dot-dot or `.git`
components, backslashes, colons, control characters, or trailing dots/spaces in
components. Metadata is bounded to 64 KiB and the normal 64 KiB query response
limit applies. No URL is contacted, no child command or update hook is run, and
no recursive initialization occurs. Existing checkout/merge feature restrictions
remain: this capability supplies metadata, not submodule checkout support.

The server resolves registered child identity and eligibility separately. A
read-only sibling association must retain the parent repository identity,
generation, commit, `.gitmodules` blob, literal destination and gitlink OID,
together with the independently authorized child project, repository, generation
and `checkout_head` equal to that OID. A declaration grants no authority. This
query introduces no new mutation, operation identity or receipt; existing
registration and retention operations continue to own those boundaries.
Capabilities advertise `submodules` and
`git.direct_submodules = "committed_declarations_v1"`. Wire examples are in
`protocol/v1/examples/submodules.request.json`, `submodules.response.json` and
`errors/invalid_submodules.json`; the result contract is
`protocol/v1/submodules.schema.json`. For a local CLI read, pass the request
example with real registered IDs and OIDs:

```sh
aq-git --socket /runtime/aq-git.sock --input /tmp/submodules.request.json --json submodules
```

The disposable repository and CLI scenario fixtures exercise the parent-only
success/failure contract locally; child project eligibility, real AQ clients,
containers and multi-service sibling provisioning belong to the server's
integration checks.

### Protected gitlinks (`git.gitlink_protection = "authorized_pin_update_v1"`)

Ordinary work never changes a committed pin (mode `160000` entry) or the root
`.gitmodules` entry. Deleting a pin, replacing it with a file or directory,
moving it, adding a gitlink or declaration, or changing the metadata blob is
refused with `gitlink_protected`. `details` holds `commit`, `path`, `reason`
(`pin_moved`, `pin_added`, `pin_deleted`, `pin_replaced`, `metadata_changed`,
`metadata_added`, `metadata_deleted` or `pin_not_updated`) and the `expected`
and `actual` OIDs. Declaration contents and URLs are never echoed. The check
compares trees with `git diff-tree` in the parent repository only. It never
opens a child repository, resolves child main, contacts a declared URL or runs
an update command.

Two rules apply. First, every new commit must keep the link state of one of its
parents; a new root commit carries none. Commits are inspected parents first, so
an intermediate tamper is refused, and reported, even when a later commit
reverts it. A merge with main may take main's link state. Second, the final tree
must keep the link state of the authorized base. The history rule also catches
gitlinks added and removed between two trees with no submodules. At most 10,000
new commits are inspected per ref (`limit_exceeded` beyond that). Enforcement points:

| Path | Authorized base | Refusal |
|---|---|---|
| Git smart-HTTP push (`pre-receive`) of the task branch or try ref | grant `AQ-Base`, or current `refs/heads/main` after a merge with main | push rejected in Git's quarantine; no object or ref change |
| `workspace.checkpoint` | workspace base | no checkpoint, no retention; workspace HEAD and index stay as submitted |
| `artifact.import` | manifest base | no import receipt |
| `candidate.create` sources | every source commit not in the base | no candidate record |
| `candidate.create` result (merge-time drift) | candidate base | operation fails; the retained clean prefix remains inspectable |
| `publish` of an ordinary candidate | exact `expected_old` (candidate base for creation or `replace`) | no publication record, no push |
| `publish` of a pin-update candidate | exact observed head under the lease (candidate base for creation) | no push |
| `publish` of a `source_ref` task branch | exact `expected_old`, else local main | no publication record, no push |

`candidate.create` accepts one trusted exception as `pin_update`:
`{parent_repository_id, parent_commit, modules_blob_oid, path, old_oid,
child_repository_id, child_binding_generation, delivered_oid,
delivery_receipt_id}`. All nine fields are part of the operation payload, so a
replay with any differing field is an `idempotency_conflict`. Before any
candidate state is written, the service proves the following:

- `parent_repository_id` is the request repository.
- `parent_commit` is the candidate `base`.
- The base's committed `.gitmodules` blob is `modules_blob_oid`.
- `path` is a declared direct gitlink whose exact OID is `old_oid` (otherwise
  `pin_conflict`, with `details.expected_old` and `details.actual`).
- The child repository is registered at `child_binding_generation` (otherwise
  `binding_conflict`).
- `delivery_receipt_id` is a completed `repo.retain_commit` operation of that
  child repository, generation and `delivered_oid`, and its retention handle is
  still active.

A missing, foreign, released or self-made receipt is `pin_update_denied` with
`details.reason` (`receipt_not_found`, `receipt_untrusted`,
`receipt_mismatch`, `receipt_released`, `metadata_mismatch`,
`path_not_declared`, `parent_commit_mismatch`, `parent_repository_mismatch`,
`child_not_registered` or `child_is_parent`). A worker-supplied value never
substitutes for these records.

The sources are merged first and must keep the base's links. The service then
records phase `authorized` and writes one trusted commit on the clean prefix
whose tree differs only by `path: old_oid -> delivered_oid`. That commit is
retained as `refs/aq-git/candidates/<id>/pin`, and the phase becomes
`applied`. If an attempt is interrupted after the delivery is proven but before
the trusted tree is written, replaying the same operation ID rechecks the
receipt and the actual old pin. It then writes the same deterministic commit
exactly once. If the receipt was released meanwhile, the replay is refused. The
candidate result echoes `pin_update`; the final candidate must differ from the
base by exactly that one transition.

Before dispatch, `publish` re-proves the receipt and compares the candidate with
the observed head under the exact `expected_old` lease. A target whose pin is no
longer `old_oid` returns `pin_conflict`.
When the remote target moved, the `target_moved` rejection carries
`expected_old`, and for a pin-update candidate also `divergent_pin`:
`{path, expected_old, observed, delivered}`. The candidate and both child
receipts (original A and delivered C) stay retained. Uncertain dispatch follows
the normal `operation.reconcile` rules and is never re-pushed. The child
repository is never pushed or republished by these operations.

Runnable wire fixtures include `candidate-create-pin-update.request.json` and
`.response.json` (scoped change), `candidate-create-pin-update-untrusted.request.json`
and `errors/pin_update_denied.json` (denial),
`errors/pin_conflict.json` and `publish-pin-update-target-moved.response.json`
(stale comparison), `operation-reconcile-pin-update.response.json`
(reconciliation) and `errors/gitlink_protected.json`. The core
`publication` test binary drives them against disposable parent and child
projects, and the CLI `process` binary covers forged, reverted and metadata
pushes through the real `pre-receive` hook. Server-side sibling provisioning,
`checkout_head` equality of read-only siblings and multi-service delivery stay
in the server's integration checks.
