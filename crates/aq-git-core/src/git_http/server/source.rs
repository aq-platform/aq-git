use super::*;
use crate::{artifact::lfs::Upload, operations};
use aq_git_protocol::{LFS_READ, ObjectId, Request};
use serde::Deserialize;
use serde_json::{Value, json};

pub(super) struct Scope<'a> {
    pub(super) attempt: &'a str,
    pub(super) generation: u64,
}

fn header<'a>(head: &'a Head, name: &str) -> Result<Option<&'a str>> {
    let mut values = head.headers.iter().filter(|(key, _)| key == name);
    let first = values.next().map(|(_, value)| value.as_str());
    if values.next().is_some() {
        return Err(Error::new(
            "invalid_grant",
            "Duplicate source exchange header",
        ));
    }
    Ok(first)
}

fn invalid_grant() -> Error {
    Error::new(
        "invalid_grant",
        "Source exchange requires attempt and binding generation",
    )
}

impl<'a> Scope<'a> {
    pub(super) fn parse(head: &'a Head, grant: &Grant) -> Result<Option<Self>> {
        match (
            header(head, "aq-attempt")?,
            header(head, "aq-binding-generation")?,
        ) {
            (None, None) => Ok(None),
            (Some(attempt), Some(generation)) => {
                operations::id(attempt).map_err(|_| invalid_grant())?;
                if grant
                    .try_ref
                    .as_deref()
                    .is_some_and(|name| name.strip_prefix(TRY_PREFIX) != Some(attempt))
                {
                    return Err(invalid_grant());
                }
                let generation = generation
                    .parse()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(invalid_grant)?;
                Ok(Some(Self {
                    attempt,
                    generation,
                }))
            }
            _ => Err(invalid_grant()),
        }
    }

    fn request(&self, grant: &Grant, operation: &str, params: Value) -> Request {
        Request {
            protocol_version: 1,
            request_id: grant.operation.clone(),
            operation: operation.into(),
            operation_id: (operation == "artifact.import").then(|| grant.operation.clone()),
            repository_id: Some(grant.repository.clone()),
            expected_binding_generation: Some(self.generation),
            params,
            deadline_ms: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    artifact_handle: String,
    source: ObjectId,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadGrant {
    commit: ObjectId,
    retention_handle: String,
    inventory_sha256: String,
    sha256: String,
    size: u64,
}

impl Shared {
    pub(super) fn exchange_lfs(
        &self,
        body: RequestBody<'_>,
        out: &mut Out,
        grant: &Grant,
        route: &[&str],
    ) -> std::result::Result<(), HttpError> {
        let scope = Scope::parse(body.head, grant)?.ok_or_else(invalid_grant)?;
        match (body.head.method.as_str(), route) {
            ("POST", ["candidate"]) => self.lfs_candidate(body, out, grant, &scope),
            ("PUT", ["objects", digest]) => self.lfs_upload(body, out, grant, &scope, digest),
            ("POST", ["read"]) => self.lfs_read(body, out, grant, &scope),
            _ => Err(HttpError::new(404, "unknown source exchange route")),
        }
    }

    fn lfs_candidate(
        &self,
        body: RequestBody<'_>,
        out: &mut Out,
        grant: &Grant,
        scope: &Scope<'_>,
    ) -> std::result::Result<(), HttpError> {
        let candidate: Candidate = read_json(body, out)?;
        let request = scope.request(
            grant,
            "artifact.import",
            json!({
                "artifact_handle":candidate.artifact_handle,"attempt_id":scope.attempt,
                "base":operations::wire_oid(&grant.base),"source":candidate.source,
                "task_ref":grant.task_ref,"try_ref":grant.try_ref
            }),
        );
        self.check_source_binding(&request)?;
        let mut response = self.service.execute(request);
        response.resource_status = None;
        let status = if response.ok {
            200
        } else if response
            .error
            .as_ref()
            .is_some_and(|e| e.code == "lfs_object_unavailable")
        {
            409
        } else {
            let error = response.error.as_ref().unwrap();
            return Err(Error::new(&error.code, "Candidate source import refused").into());
        };
        // The missing list and the accepted receipt contain scoped identities
        // only. Other artifact errors may include local diagnostic details.
        json_response(out, status, &response)
    }

    fn lfs_upload(
        &self,
        body: RequestBody<'_>,
        out: &mut Out,
        grant: &Grant,
        scope: &Scope<'_>,
        digest: &str,
    ) -> std::result::Result<(), HttpError> {
        let RequestBody { head, reader } = body;
        if head.header("content-encoding").is_some()
            || head.header("content-type") != Some("application/octet-stream")
        {
            return Err(HttpError::new(415, "Expected raw application/octet-stream"));
        }
        let size: u64 = header(head, "aq-lfs-size")?
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| HttpError::new(400, "Invalid AQ-LFS-Size"))?;
        let source = header(head, "aq-lfs-source")?
            .ok_or_else(|| HttpError::new(400, "Missing AQ-LFS-Source"))?;
        let request = scope.request(grant, "artifact.import", json!({}));
        let svc = &self.service;
        let lock = RepositoryService::lock(&svc.mutation_locks, &grant.repository);
        let _mutation = crate::git::lock_with_deadline(&lock)?;
        let lifecycle = svc.repositories.repository_lifecycle(&grant.repository);
        let _lease = crate::git::read_with_deadline(&lifecycle)?;
        let binding = self.check_source_binding(&request)?;
        let _heavy = svc.repositories.heavy_budget.acquire()?;
        let mut input = http::body(
            head,
            reader,
            size.saturating_add(1).min(grant.max_push_bytes),
            Default::default(),
        )?;
        if size > grant.max_push_bytes {
            return Err(HttpError::new(
                413,
                "Object exceeds the granted upload limit",
            ));
        }
        Self::continue_if_expected(head, out)?;
        let result = svc.receive_lfs_object(
            &binding,
            scope.attempt,
            &grant.operation,
            Upload {
                base: ObjectId {
                    algorithm: "sha1".into(),
                    hex: grant.base.clone(),
                },
                source: ObjectId {
                    algorithm: "sha1".into(),
                    hex: source.into(),
                },
                sha256: digest.into(),
                size,
                task_ref: grant.task_ref.clone(),
                try_ref: grant.try_ref.clone(),
            },
            &mut input,
        )?;
        json_response(out, 200, &result)
    }

    fn lfs_read(
        &self,
        body: RequestBody<'_>,
        out: &mut Out,
        grant: &Grant,
        scope: &Scope<'_>,
    ) -> std::result::Result<(), HttpError> {
        let read: ReadGrant = read_json(body, out)?;
        let request = scope.request(grant, LFS_READ, json!({
            "attempt_id":scope.attempt,"commit":read.commit,"inventory_sha256":read.inventory_sha256,
            "source":{"kind":"retention","retention_handle":read.retention_handle},
            "sha256":read.sha256,"size":read.size
        }));
        let (response, file) = self
            .service
            .open_lfs_read(request, std::time::Instant::now());
        let Some(mut file) = file else {
            let error = response.error.unwrap();
            return Err(Error::new(error.code, error.message).into());
        };
        http::write_head(
            out,
            200,
            &[
                ("Content-Type", "application/octet-stream".into()),
                ("Cache-Control", "no-store".into()),
                ("Content-Length", read.size.to_string()),
                ("AQ-Attempt", scope.attempt.into()),
                ("AQ-Repository", grant.repository.clone()),
                ("AQ-Binding-Generation", scope.generation.to_string()),
                ("AQ-LFS-Source", read.commit.hex),
                ("AQ-LFS-Inventory", read.inventory_sha256),
                ("AQ-LFS-SHA256", read.sha256),
            ],
        )?;
        // Any failure after the header leaves a short stream for the consumer to reject.
        let _ = std::io::copy(&mut (&mut file).take(read.size), out);
        Ok(())
    }

    pub(super) fn approved_push(&self, grant: &Grant, scope: &Scope<'_>) -> Result<String> {
        let request = scope.request(grant, "artifact.import", json!({}));
        let binding = self.check_source_binding(&request)?;
        let service = &self.service;
        let journal = service.root.operation(&grant.operation)?.ok_or_else(|| {
            Error::new(
                "lfs_scope_denied",
                "No accepted source receipt for this push",
            )
        })?;
        let payload = &journal.payload;
        let receipt = journal
            .result
            .as_ref()
            .filter(|receipt| {
                journal.status == crate::state::OperationStatus::Complete
                    && payload["operation"] == "artifact.import"
                    && payload["repository_id"] == grant.repository
                    && payload["expected_binding_generation"] == binding.binding_generation
                    && payload["params"]["attempt_id"] == scope.attempt
                    && payload["params"]["task_ref"] == grant.task_ref
                    && payload["params"]["try_ref"] == json!(grant.try_ref)
                    && payload["params"]["base"] == operations::wire_oid(&grant.base)
                    && payload["params"]["source"] == receipt["source"]
                    && receipt["attempt_id"] == scope.attempt
                    && receipt["operation_id"] == grant.operation
            })
            .ok_or_else(|| {
                Error::new(
                    "lfs_scope_denied",
                    "Push differs from the accepted candidate range",
                )
            })?;
        let handle = receipt["retention_handle"]
            .as_str()
            .ok_or_else(|| Error::new("state_corrupt", "Source receipt has no handle"))?;
        let source: ObjectId = serde_json::from_value(receipt["source"].clone())?;
        let tip = operations::oid(&source)?;
        let retained = service.active_handle(&grant.repository, handle)?;
        if retained.binding_generation != binding.binding_generation
            || !retained.refs.iter().any(|r| r.oid == tip)
        {
            return Err(Error::new(
                "lfs_scope_denied",
                "Candidate source is no longer retained",
            ));
        }
        if !receipt["lfs"].is_null() {
            let coverage = service
                .retained_lfs_coverage(&grant.repository, handle)?
                .ok_or_else(|| Error::new("state_corrupt", "Accepted source lacks LFS coverage"))?;
            if coverage.receipt(&json!({
                "repository_id":grant.repository,"binding_generation":binding.binding_generation,
                "base":receipt["base"],"source":receipt["source"],"operation_id":grant.operation,
                "transfer_id":receipt["transfer_id"]
            }))? != receipt["lfs"]
            {
                return Err(Error::new(
                    "state_corrupt",
                    "Accepted source differs from its LFS coverage",
                ));
            }
            coverage.require_available(service, &grant.repository)?;
            // Write before receive-pack can move a branch. Collection uses a
            // marker only while the named branch actually points at this tip.
            service.root.write_json(
                format!(
                    "repositories/{}/lfs-visible/{}.json",
                    grant.repository, grant.operation
                ),
                &crate::lfs::retention::VisibleRange {
                    refs: std::iter::once(grant.task_ref.clone())
                        .chain(grant.try_ref.clone())
                        .collect(),
                    tip: tip.into(),
                    handle: handle.into(),
                    binding_generation: binding.binding_generation,
                },
            )?;
        }
        Ok(tip.to_owned())
    }

    fn check_source_binding(&self, request: &Request) -> Result<crate::repository::Binding> {
        let binding = self.service.repositories.checked_binding(request)?;
        if binding.mode != "central" {
            return Err(Error::new(
                "lfs_scope_denied",
                "Source exchange requires a central binding",
            ));
        }
        Ok(binding)
    }
}

fn read_json<T: serde::de::DeserializeOwned>(
    body: RequestBody<'_>,
    out: &mut Out,
) -> std::result::Result<T, HttpError> {
    const MAX_JSON: u64 = 16 * 1024;
    let mut input = http::body(body.head, body.reader, MAX_JSON, Default::default())?;
    Shared::continue_if_expected(body.head, out)?;
    let mut bytes = Vec::new();
    input
        .read_to_end(&mut bytes)
        .map_err(|_| HttpError::new(400, "Invalid source exchange body"))?;
    serde_json::from_slice(&bytes).map_err(|_| HttpError::new(400, "Invalid source exchange JSON"))
}

fn json_response(
    out: &mut Out,
    status: u16,
    answer: &impl serde::Serialize,
) -> std::result::Result<(), HttpError> {
    let bytes = serde_json::to_vec(answer).map_err(Error::from)?;
    http::respond(out, status, "application/json", &bytes)?;
    Ok(())
}
