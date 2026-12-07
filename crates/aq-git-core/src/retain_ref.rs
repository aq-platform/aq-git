//! `repo.retain_ref`: sync one allowed ref from the remote and retain its head.
//!
//! One idempotent central-mode mutation that does the work of `repo.sync` for a
//! single ref and then pins a retention handle on exactly the synced head commit
//! (what `workspace.create` -> `workspace.checkpoint` -> `workspace.retire` does
//! today, without the workspace). The handle is the operation id, like a
//! checkpoint handle. When the head has not changed since the last retained sync
//! of that ref and that handle is still live, the existing handle is returned.
use crate::{
    Error, Result, operations,
    repository::Binding,
    service::RepositoryService,
    state::{RetentionRecord, RetentionRef, RetentionState},
};
use aq_git_protocol::{REPO_RETAIN_REF, Request};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const OPERATIONS: &[&str] = &[REPO_RETAIN_REF];
/// Retention resource kind recorded on the handle.
const RESOURCE: &str = "retained_ref";
const OBSERVED: &str = "retained_ref_observed";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    #[serde(rename = "ref")]
    name: String,
}
/// Exact observation saved for replay or for reusing a ref's last live pin.
#[derive(Serialize, Deserialize)]
struct RetainedRef {
    format_version: u32,
    #[serde(rename = "ref")]
    name: String,
    binding_generation: u64,
    head: String,
    retention_handle: String,
    synced_at_ms: i64,
}

impl RetainedRef {
    fn answer(&self, handle: &str) -> Value {
        json!({"ref": self.name, "head": operations::wire_oid(&self.head),
               "retention_handle": handle, "synced_at_ms": self.synced_at_ms})
    }

    fn matches(&self, other: &Self) -> bool {
        (
            self.format_version,
            &self.name,
            self.binding_generation,
            &self.head,
        ) == (
            other.format_version,
            &other.name,
            other.binding_generation,
            &other.head,
        )
    }

    fn reference(&self) -> RetentionRef {
        RetentionRef {
            name: format!("refs/aq-git/retained/{}", self.retention_handle),
            oid: self.head.clone(),
        }
    }
}

impl RepositoryService {
    pub(crate) fn retain_ref_handle(&self, r: &Request) -> Result<Value> {
        let p: Params = serde_json::from_value(r.params.clone())?;
        aq_git_protocol::validate_ref(&p.name).map_err(|e| Error::new(e.code, e.message))?;
        if !p.name.starts_with("refs/heads/") {
            return Err(Error::new("invalid_request", "ref must be a branch"));
        }
        let repo = r
            .repository_id
            .as_deref()
            .ok_or_else(|| Error::new("invalid_request", "repository_id required"))?;
        let lifecycle = self.repositories.repository_lifecycle(repo);
        let lease = crate::git::read_with_deadline(&lifecycle)?;
        let binding = self.repositories.checked_binding(r)?;
        if binding.mode != "central" {
            return Err(Error::new(
                "unsupported_feature",
                "Worker synchronization uses artifact import",
            ));
        }
        if !binding.allowed_refs.contains(&p.name) {
            return Err(Error::new(
                "invalid_request",
                "Requested ref is not in the binding's allowed_refs",
            ));
        }
        let observation = self.observe_retained_ref(r, &binding, p.name)?;
        let state_path = format!(
            "repositories/{repo}/retained-refs/{}.json",
            hex::encode(Sha256::digest(observation.name.as_bytes()))
        );
        // A retry that already installed its own pin must finish with that pin.
        let resume_pin = self
            .root
            .retention(&observation.retention_handle)?
            .is_some();
        if !resume_pin
            && let Some(answer) = self.reuse_retained_head(repo, &state_path, &observation)?
        {
            return Ok(answer);
        }

        // New pins still share mutation coordination. Acquire the locks in the
        // same order as mutations that take an exclusive lifecycle lease.
        drop(lease);
        let lock = Self::lock(&self.mutation_locks, repo);
        let _mutation = crate::git::lock_with_deadline(&lock)?;
        let _lease = crate::git::read_with_deadline(&lifecycle)?;
        if self.repositories.checked_binding(r)?.binding_generation
            != observation.binding_generation
        {
            return Err(Error::new(
                "binding_conflict",
                "Retain observation belongs to another binding generation",
            ));
        }
        if !resume_pin
            && let Some(answer) = self.reuse_retained_head(repo, &state_path, &observation)?
        {
            return Ok(answer);
        }
        self.pin_observed_head(repo, &state_path, &observation)
    }

    fn observe_retained_ref(
        &self,
        r: &Request,
        binding: &Binding,
        name: String,
    ) -> Result<RetainedRef> {
        let op = operations::opid(r)?;
        let operation = self
            .root
            .operation(op)?
            .ok_or_else(|| Error::new("recovery_blocked", "Retain operation has no journal"))?;
        if operation.phase == OBSERVED {
            let saved: RetainedRef = serde_json::from_value(operation.metadata)?;
            if saved.format_version != 1 || saved.name != name || saved.retention_handle != op {
                return Err(Error::new(
                    "recovery_blocked",
                    "Retain observation differs from durable intent",
                ));
            }
            if saved.binding_generation != binding.binding_generation {
                return Err(Error::new(
                    "binding_conflict",
                    "Retain observation belongs to another binding generation",
                ));
            }
            return Ok(saved);
        }

        // Use the same fetch as repo.sync, including coalesced observations.
        let mut sync = r.clone();
        sync.operation = "repo.sync".into();
        sync.params = json!({"refs":[name]});
        let observation = self.repositories.sync_for_retention(&sync, binding)?;
        let owns_sync_intent = observation["observation_id"].as_str() == Some(op);
        if observation["binding_generation"].as_u64() != Some(binding.binding_generation) {
            return Err(Error::new(
                "binding_conflict",
                "Retain observation belongs to another binding generation",
            ));
        }
        let head = observation["refs"][&name]
            .as_str()
            .ok_or_else(|| {
                Error::new("object_unavailable", "Remote does not advertise the ref")
                    .details(json!({"ref":name}))
            })?
            .to_owned();
        // Legacy sync results can only attest to the lower bound of the
        // observation interval. Completion can be arbitrarily later on replay.
        let synced_at_ms = observation["advertised_at_ms"]
            .as_i64()
            .or_else(|| observation["started_at_ms"].as_i64())
            .ok_or_else(|| {
                Error::new("recovery_blocked", "Observation has no advertisement time")
            })?;
        let observation = RetainedRef {
            format_version: 1,
            name,
            binding_generation: binding.binding_generation,
            head,
            retention_handle: op.into(),
            synced_at_ms,
        };
        // The sync owner already has a durable result under this operation ID.
        // Persist the observation separately for callers that shared its flight.
        if !owns_sync_intent {
            self.root.advance_operation(
                op,
                operation.generation,
                OBSERVED,
                serde_json::to_value(&observation)?,
            )?;
        }
        Ok(observation)
    }

    fn reuse_retained_head(
        &self,
        repo: &str,
        path: &str,
        observation: &RetainedRef,
    ) -> Result<Option<Value>> {
        let last: Option<RetainedRef> = self.root.read_json(path)?;
        let Some(last) = last.filter(|last| last.matches(observation)) else {
            return Ok(None);
        };
        let reference = last.reference();
        let matches_pin = |pin: &RetentionRecord| {
            pin.id == last.retention_handle
                && pin.repository_id == repo
                && pin.binding_generation == last.binding_generation
                && pin.resource == RESOURCE
                && pin.state == RetentionState::Active
                && pin.refs == std::slice::from_ref(&reference)
        };
        let Some(pin) = self
            .root
            .retention(&last.retention_handle)?
            .filter(matches_pin)
        else {
            return Ok(None);
        };
        if let Err(error) = self.verify_retention_refs(&pin) {
            return match error.code.as_str() {
                "recovery_blocked" | "object_unavailable" => Ok(None),
                _ => Err(error),
            };
        }

        // Git verification runs outside the state lock. Linearize reuse against
        // begin_release and retained-head updates by checking both records again.
        let _state = crate::git::lock_with_deadline(&self.root.inner.mutex)?;
        let latest: Option<RetainedRef> = self.root.read_json(path)?;
        let Some(mut latest) = latest.filter(|latest| {
            latest.matches(&last) && latest.retention_handle == last.retention_handle
        }) else {
            return Ok(None);
        };
        if !self
            .root
            .retention(&latest.retention_handle)?
            .is_some_and(|pin| matches_pin(&pin))
        {
            return Ok(None);
        }
        if latest.synced_at_ms < observation.synced_at_ms {
            latest.synced_at_ms = observation.synced_at_ms;
            self.root.write_json(path, &latest)?;
        }
        Ok(Some(observation.answer(&latest.retention_handle)))
    }

    fn pin_observed_head(
        &self,
        repo: &str,
        path: &str,
        observation: &RetainedRef,
    ) -> Result<Value> {
        let _heavy = self.repositories.heavy_budget.acquire()?;
        let op = observation.retention_handle.as_str();
        self.commit_exists(repo, &observation.head)?;
        self.pin(operations::Pin {
            repo,
            generation: observation.binding_generation,
            handle: op,
            resource: RESOURCE,
            refs: vec![observation.reference()],
        })?;
        // A stale replay of an older operation must not move the record backwards.
        let _state = crate::git::lock_with_deadline(&self.root.inner.mutex)?;
        let last: Option<RetainedRef> = self.root.read_json(path)?;
        if last.is_none_or(|last| {
            last.binding_generation != observation.binding_generation
                || last.synced_at_ms < observation.synced_at_ms
                || last.synced_at_ms == observation.synced_at_ms && last.matches(observation)
        }) {
            self.root.write_json(path, observation)?;
        }
        Ok(observation.answer(op))
    }
}
