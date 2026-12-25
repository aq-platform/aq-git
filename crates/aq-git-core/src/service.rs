use crate::{
    Error, Result,
    git::GitRunner,
    repository::RepositoryManager,
    state::{OperationStatus, StateRoot},
};
use aq_git_protocol::{LFS_FETCH, LFS_PROBE, LFS_READ, REPO_RETAIN_REF, Request, Response};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};

pub struct RepositoryService {
    pub root: Arc<StateRoot>,
    pub repositories: RepositoryManager,
    pub(crate) diagnostics_only: bool,
    operation_locks: Mutex<BTreeMap<String, Weak<Mutex<()>>>>,
    pub(crate) mutation_locks: Mutex<BTreeMap<String, Weak<Mutex<()>>>>,
}
impl RepositoryService {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::from_state_root(StateRoot::open(path)?)
    }
    pub fn with_spawn_helper(mut self, path: PathBuf) -> Result<Self> {
        self.repositories.runner = self.repositories.runner.clone().with_spawn_helper(path)?;
        Ok(self)
    }
    /// Load credential profiles from an operator-held file outside the state root.
    pub fn with_credential_profiles(mut self, path: PathBuf) -> Result<Self> {
        self.repositories = self.repositories.with_credential_profiles(path)?;
        Ok(self)
    }
    pub fn from_state_root(state: StateRoot) -> Result<Self> {
        Self::from_state_root_with_git(state, PathBuf::from("/usr/bin/git"))
    }
    pub fn from_state_root_with_git(state: StateRoot, git: PathBuf) -> Result<Self> {
        Self::initialize(state, git, false)
    }
    /// Construct a fenced, metadata-only doctor without replaying local mutations.
    pub fn for_diagnostics(state: StateRoot) -> Result<Self> {
        Self::initialize(state, PathBuf::from("/usr/bin/git"), true)
    }
    fn initialize(state: StateRoot, git: PathBuf, diagnostics_only: bool) -> Result<Self> {
        if !git.is_absolute() {
            return Err(Error::new(
                "invalid_request",
                "administrator Git executable must be an absolute path",
            ));
        }
        let root = Arc::new(state);
        let limits = if diagnostics_only {
            crate::git::GitLimits::default()
        } else {
            root.read_json::<crate::git::GitLimits>("git_limits.json")?
                .unwrap_or_default()
        };
        validate_limits(&limits)?;
        let runner = GitRunner::with_limits(git, limits);
        let repositories = RepositoryManager::new(root.clone(), runner);
        if !diagnostics_only {
            if has_registered_binding(&root)?
                && crate::git::capabilities::cached_report(&root, &repositories.runner)?.is_none()
            {
                probe_registered_git(&root, &repositories.runner)?;
            }
            crate::git::ref_locks::clear_stale_in_pools(root.path())?;
            repositories.recover_bindings()?;
            crate::lfs::store::recover_uploads(&root)?;
        }
        Ok(Self {
            repositories,
            root,
            diagnostics_only,
            operation_locks: Mutex::new(BTreeMap::new()),
            mutation_locks: Mutex::new(BTreeMap::new()),
        })
    }
    pub(crate) fn lock(
        map: &Mutex<BTreeMap<String, Weak<Mutex<()>>>>,
        key: &str,
    ) -> Arc<Mutex<()>> {
        let mut entries = map.lock().unwrap();
        entries.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = entries.get(key).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        entries.insert(key.to_string(), Arc::downgrade(&lock));
        lock
    }
    pub(crate) fn request_budget_ms(request: &Request) -> u64 {
        let default_ms = match request.operation.as_str() {
            "repo.sync"
            | aq_git_protocol::REPO_RETAIN_REF
            | aq_git_protocol::REPO_RETAIN_COMMIT
            | LFS_FETCH
            | LFS_READ
            | "artifact.export"
            | "artifact.import"
            | "publish"
            | "ref.delete"
            | "operation.reconcile" => 300_000,
            op if op.starts_with("workspace.") || op.starts_with("candidate.") => 120_000,
            _ => 10_000,
        };
        request.deadline_ms.unwrap_or(default_ms).min(default_ms)
    }
    /// Preserve transport admission across blocking-executor and journal queues.
    pub fn execute_admitted(&self, mut request: Request, admitted: std::time::Instant) -> Response {
        let _admission = crate::repository::AdmissionScope::at(admitted);
        let budget = Self::request_budget_ms(&request);
        let elapsed = admitted.elapsed().as_millis().min(u64::MAX as u128) as u64;
        if elapsed >= budget {
            return Response::error(
                &request,
                "deadline_exceeded",
                "request deadline expired before execution",
                Value::Null,
            );
        }
        request.deadline_ms = Some(budget - elapsed);
        self.execute(request)
    }
    pub fn execute(&self, request: Request) -> Response {
        let _admission = crate::repository::AdmissionScope::new();
        if self.diagnostics_only && request.operation != "doctor" {
            return Response::error(
                &request,
                "recovery_blocked",
                "diagnostic mode permits only read-only doctor",
                Value::Null,
            );
        }
        let _deadline = crate::git::DeadlineScope::new(std::time::Duration::from_millis(
            Self::request_budget_ms(&request),
        ));
        if let Err(error) = request.validate() {
            return Response::error(&request, error.code, error.message, error.details);
        }
        let mut replayed = false;
        let answer = if request.is_mutation() {
            self.mutate(&request, &mut replayed)
        } else {
            self.dispatch(&request)
        };
        let mut response = match answer {
            Ok(result) => Response::success(&request, result),
            Err(error) => Response::error(&request, error.code, error.message, error.details),
        };
        if request.is_mutation() {
            response.operation_state = self.operation_state(request.operation_id.as_deref());
        }
        response.resource_status = self.resource_status(&response, &request);
        if let (REPO_RETAIN_REF, Some(result)) = (request.operation.as_str(), &response.result) {
            let status = self.retained_ref_status(&request, result, replayed);
            let fields = response.resource_status.get_or_insert_with(|| json!({}));
            fields["retained_ref"] = status;
        }
        response
    }
    fn resource_status(&self, response: &Response, request: &Request) -> Option<Value> {
        let handle = response
            .result
            .as_ref()
            .and_then(|v| v.get("retention_handle"))
            .and_then(Value::as_str)
            .or(request.operation_id.as_deref())?;
        let record = self.root.retention(handle).ok()??;
        Some(json!({"handle_id":record.id,"state":record.state,
                    "generation":record.generation,"availability":"not_checked","observed_at":chrono::Utc::now().to_rfc3339()}))
    }
    fn operation_state(&self, id: Option<&str>) -> Option<String> {
        let record = self.root.operation(id?).ok()??;
        Some(
            match record.status {
                OperationStatus::Complete => "complete",
                OperationStatus::Failed => "failed",
                OperationStatus::Pending => "pending",
            }
            .to_string(),
        )
    }
    /// `replayed` is set when the answer is the journaled terminal outcome of
    /// an earlier execution of this operation ID.
    fn mutate(&self, r: &Request, replayed: &mut bool) -> Result<Value> {
        let id = r
            .operation_id
            .as_deref()
            .ok_or_else(|| Error::new("invalid_request", "operation_id required"))?;
        if r.operation == LFS_FETCH {
            Self::validate_lfs_fetch(&r.params)?;
        }
        let lock = Self::lock(&self.operation_locks, id);
        let _operation_guard = crate::git::lock_with_deadline(&lock)?;
        // Canonical terminal replay precedes every current-admission fence.
        let existing = self.root.operation(id)?;
        let payload = json!({"operation":r.operation,"repository_id":r.repository_id,"expected_binding_generation":r.expected_binding_generation,"params":r.params});
        if existing.is_some() {
            let record = self.root.begin_operation(id, &payload)?;
            *replayed = record.status != OperationStatus::Pending;
            match record.status {
                OperationStatus::Complete if r.operation == LFS_FETCH => {}
                OperationStatus::Complete => return Ok(record.result.unwrap_or(Value::Null)),
                OperationStatus::Failed => {
                    return Err(serde_json::from_value(record.error.unwrap_or(Value::Null))?);
                }
                OperationStatus::Pending => {}
            }
        } else {
            crate::repository::validate_sensitive_input(r)?;
        }
        // The short read lease makes check+intent atomic against a drained
        // binding writer's blocker scan and fence installation. Never hold it
        // while dispatching a binding update (which takes the write lease).
        let admission = r
            .repository_id
            .as_deref()
            .map(|repository| self.repositories.repository_lifecycle(repository));
        {
            let _lease = admission
                .as_ref()
                .map(|gate| crate::git::read_with_deadline(gate))
                .transpose()?;
            self.repositories.check_request_admission(r)?;
            self.check_artifact_admission(r)?;
            if existing.is_none() {
                self.root.begin_operation(id, &payload)?;
            }
        }
        let lock = Self::lock(
            &self.mutation_locks,
            r.repository_id.as_deref().unwrap_or("root"),
        );
        // retain_ref joins the sync flight first and takes these itself for its pin phase.
        let joins_sync = matches!(
            r.operation.as_str(),
            "repo.sync" | REPO_RETAIN_REF | aq_git_protocol::REPO_RETAIN_COMMIT
        );
        let _mutation_guard = (!joins_sync)
            .then(|| crate::git::lock_with_deadline(&lock))
            .transpose()?;
        let _heavy = (!joins_sync)
            .then(|| self.repositories.heavy_budget.acquire())
            .transpose()?;
        let answer = self.dispatch(r);
        if !*replayed {
            self.finish_mutation(id, &answer)?;
        }
        answer
    }
    fn finish_mutation(&self, id: &str, answer: &Result<Value>) -> Result<()> {
        let current = self
            .root
            .operation(id)?
            .ok_or_else(|| Error::new("io_error", "operation journal disappeared"))?;
        match answer {
            Ok(value) => {
                self.root
                    .complete_operation(id, current.generation, value.clone())?;
            }
            Err(error) => {
                // Interrupted durable mutations remain pending for exact replay/reconciliation.
                if is_terminal_mutation_error(error) {
                    self.root.fail_operation(
                        id,
                        current.generation,
                        serde_json::to_value(error)?,
                    )?;
                }
            }
        }
        Ok(())
    }
    fn dispatch(&self, r: &Request) -> Result<Value> {
        if [
            "capabilities",
            "service.metrics",
            "service.health",
            LFS_PROBE,
        ]
        .contains(&r.operation.as_str())
            && !r.params.as_object().is_some_and(|p| p.is_empty())
        {
            return Err(Error::new(
                "invalid_request",
                "operation takes no parameters",
            ));
        }
        match r.operation.as_str() {
            "capabilities" => Ok(self.capabilities()),
            LFS_PROBE => self.repositories.runner.probe_lfs_clients(),
            LFS_FETCH => self.fetch_lfs(r),
            LFS_READ => {
                crate::lfs::hydration::ReadObject::parse(&r.params)?;
                Err(Error::new(
                    "unsupported_feature",
                    "Use the central streaming transport for Git LFS reads",
                ))
            }
            "service.health" => Ok(self.health()),
            "service.limits" => {
                let limits: crate::limits::AdmissionLimits =
                    serde_json::from_value(r.params.clone())?;
                self.repositories.runner.admission.set_limits(limits);
                Ok(serde_json::to_value(limits)?)
            }
            "service.metrics" => Ok(
                json!({"queries":self.repositories.query_metrics(),"git":self.repositories.runner.metrics(),
                    "heavy":{"active":self.repositories.heavy_budget.active(),"limit":self.repositories.heavy_budget.limit()},
                    "durability":crate::operations::durability_metrics(),"process":crate::health::ProcessHealth::sample()}),
            ),
            "operation.show" => {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Show {
                    target_operation_id: String,
                }
                let params: Show = serde_json::from_value(r.params.clone())?;
                crate::operations::id(&params.target_operation_id)?;
                Ok(serde_json::to_value(
                    self.root
                        .operation(&params.target_operation_id)?
                        .ok_or_else(|| Error::new("operation_not_found", "operation not found"))?,
                )?)
            }
            _ => self.dispatch_repository(r),
        }
    }
    fn dispatch_repository(&self, r: &Request) -> Result<Value> {
        type Handler = fn(&RepositoryService, &Request) -> Result<Value>;
        let handlers: &[(&[&str], Handler)] = &[
            (crate::git_http::OPERATIONS, Self::ref_show),
            (crate::publication::OPERATIONS, Self::publication_handle),
            (crate::refs::OPERATIONS, Self::ref_delete_handle),
            (crate::artifact::OPERATIONS, Self::artifact_handle),
            (crate::lifecycle::OPERATIONS, Self::lifecycle_handle),
            (crate::candidate::OPERATIONS, Self::candidate_handle),
            (crate::workspace::OPERATIONS, Self::workspace_handle),
            (crate::retain_ref::OPERATIONS, Self::retain_ref_handle),
        ];
        for (operations, handler) in handlers {
            if operations.contains(&r.operation.as_str()) {
                return handler(self, r);
            }
        }
        if crate::repository::OPERATIONS.contains(&r.operation.as_str()) {
            return self.repositories.handle(r);
        }
        Err(Error::new(
            "unsupported_feature",
            "operation is not implemented or enabled",
        ))
    }
    /// Bounded spawn probe plus task pressure; callable without repository state.
    pub fn health(&self) -> Value {
        let process = crate::health::ProcessHealth::sample();
        let probe = self.repositories.runner.run_with(
            self.root.path(),
            &["--version".into()],
            &[],
            &[],
            std::time::Duration::from_secs(2),
        );
        let error = match probe {
            Ok(output) if output.status.success() => None,
            Ok(_) => Some("git_failed".to_string()),
            Err(error) => Some(error.code),
        };
        let status = if error.is_some() {
            "unhealthy"
        } else {
            process.status
        };
        json!({"status":status,"process":process,"git_error_code":error})
    }
    pub fn capabilities(&self) -> Value {
        let git_verification =
            match crate::git::capabilities::cached_report(&self.root, &self.repositories.runner) {
                Ok(Some(report)) => json!({"status":"verified","report":report}),
                Ok(None) => json!({"status":"unverified","probe_on":"repo.register"}),
                Err(error) => json!({"status":"unavailable","error_code":error.code}),
            };
        // Labels only: profile paths, scope and material are never reported.
        let (credential_profile_labels, credential_profile_config) =
            match self.repositories.credential_profile_labels() {
                Ok(labels) => (labels, "available"),
                Err(_) => (Vec::new(), "invalid_configuration"),
            };
        let mut operations = vec![
            "capabilities",
            LFS_PROBE,
            LFS_FETCH,
            LFS_READ,
            "operation.show",
            "service.metrics",
            "service.health",
            "service.limits",
        ];
        operations.extend(crate::repository::OPERATIONS);
        operations.extend(crate::retain_ref::OPERATIONS);
        operations.extend(crate::workspace::OPERATIONS);
        operations.extend(crate::candidate::OPERATIONS);
        operations.extend(crate::artifact::OPERATIONS);
        operations.extend(crate::lifecycle::OPERATIONS);
        operations.extend(crate::publication::OPERATIONS);
        operations.extend(crate::refs::OPERATIONS);
        operations.extend(crate::git_http::OPERATIONS);
        let admission = self.repositories.runner.admission.limits();
        json!({"protocol_version":1,"state_format_version":1,"artifact_format_version":1,
            "version":env!("CARGO_PKG_VERSION"),"operations":operations,
            "limits":{"request_bytes":1048576,"response_bytes":8388608,"batch_items":100,"candidate_sources":64,"admission":admission,
                "connections":admission.max_connections,"request_admission":admission.max_admitted_requests,"concurrent_reads":admission.max_read_requests,"concurrent_mutations":admission.max_mutation_requests,"socket_io_workers":aq_git_protocol::SOCKET_IO_WORKERS,"cache_bytes":16777216,"cache_entries":4096,
                "query_response_bytes":65536,"diff_patch_bytes":crate::repository::DIFF_PATCH_MAX_BYTES,
                "diff_patch_max_paths":crate::repository::DIFF_PATCH_MAX_PATHS,"diff_patch_path_bytes":crate::repository::DIFF_PATCH_PATH_BYTES,
                "blob_bytes":crate::repository::BLOB_MAX_BYTES,"batch_response_bytes":1048576,"git_child_waiters":admission.max_child_waiters,
                "lfs_inventory_bytes":crate::repository::LFS_INVENTORY_MAX_BYTES,"lfs_pointer_bytes":crate::lfs::LFS_POINTER_MAX_BYTES,
                "attribute_files_per_tree":crate::lfs::MAX_ATTRIBUTE_FILES,"attribute_file_bytes":crate::lfs::MAX_ATTRIBUTE_FILE_BYTES,
                "artifact":self.artifact_limits().map(|v|serde_json::to_value(v).unwrap_or(Value::Null)).unwrap_or_else(|e|json!({"configuration_error":e.code}))},
            "git":{"object_formats":["sha1"],"persistent_object_readers":true,"checkout_profile":"no_attributes_v1","metadata_attributes":["whitespace_diagnostics_v1","lfs_pointers_v1"],"feature_profiles":["no_attributes_v1","lfs_v1"],"lfs":{"pointer_discovery":true,"smudge":false,"fetch":true,"read":"verified_raw_v1","push":true,"source_exchange":"verified_range_v1","source_inventory":"retained_revision_v1"},"checkpoint_author":true,"direct_submodules":"committed_declarations_v1","gitlink_protection":"authorized_pin_update_v1","historical_child_retention":"authorized_commit_v1","credential_profiles":true,"credential_profile_labels":credential_profile_labels,"credential_profile_config":credential_profile_config,"verification":git_verification,"process_limits":self.repositories.runner.limits(),
                "unsupported_features":["shallow","partial","submodules","attributes","signing","pruning"]},
            "publication":{"target_prefixes":true,"update_modes":["fast_forward","replace"],"ref_delete":true,"rejection_classes":crate::publication::rejection::RejectionClass::ALL},
            "capability_tokens":[crate::publication::rejection::CLASSIFICATION_CAPABILITY],
            "direct_only_operations":["recovery.clear-fence"],"performance_acceptance":"not_certified"})
    }
}

fn validate_limits(limits: &crate::git::GitLimits) -> Result<()> {
    let valid_process_budget =
        (1..=256).contains(&limits.max_children) && !limits.timeout.is_zero();
    let valid_byte_limits = limits.max_output_bytes > 0 && limits.max_address_space_bytes > 0;
    if !valid_process_budget || !valid_byte_limits {
        return Err(Error::new(
            "invalid_request",
            "invalid administrator Git limits",
        ));
    }
    Ok(())
}

fn has_registered_binding(root: &StateRoot) -> Result<bool> {
    let entries = match std::fs::read_dir(root.path().join("repositories")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let mut found = false;
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_symlink() {
            return Err(Error::new("invalid_path", "symlink in repository registry"));
        }
        found |= entry.path().join("binding.json").exists();
    }
    Ok(found)
}

fn probe_registered_git(root: &StateRoot, runner: &GitRunner) -> Result<()> {
    let fingerprint = crate::git::capabilities::executable_fingerprint(runner)?;
    let prior = root.read_json::<Value>("git-probe-intent.json")?;
    let id = prior
        .as_ref()
        .filter(|v| v["fingerprint"] == fingerprint)
        .and_then(|v| v["operation_id"].as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    root.write_json(
        "git-probe-intent.json",
        &json!({"operation_id":id,"fingerprint":fingerprint}),
    )?;
    let _deadline = crate::git::DeadlineScope::new(std::time::Duration::from_secs(30));
    crate::git::capabilities::probe(root, runner, &id)?;
    Ok(())
}

pub(crate) fn is_terminal_mutation_error(error: &Error) -> bool {
    terminal_mutation_error(error)
        && !matches!(
            error.code.as_str(),
            "lfs_credentials_unavailable"
                | "lfs_grant_revoked"
                | "lfs_remote_denied"
                | "lfs_object_unavailable"
                | "lfs_object_corrupt"
        )
}

fn terminal_mutation_error(error: &Error) -> bool {
    let known_outcome =
        error.details["restart_required"] != true && error.details["remote_effect_unknown"] != true;
    let terminal_code = ![
        "io_error",
        "state_io",
        "state_not_found",
        "deadline_exceeded",
        "operation_indeterminate",
        "idempotency_conflict",
        "recovery_blocked",
        "git_failed",
        "git_spawn",
        "git_wait",
        "git_timeout",
        "output_limit",
        "storage_limit",
        "limit_exceeded",
        "overloaded",
    ]
    .contains(&error.code.as_str());
    known_outcome && terminal_code
}
