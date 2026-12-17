use super::*;
use aq_git_protocol::{ObjectId, REPO_RETAIN_COMMIT};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommitParams {
    repository_identity: String,
    commit: ObjectId,
    #[serde(rename = "ref")]
    name: Option<String>,
    retention_handle: Option<String>,
}

impl RepositoryService {
    /// Retain an exact authorized child revision. A declaration URL is never a
    /// source: coverage must come from a registered ref or a live child handle.
    pub(super) fn retain_commit(&self, r: &Request) -> Result<Value> {
        let p: CommitParams = serde_json::from_value(r.params.clone())?;
        let commit = operations::oid(&p.commit)?;
        if p.name.is_some() == p.retention_handle.is_some() {
            return Err(Error::new(
                "invalid_request",
                "supply exactly one ref or retention_handle",
            ));
        }
        if let Some(name) = &p.name {
            aq_git_protocol::validate_ref(name).map_err(|e| Error::new(e.code, e.message))?;
            if !name.starts_with("refs/heads/") {
                return Err(Error::new("invalid_request", "child ref must be a branch"));
            }
        }
        if let Some(handle) = &p.retention_handle {
            operations::id(handle)?;
        }
        let repo = r
            .repository_id
            .as_deref()
            .ok_or_else(|| Error::new("invalid_request", "repository_id required"))?;
        let op = operations::opid(r)?;
        let lifecycle = self.repositories.repository_lifecycle(repo);
        let lease = crate::git::read_with_deadline(&lifecycle)?;
        let binding = self.repositories.checked_binding(r)?;
        if p.repository_identity != binding.identity {
            return Err(Error::new(
                "binding_conflict",
                "requested child identity differs from binding",
            ));
        }
        // Only synchronize an explicitly allowed branch, never fetch an OID.
        let observed = if let Some(name) = &p.name {
            if binding.mode != "central" || !binding.allowed_refs.contains(name) {
                return Err(Error::new(
                    "invalid_request",
                    "requested child ref is not authorized",
                ));
            }
            if self.root.retention(op)?.is_none() {
                let mut sync = r.clone();
                sync.operation = "repo.sync".into();
                sync.params = json!({"refs":[name]});
                let observation = self.repositories.sync_for_retention(&sync, &binding)?;
                Some(
                    observation["refs"][name]
                        .as_str()
                        .ok_or_else(|| {
                            Error::new("object_unavailable", "authorized child ref is unavailable")
                        })?
                        .to_owned(),
                )
            } else {
                None
            }
        } else {
            None
        };
        drop(lease);
        let lock = Self::lock(&self.mutation_locks, repo);
        let _mutation = crate::git::lock_with_deadline(&lock)?;
        let _lease = crate::git::read_with_deadline(&lifecycle)?;
        let current = self.repositories.checked_binding(r)?;
        if current.identity != binding.identity
            || current.binding_generation != binding.binding_generation
        {
            return Err(Error::new(
                "binding_conflict",
                "child binding changed during retention",
            ));
        }
        let _heavy = self.repositories.heavy_budget.acquire()?;
        let reference = RetentionRef {
            name: format!("refs/aq-git/retained/{op}"),
            oid: commit.into(),
        };
        if let Some(own) = self.root.retention(op)? {
            if own.repository_id != repo
                || own.binding_generation != binding.binding_generation
                || own.refs != [reference.clone()]
                || own.resource != "retained_commit"
                || own.state != RetentionState::Active
            {
                return Err(Error::new(
                    "recovery_blocked",
                    "exact child pin differs from durable intent",
                ));
            }
            self.verify_retention_refs(&own)?;
        } else {
            let coverage = if let Some(handle) = &p.retention_handle {
                let source = self.root.retention(handle)?.ok_or_else(|| {
                    Error::new("retention_not_found", "child source handle not found")
                })?;
                if source.repository_id != repo {
                    return Err(Error::new(
                        "retention_conflict",
                        "source handle belongs to another child repository",
                    ));
                }
                let retained = self.active_handle(repo, handle)?;
                retained.refs.into_iter().map(|r| r.oid).collect::<Vec<_>>()
            } else {
                observed.into_iter().collect()
            };
            self.commit_exists(repo, commit)?;
            let mut authorized = false;
            for head in coverage {
                authorized |=
                    self.ancestor_at(&self.repositories.pool_path(repo), commit, &head)?;
            }
            if !authorized {
                return Err(Error::new(
                    "object_unavailable",
                    "requested child commit is not covered by authorized source",
                ));
            }
            self.validate_tree_features(repo, commit)
                .map_err(closure_error)?;
            // Each consumer owns an independently releasable pin on the same
            // objects. Releasing or replaying one cannot revoke another.
            self.pin(operations::Pin {
                repo,
                generation: binding.binding_generation,
                handle: op,
                resource: "retained_commit",
                refs: vec![reference],
            })
            .map_err(closure_error)?;
        }
        debug_assert_eq!(r.operation, REPO_RETAIN_COMMIT);
        Ok(
            json!({"repository_id":repo,"repository_identity":binding.identity,"binding_generation":binding.binding_generation,"commit":p.commit,"retention_handle":op}),
        )
    }
}

fn closure_error(error: Error) -> Error {
    if error.code == "git_failed" {
        Error::new(
            "object_unavailable",
            "child object closure could not be retained",
        )
    } else {
        error
    }
}
