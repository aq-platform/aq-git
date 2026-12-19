use super::*;

pub(super) struct PublicationAttempt<'a> {
    pub(super) service: &'a RepositoryService,
    pub(super) binding: &'a Binding,
    pub(super) op: &'a str,
}
impl Publish {
    pub(super) fn validate(&self, b: &Binding) -> Result<()> {
        if !self.has_source_ref() {
            if self.expected_source.is_some() {
                return Err(Error::new(
                    "invalid_request",
                    "expected_source requires source_ref",
                ));
            }
            operations::id(&self.candidate_id)?;
        }
        operations::oid(&self.expected_old)?;
        aq_git_protocol::validate_ref(&self.target).map_err(|e| Error::new(e.code, e.message))?;
        if self.target.starts_with(crate::git_http::TRY_PREFIX) {
            return Err(Error::new(
                "unsupported_feature",
                "try refs are never published",
            ));
        }
        match (b.target_scope(&self.target), self.update) {
            (None, _) => {
                return Err(Error::new(
                    "unsupported_feature",
                    "destination is not an allowed publication branch",
                ));
            }
            (Some(TargetScope::Exact), UpdateMode::Replace) => {
                return Err(Error::new(
                    "unsupported_feature",
                    "replace updates are limited to allowed target prefixes",
                ));
            }
            _ => {}
        }
        Ok(())
    }
}
impl PublicationAttempt<'_> {
    pub(super) fn publish(&self, params: Publish, deadline_ms: Option<u64>) -> Result<Value> {
        let b = self.binding;
        let op = self.op;
        let mut publication = self.load(params)?;
        if publication.version != 1 || publication.binding_generation != b.binding_generation {
            return Err(Error::new(
                "state_incompatible",
                "publication record or binding is incompatible",
            ));
        }
        if let Some(result) = publication.result.clone() {
            return self.service.finish_publication(
                &mut publication.clone(),
                &publication.state,
                result,
            );
        }
        self.service.acquire_target(&publication)?;
        if let Some(candidate) = publication.retained_candidate() {
            self.service.root.acquire_dependency(candidate, op)?;
        }
        let journal = self
            .service
            .root
            .operation(op)?
            .ok_or_else(|| Error::new("operation_not_found", "missing publication intent"))?;
        if journal.phase == "dispatched"
            || matches!(publication.state.as_str(), "dispatched" | "indeterminate")
        {
            publication.state = "indeterminate".into();
            self.service.save_publication(&publication)?;
            return Err(Error::new(
                "operation_indeterminate",
                "publication was dispatched; reconcile before any new attempt",
            )
            .details(json!({"operation_id":op,"target":publication.target})));
        }
        if let Some(result) = self.preflight(&mut publication)? {
            return Ok(result);
        }
        if let Err(error) = self.upload_lfs(&mut publication, deadline_ms) {
            if crate::service::is_terminal_mutation_error(&error) {
                self.reject_preflight(&mut publication, &error.code)?;
            }
            return Err(error);
        }
        let current = self
            .service
            .root
            .operation(op)?
            .ok_or_else(|| Error::new("operation_not_found", "missing publication intent"))?;
        self.push(&mut publication, current, deadline_ms)
    }
    fn load(&self, params: Publish) -> Result<PublicationRecord> {
        let b = self.binding;
        let repo = &b.repository_id;
        let op = self.op;
        let existing: Option<PublicationRecord> = self
            .service
            .root
            .read_json(format!("repositories/{repo}/publications/{op}.json"))?;
        if let Some(record) = existing {
            return Ok(record);
        }
        let publication = if params.has_source_ref() {
            self.service.ref_publication(b, op, &params)?
        } else {
            self.prepare_candidate(params)?
        };
        self.service.save_publication(&publication)?;
        Ok(publication)
    }
    fn prepare_candidate(&self, params: Publish) -> Result<PublicationRecord> {
        let b = self.binding;
        let repo = &b.repository_id;
        let expected = params.expected_old.hex.as_str();
        let candidate = self.service.candidate_record(repo, &params.candidate_id)?;
        if candidate.state != "ready" || candidate.binding_generation != b.binding_generation {
            return Err(Error::new(
                "conflicted",
                "publication requires a ready candidate in the current binding",
            ));
        }
        self.service.active_handle(repo, &params.candidate_id)?;
        // A replacement lease compares the remote value only; the old head
        // need not be local or related to the candidate.
        let fast_forward = params.update.is_fast_forward();
        if fast_forward && !absent(expected) {
            self.service.commit_exists(repo, expected)?;
            if !self.service.ancestor_at(
                &self.service.repositories.pool_path(repo),
                expected,
                &candidate.prefix,
            )? {
                return Err(Error::new(
                    "target_moved",
                    "candidate is not a fast-forward of the explicit expected old revision",
                ));
            }
        }
        if candidate.pin_update.is_none() {
            let reference = if fast_forward && !absent(expected) {
                expected
            } else {
                candidate.base.as_str()
            };
            let pool = self.service.repositories.pool_path(repo);
            crate::gitlinks::check_final(
                &mut |args| self.service.git_at(&pool, args),
                reference,
                &candidate.prefix,
                None,
            )?;
        }
        Ok(self.candidate_intent(params, candidate.prefix))
    }

    fn candidate_intent(&self, params: Publish, commit: String) -> PublicationRecord {
        let b = self.binding;
        let repo = &b.repository_id;
        let op = self.op;
        let expected = params.expected_old.hex.as_str();
        PublicationRecord {
            version: 1,
            operation_id: op.into(),
            repository_id: repo.into(),
            binding_generation: b.binding_generation,
            candidate_id: params.candidate_id,
            candidate: commit,
            target: params.target,
            expected_old: expected.into(),
            update: params.update,
            state: "preparing".into(),
            result: None,
            resolved_by: None,
            source_ref: None,
            lfs_receipt: None,
        }
    }
    fn preflight(&self, publication: &mut PublicationRecord) -> Result<Option<Value>> {
        let b = self.binding;
        let op = self.op;
        let (observed, observed_at) = match self.service.publication_observe(b, publication, op) {
            Ok(observation) => observation,
            Err(error) if error.code == "remote_auth_failed" => {
                self.reject_preflight(publication, "remote_auth_failed")?;
                return Err(error);
            }
            Err(error) => {
                let mut result = json!({"outcome": "rejected", "reason": "preflight_observation_unavailable", "dispatched": false});
                if error.details.is_object() {
                    result["observation_error_details"] = error.details;
                }
                return self
                    .service
                    .finish_publication(publication, "rejected", result)
                    .map(Some);
            }
        };
        // An absent-lease creation never treats an existing branch as present.
        if !absent(&publication.expected_old)
            && self.service.publication_present(publication, &observed)?
        {
            return self.service.finish_publication(publication,"already_present",json!({"outcome":"already_present","observed_target":operations::wire_oid(&observed),"observed_at":observed_at,"caused_by_this_operation":false})).map(Some);
        }
        if observed != publication.expected_old {
            let mut result = json!({"outcome":"rejected","reason":"target_moved","observed_target":operations::wire_oid(&observed),"observed_at":observed_at,"expected_old":operations::wire_oid(&publication.expected_old)});
            if let Some(pin) = self.divergent_pin(publication, &observed)? {
                result["divergent_pin"] = pin;
            }
            return self
                .service
                .finish_publication(publication, "rejected", result)
                .map(Some);
        }
        if let Err(error) = self.check_pin_update(publication, &observed) {
            self.reject_preflight(publication, &error.code)?;
            return Err(error);
        }
        Ok(None)
    }

    // Check the live lease before dispatch, including after a restart during
    // preparation. A replacement branch can have a different pin from main.
    fn check_pin_update(&self, publication: &PublicationRecord, observed: &str) -> Result<()> {
        let Some(id) = publication.retained_candidate() else {
            return Ok(());
        };
        let repo = &publication.repository_id;
        let candidate = self.service.candidate_record(repo, id)?;
        let Some(update) = &candidate.pin_update else {
            return Ok(());
        };
        self.service
            .authorize_pin_update(repo, &candidate.base, update)?;
        let reference = if absent(observed) {
            &candidate.base
        } else {
            observed
        };
        let pool = self.service.repositories.pool_path(repo);
        crate::gitlinks::check_final(
            &mut |args| self.service.git_at(&pool, args),
            reference,
            &publication.candidate,
            Some(update),
        )
    }
    /// For a pin-update candidate, the observed target's pin at the protected
    /// path next to the expected old and delivered pins. The candidate stays.
    fn divergent_pin(
        &self,
        publication: &PublicationRecord,
        observed: &str,
    ) -> Result<Option<Value>> {
        let Some(candidate) = publication.retained_candidate() else {
            return Ok(None);
        };
        let repo = &publication.repository_id;
        let Some(update) = self.service.candidate_record(repo, candidate)?.pin_update else {
            return Ok(None);
        };
        let pool = self.service.repositories.pool_path(repo);
        let actual = if absent(observed) {
            None
        } else {
            crate::gitlinks::entry_at(
                &mut |args| self.service.git_at(&pool, args),
                observed,
                &update.path,
            )
            .ok()
            .flatten()
            .filter(|(mode, _)| mode == "160000")
            .map(|(_, oid)| operations::wire_oid(&oid))
        };
        Ok(Some(
            json!({"path":update.path,"expected_old":update.old_oid,"observed":actual,"delivered":update.delivered_oid}),
        ))
    }
    fn reject_preflight(&self, publication: &mut PublicationRecord, reason: &str) -> Result<Value> {
        self.service.finish_publication(
            publication,
            "rejected",
            json!({"outcome": "rejected", "reason": reason, "dispatched": false}),
        )
    }

    fn publication_exclusions(&self, publication: &PublicationRecord) -> Result<Vec<String>> {
        let repo = &publication.repository_id;
        let mut exclude = Vec::new();
        if !absent(&publication.expected_old)
            && self
                .service
                .commit_exists(repo, &publication.expected_old)
                .is_ok()
        {
            exclude.push(publication.expected_old.clone());
        }
        // When creating or replacing a non-main branch, exclude remote main so
        // only newly reachable commits are scanned and verified for upload.
        if publication.target != crate::git_http::MAIN_REF
            && (absent(&publication.expected_old) || publication.update == UpdateMode::Replace)
            && let Some(remote_main) = self.service.observe_remote_ref(
                self.binding,
                repo,
                crate::git_http::MAIN_REF,
                self.op,
                "main",
            )?
            && !exclude.contains(&remote_main)
        {
            exclude.push(remote_main);
        }
        Ok(exclude)
    }

    fn upload_lfs(
        &self,
        publication: &mut PublicationRecord,
        deadline_ms: Option<u64>,
    ) -> Result<()> {
        let b = self.binding;
        let op = self.op;
        let repo = &publication.repository_id;
        let pool = self.service.repositories.pool_path(repo);
        let exclude = self.publication_exclusions(publication)?;
        let coverage = self.service.lfs_publication_coverage(
            &pool,
            &publication.candidate,
            &exclude,
            b.allow_lfs(),
        )?;
        if coverage.objects.is_empty() {
            return Ok(());
        }
        let current = self
            .service
            .root
            .operation(op)?
            .ok_or_else(|| Error::new("operation_not_found", "missing publication intent"))?;
        if current.metadata["lfs_range"].is_null() {
            self.service.record_pending_lfs(op, &coverage)?;
        }
        coverage.require_available(self.service, repo)?;
        let remote = b
            .remote_url
            .as_deref()
            .ok_or_else(lfs_push_https_required)?;
        if remote.contains('\\') {
            return Err(lfs_push_https_required());
        }
        crate::git::credentials::https_scope(remote).map_err(|_| lfs_push_https_required())?;
        let auth = crate::git::credentials::RemoteAuth::load_lfs(
            &self.service.root,
            self.service.repositories.credential_profiles.as_deref(),
            b,
        )?;
        let transfer_dir = self
            .service
            .root
            .create_dir(format!("repositories/{repo}/lfs-transfer"))?;
        let sandbox = tempfile::Builder::new()
            .prefix("push-")
            .tempdir_in(transfer_dir)?;
        let timeout = Duration::from_millis(deadline_ms.unwrap_or(300_000).min(300_000));
        self.service.repositories.runner.push_lfs(
            sandbox.path(),
            &pool,
            remote,
            &publication.candidate,
            &auth,
            (&coverage.objects, timeout),
        )?;
        let mut receipt = coverage.receipt(&json!({
            "repository_id": repo,
            "binding_generation": b.binding_generation,
            "target": publication.target,
            "expected_old": operations::wire_oid(&publication.expected_old),
            "candidate": operations::wire_oid(&publication.candidate),
            "operation_id": op,
        }))?;
        let bytes = coverage
            .objects
            .values()
            .try_fold(0_u64, |sum, &size| sum.checked_add(size))
            .ok_or_else(|| Error::new("limit_exceeded", "LFS publication byte total overflow"))?;
        receipt["bytes"] = json!(bytes);
        publication.lfs_receipt = Some(receipt);
        self.service.save_publication(publication)?;
        Ok(())
    }

    fn push(
        &self,
        publication: &mut PublicationRecord,
        current: crate::state::OperationRecord,
        deadline_ms: Option<u64>,
    ) -> Result<Value> {
        let b = self.binding;
        let op = self.op;
        // This durable phase is the non-redispatch boundary, even if spawning fails.
        let mut metadata = if current.metadata.is_object() {
            current.metadata
        } else {
            json!({})
        };
        metadata["target"] = json!(publication.target);
        metadata["candidate"] = json!(publication.candidate);
        metadata["expected_old"] = json!(publication.expected_old);
        self.service
            .root
            .advance_operation(op, current.generation, "dispatched", metadata)?;
        publication.state = "dispatched".into();
        self.service.save_publication(publication)?;
        let args = push_args(publication, b);
        let pushed = self.service.repositories.remote_run(
            b,
            &args,
            Duration::from_millis(deadline_ms.unwrap_or(300_000).min(300_000)),
        );
        let output = match pushed {
            Ok(output) => output,
            Err(error) => {
                publication.state = "indeterminate".into();
                self.service.save_publication(publication)?;
                if error.code == "remote_auth_failed" {
                    return Err(merge_details(
                        error,
                        json!({"remote_effect_unknown":true,"dispatched":true}),
                    ));
                }
                return Err(Error::new(
                    "operation_indeterminate",
                    "remote push outcome is unknown; no automatic redispatch",
                ));
            }
        };
        self.acknowledge(publication, output)
    }
    fn acknowledge(
        &self,
        publication: &mut PublicationRecord,
        output: crate::git::credentials::RemoteOutput,
    ) -> Result<Value> {
        if let Some((flag, class)) = acknowledgement_flag(publication, &output.stdout) {
            let applied = applied_update(flag, publication);
            if applied && output.status.success() {
                let candidate = publication.candidate.clone();
                let mut result = json!({"outcome":"applied","target":publication.target,"old":operations::wire_oid(&publication.expected_old),"new":operations::wire_oid(&candidate),"acknowledged_at":chrono::Utc::now().to_rfc3339()});
                if let Some(lfs) = publication.lfs_receipt.clone() {
                    result["lfs"] = lfs;
                }
                return self
                    .service
                    .finish_publication(publication, "applied", result);
            }
            if flag == b'=' && output.status.success() {
                let candidate = publication.candidate.clone();
                return self.service.finish_publication(publication,"already_present",json!({"outcome":"already_present","observed_target":operations::wire_oid(&candidate),"observed_at":chrono::Utc::now().to_rfc3339(),"caused_by_this_operation":false}));
            }
            if flag == b'!' {
                return self.service.finish_publication(publication,"rejected",json!({"outcome":"rejected","reason":"remote_rejected","rejection_class":class,"observed_at":chrono::Utc::now().to_rfc3339()}));
            }
        }
        publication.state = "indeterminate".into();
        self.service.save_publication(publication)?;
        let error = Error::new(
            "operation_indeterminate",
            "push did not provide an unambiguous target acknowledgement",
        );
        Err(match output.failure {
            Some(failure) => error.details(failure.to_details()),
            None => error,
        })
    }
}
fn acknowledgement_flag(
    publication: &PublicationRecord,
    bytes: &[u8],
) -> Option<(u8, RejectionClass)> {
    let expected_refspec = format!("{}:{}", publication.candidate, publication.target);
    let outcomes = bytes
        .split(|b| *b == b'\n')
        .filter_map(|line| {
            flag_for_target(
                line,
                expected_refspec.as_bytes(),
                publication.target.as_bytes(),
            )
        })
        .collect::<Vec<_>>();
    match outcomes.as_slice() {
        [ack] => Some(*ack),
        _ => None,
    }
}

fn applied_update(flag: u8, publication: &PublicationRecord) -> bool {
    match flag {
        b' ' => true,
        b'+' => publication.update == UpdateMode::Replace,
        b'*' => absent(&publication.expected_old),
        _ => false,
    }
}

fn push_args(publication: &PublicationRecord, b: &Binding) -> Vec<String> {
    vec![
        "push".into(),
        "--porcelain".into(),
        "--no-verify".into(),
        format!(
            "--force-with-lease={}:{}",
            publication.target,
            if absent(&publication.expected_old) {
                ""
            } else {
                &publication.expected_old
            }
        ),
        b.remote_url.clone().unwrap(),
        format!("{}:{}", publication.candidate, publication.target),
    ]
}

fn flag_for_target(
    line: &[u8],
    expected_refspec: &[u8],
    expected_target: &[u8],
) -> Option<(u8, RejectionClass)> {
    let mut fields = line.split(|b| *b == b'\t');
    let flag = fields.next()?;
    let refspec = fields.next()?;
    let summary = fields.next()?;
    let target = refspec.rsplit(|b| *b == b':').next()?;
    let target_matches = refspec == expected_refspec && target == expected_target;
    let valid = flag.len() == 1 && !summary.is_empty();
    if !target_matches || !valid {
        return None;
    }
    // A rejection with extra fields is malformed evidence and stays unknown.
    let class = if flag[0] == b'!' && fields.next().is_none() {
        RejectionClass::from_summary(summary)
    } else {
        RejectionClass::Unknown
    };
    Some((flag[0], class))
}

fn merge_details(mut error: Error, extra: Value) -> Error {
    let mut map = match error.details {
        Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    if let Value::Object(extra_map) = extra {
        map.extend(extra_map);
    }
    error.details = Value::Object(map);
    error
}

fn lfs_push_https_required() -> Error {
    Error::new(
        "unsupported_feature",
        "Upstream Git LFS push requires a bound HTTPS remote",
    )
}
