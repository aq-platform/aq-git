use super::*;
use crate::{lfs::store, state::OperationStatus};

pub(crate) struct Upload {
    pub(crate) base: ObjectId,
    pub(crate) source: ObjectId,
    pub(crate) sha256: String,
    pub(crate) size: u64,
    pub(crate) task_ref: String,
    pub(crate) try_ref: Option<String>,
}

fn denied() -> Error {
    Error::new(
        "lfs_scope_denied",
        "Upload is outside the staged candidate range",
    )
}

impl super::import::Incoming<'_> {
    pub(super) fn resolve_lfs(&self, git_dir: &Path) -> Result<Coverage> {
        let repo = &self.binding.repository_id;
        let coverage = self.service.lfs_coverage(
            git_dir,
            Some(&self.manifest.base.hex),
            [&self.manifest.source.hex],
            self.binding.allow_lfs(),
        )?;
        if coverage.objects.is_empty() {
            return Ok(coverage);
        }
        coverage.check_byte_limit(self.limits.max_expanded_bytes)?;
        let op = self.operation;
        let root = &self.service.root;
        let journal = root.operation(op)?.ok_or_else(denied)?;
        let mut metadata = journal.metadata;
        let range = serde_json::to_value(&coverage)?;
        if metadata["lfs_range"].is_null() {
            metadata["lfs_range"] = range;
            metadata["base"] = json!(self.manifest.base);
            metadata["source"] = json!(self.manifest.source);
            root.advance_operation(op, journal.generation, "lfs_range_validated", metadata)?;
        } else if metadata["lfs_range"] != range {
            return Err(Error::new(
                "idempotency_conflict",
                "Staged LFS candidate range changed",
            ));
        }

        let stage = store::staging_dir(repo, op);
        let directory = store::object_dir(repo);
        let incoming = PathBuf::from(
            journal.payload["params"]["artifact_handle"]
                .as_str()
                .ok_or_else(denied)?,
        );
        let incoming = Path::new("artifacts/incoming")
            .join(incoming)
            .join("lfs/objects");
        let mut missing = Vec::new();
        let mut promote = Vec::new();
        for (digest, &size) in &coverage.objects {
            match store::open_durable(root, &directory, digest, size) {
                Ok(_) => continue,
                Err(error) if store::unavailable(&error) => {}
                Err(error) => return Err(error),
            }
            match store::open(root, &stage, digest, size) {
                Ok(_) => promote.push((&stage, digest, size)),
                Err(error) if store::unavailable(&error) => {
                    // The trusted local artifact adapter can stage bytes along
                    // with a bundle for offline worker restore.
                    match store::open(root, &incoming, digest, size) {
                        Ok(_) => promote.push((&incoming, digest, size)),
                        Err(error) if store::unavailable(&error) => {
                            missing.push(json!({"sha256":digest,"size":size}));
                        }
                        Err(error) => return Err(error),
                    }
                }
                Err(error) => return Err(error),
            }
        }
        if !missing.is_empty() {
            return Err(Error::new(
                "lfs_object_unavailable",
                "Candidate range needs verified LFS bytes",
            )
            .details(json!({
                "attempt_id":journal.payload["params"]["attempt_id"],
                "repository_id":repo,"binding_generation":self.binding.binding_generation,
                "operation_id":op,"base":self.manifest.base,"source":self.manifest.source,
                "missing":missing
            })));
        }
        for (staged, digest, size) in promote {
            let mut file = store::open(root, staged, digest, size)?;
            store::install(self.service, &directory, digest, size, &mut file)?;
        }
        Ok(coverage)
    }
}

impl RepositoryService {
    /// The caller holds repository mutation coordination and a lifecycle lease.
    pub(crate) fn receive_lfs_object(
        &self,
        binding: &Binding,
        attempt: &str,
        operation: &str,
        upload: Upload,
        input: &mut dyn Read,
    ) -> Result<Value> {
        let repo = &binding.repository_id;
        let journal = self.root.operation(operation)?.ok_or_else(denied)?;
        operations::oid(&upload.base)?;
        operations::oid(&upload.source)?;
        let payload = &journal.payload;
        let scope_matches = payload["operation"] == "artifact.import"
            && payload["repository_id"] == *repo
            && payload["expected_binding_generation"] == binding.binding_generation
            && payload["params"]["attempt_id"] == attempt
            && payload["params"]["task_ref"] == upload.task_ref
            && payload["params"]["try_ref"] == json!(upload.try_ref)
            && journal.metadata["base"] == serde_json::to_value(&upload.base)?
            && journal.metadata["source"] == serde_json::to_value(&upload.source)?;
        if !scope_matches || journal.status == OperationStatus::Failed {
            return Err(denied());
        }
        let coverage: Coverage = serde_json::from_value(journal.metadata["lfs_range"].clone())?;
        if coverage.objects.get(&upload.sha256) != Some(&upload.size) {
            return Err(denied());
        }
        let complete = journal.status == OperationStatus::Complete;
        if complete {
            // A replay proves the uploaded bytes and returns the same response.
            // A completed operation cannot reinstall bytes after final release.
            let handle = journal
                .result
                .as_ref()
                .and_then(|result| result["retention_handle"].as_str())
                .ok_or_else(denied)?;
            self.active_handle(repo, handle)?;
        }
        let directory = store::object_dir(repo);
        match store::open_durable(&self.root, &directory, &upload.sha256, upload.size) {
            Ok(_) => store::verify_upload(input, &upload.sha256, upload.size)?,
            Err(error) if !complete && store::unavailable(&error) => {
                store::install(
                    self,
                    &store::staging_dir(repo, operation),
                    &upload.sha256,
                    upload.size,
                    input,
                )?;
            }
            Err(error) => return Err(error),
        }
        Ok(json!({
            "attempt_id":attempt,"repository_id":repo,"binding_generation":binding.binding_generation,
            "operation_id":operation,"base":upload.base,"source":upload.source,
            "sha256":upload.sha256,"size":upload.size
        }))
    }
}
