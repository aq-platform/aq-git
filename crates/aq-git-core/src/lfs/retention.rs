use super::{BTreeMap, BTreeSet, Digest, Path, Sha256, hydration::check_deadline, store};
use crate::{
    Error, RepositoryService, Result, operations,
    state::{OperationStatus, RetentionState},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;

const MAX_RANGE_OBJECTS: usize = 25_000;
const MAX_RANGE_REVISIONS: usize = 100_000;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Coverage {
    // Record revisions even when they share a tree. A retained read is scoped
    // to one exact revision and still checks that revision's inventory.
    revisions: BTreeSet<String>,
    pub(crate) objects: BTreeMap<String, u64>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct VisibleRange {
    pub(crate) refs: Vec<String>,
    pub(crate) tip: String,
    pub(crate) handle: String,
    pub(crate) binding_generation: u64,
}

impl Coverage {
    pub(crate) fn contains(&self, commit: &str) -> bool {
        self.revisions.contains(commit)
    }

    pub(crate) fn receipt(&self, identity: &Value) -> Result<Value> {
        let digest = hex::encode(Sha256::digest(serde_json::to_vec(&(identity, self))?));
        Ok(
            json!({"coverage_sha256":digest,"revisions":self.revisions.len(),"objects":self.objects.len()}),
        )
    }

    pub(crate) fn require_available(&self, service: &RepositoryService, repo: &str) -> Result<()> {
        let directory = store::object_dir(repo);
        for (digest, &size) in &self.objects {
            store::open_durable(&service.root, &directory, digest, size)?;
        }
        Ok(())
    }

    pub(crate) fn check_byte_limit(&self, limit: u64) -> Result<()> {
        let total = self
            .objects
            .values()
            .try_fold(0_u64, |sum, size| sum.checked_add(*size));
        if total.is_none_or(|size| size > limit) {
            return Err(Error::new(
                "limit_exceeded",
                "LFS range exceeds the artifact byte limit",
            ));
        }
        Ok(())
    }

    fn add_objects(&mut self, objects: BTreeMap<String, u64>) -> Result<()> {
        for (digest, size) in objects {
            if self
                .objects
                .insert(digest, size)
                .is_some_and(|previous| previous != size)
            {
                return Err(Error::new(
                    "lfs_pointer_inconsistent",
                    "Git LFS pointers declare conflicting sizes for one SHA-256 in the source range",
                ));
            }
        }
        if self.objects.len() > MAX_RANGE_OBJECTS {
            return Err(Error::new(
                "limit_exceeded",
                "LFS source range exceeds object count limit",
            ));
        }
        Ok(())
    }
}

impl RepositoryService {
    pub(crate) fn lfs_coverage(
        &self,
        path: &Path,
        base: Option<&str>,
        tips: impl IntoIterator<Item = impl AsRef<str>>,
        allow_lfs: bool,
    ) -> Result<Coverage> {
        let tips: BTreeSet<_> = tips
            .into_iter()
            .map(|tip| tip.as_ref().to_owned())
            .collect();
        let mut commits = tips.clone();
        if let Some(base) = base {
            let mut args = vec![
                "rev-list".into(),
                format!("--max-count={}", MAX_RANGE_REVISIONS + 1),
            ];
            args.extend(tips);
            args.push(format!("^{base}"));
            let bytes = self.git_at(path, args)?;
            let found = std::str::from_utf8(&bytes)
                .map_err(|_| Error::new("git_failed", "Invalid source revision list"))?;
            commits.extend(found.lines().map(str::to_owned));
            commits.insert(base.to_owned());
        }
        self.inspect_commits_coverage(path, commits, allow_lfs)
    }

    /// Inspects every commit reachable from `tip` that is not reachable from any
    /// commit in `exclude` (the entire newly reachable publication range).
    pub(crate) fn lfs_publication_coverage(
        &self,
        path: &Path,
        tip: &str,
        exclude: &[String],
        allow_lfs: bool,
    ) -> Result<Coverage> {
        let mut args = vec![
            "rev-list".into(),
            format!("--max-count={}", MAX_RANGE_REVISIONS + 1),
            tip.into(),
        ];
        for commit in exclude {
            args.push(format!("^{commit}"));
        }
        let bytes = self.git_at(path, args)?;
        let found = std::str::from_utf8(&bytes)
            .map_err(|_| Error::new("git_failed", "Invalid publication revision list"))?;
        let mut commits: BTreeSet<String> = found
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        if exclude.is_empty() {
            commits.insert(tip.to_owned());
        }
        self.inspect_commits_coverage(path, commits, allow_lfs)
    }

    fn inspect_commits_coverage(
        &self,
        path: &Path,
        commits: BTreeSet<String>,
        allow_lfs: bool,
    ) -> Result<Coverage> {
        if commits.len() > MAX_RANGE_REVISIONS {
            return Err(Error::new(
                "limit_exceeded",
                "LFS source range exceeds revision limit",
            ));
        }
        let mut coverage = Coverage::default();
        // Repeated commits with identical trees need only one inventory scan.
        let mut trees = BTreeSet::new();
        for commit in commits {
            check_deadline()?;
            let tree = self.git_at(path, vec!["rev-parse".into(), format!("{commit}^{{tree}}")])?;
            if trees.insert(tree) {
                let inspection = self.inspect_local_tree(path, &commit, allow_lfs, true)?;
                coverage.add_objects(inspection.lfs.objects)?;
            }
            coverage.revisions.insert(commit);
        }
        Ok(coverage)
    }

    pub(crate) fn save_lfs_coverage(
        &self,
        repo: &str,
        handle: &str,
        coverage: &Coverage,
    ) -> Result<()> {
        if !coverage.objects.is_empty() {
            self.root.write_json(
                format!("repositories/{repo}/lfs-retention/{handle}.json"),
                coverage,
            )?;
        }
        Ok(())
    }

    pub(crate) fn record_pending_lfs(&self, operation: &str, coverage: &Coverage) -> Result<()> {
        if coverage.objects.is_empty() {
            return Ok(());
        }
        let intent = self
            .root
            .operation(operation)?
            .ok_or_else(|| Error::new("operation_not_found", "LFS range intent missing"))?;
        let mut metadata = intent.metadata;
        let range = serde_json::to_value(coverage)?;
        if metadata["lfs_range"] == range {
            return Ok(());
        }
        if !metadata["lfs_range"].is_null() {
            return Err(Error::new(
                "idempotency_conflict",
                "Pending LFS range changed",
            ));
        }
        metadata["lfs_range"] = range;
        self.root.advance_operation(
            operation,
            intent.generation,
            "lfs_range_validated",
            metadata,
        )?;
        Ok(())
    }

    pub(crate) fn retained_lfs_coverage(
        &self,
        repo: &str,
        handle: &str,
    ) -> Result<Option<Coverage>> {
        self.root
            .read_json(format!("repositories/{repo}/lfs-retention/{handle}.json"))
    }

    // Called under the same repository mutation lock as pinning, uploads and
    // release. Pending imports protect shared bytes while awaiting their uploads.
    pub(crate) fn collect_lfs(&self, repo: &str) -> Result<Value> {
        let directory = self.root.path().join(store::object_dir(repo));
        let mut live = BTreeSet::new();
        for id in self.record_ids("retention")? {
            let Some(handle) = self.root.retention(&id)? else {
                continue;
            };
            if handle.repository_id != repo || handle.state == RetentionState::Released {
                continue;
            }
            let coverage = match self.retained_lfs_coverage(repo, &id)? {
                Some(coverage) => coverage,
                // Older handles have no coverage sidecar. Preserve their tip
                // objects, including L2 custody populated after the pin.
                None => self.lfs_coverage(
                    &self.repositories.pool_path(repo),
                    None,
                    handle.refs.iter().map(|reference| &reference.oid),
                    self.repositories.binding_unfenced(repo)?.allow_lfs(),
                )?,
            };
            live.extend(coverage.objects.into_keys());
        }
        let visible = format!("repositories/{repo}/lfs-visible");
        for id in self.record_ids(&visible)? {
            let range: VisibleRange = self
                .root
                .read_json(format!("{visible}/{id}.json"))?
                .ok_or_else(|| Error::new("state_corrupt", "Missing visible source range"))?;
            for name in &range.refs {
                if self.pool_ref(repo, name)?.as_deref() == Some(range.tip.as_str()) {
                    let handle = self.root.retention(&range.handle)?.ok_or_else(|| {
                        Error::new(
                            "state_corrupt",
                            "Visible source range lacks its retention record",
                        )
                    })?;
                    if handle.repository_id != repo
                        || handle.binding_generation != range.binding_generation
                    {
                        return Err(Error::new(
                            "state_corrupt",
                            "Visible source range differs from its retained binding",
                        ));
                    }
                    let coverage = self
                        .retained_lfs_coverage(repo, &range.handle)?
                        .ok_or_else(|| {
                            Error::new("state_corrupt", "Visible source range lacks LFS coverage")
                        })?;
                    live.extend(coverage.objects.into_keys());
                    break;
                }
            }
        }
        for id in self.record_ids("operations")? {
            let Some(operation) = self.root.operation(&id)? else {
                continue;
            };
            if operation.payload["repository_id"] != repo {
                continue;
            }
            let range = &operation.metadata["lfs_range"];
            if operation.status == OperationStatus::Pending {
                if let Some(coverage) = self.retained_lfs_coverage(repo, &id)? {
                    live.extend(coverage.objects.into_keys());
                }
                if !range.is_null() {
                    let coverage: Coverage = serde_json::from_value(range.clone())?;
                    live.extend(coverage.objects.into_keys());
                }
            } else if !range.is_null() {
                let staged = self.root.path().join(store::staging_dir(repo, &id));
                if staged.symlink_metadata().is_ok() {
                    operations::checked_directory(&staged)?;
                    fs::remove_dir_all(&staged)?;
                    operations::sync_dir(staged.parent().unwrap())?;
                }
            }
        }
        let removed = sweep(&directory, &live)?;
        Ok(json!({"kind":"lfs","removed_objects":removed}))
    }
}

fn sweep(directory: &Path, live: &BTreeSet<String>) -> Result<u64> {
    if directory
        .symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(0);
    }
    operations::checked_directory(directory)?;
    let mut removed = 0;
    for bucket in fs::read_dir(directory)? {
        let bucket = bucket?;
        if !bucket.file_type()?.is_dir() {
            continue;
        }
        for prefix in fs::read_dir(bucket.path())? {
            let prefix = prefix?;
            if !prefix.file_type()?.is_dir() {
                continue;
            }
            let mut changed = false;
            for entry in fs::read_dir(prefix.path())? {
                check_deadline()?;
                let entry = entry?;
                let name = entry.file_name();
                let Some(digest) = name.to_str() else {
                    continue;
                };
                if super::hydration::validate_sha256(digest).is_ok()
                    && bucket.file_name() == digest[..2]
                    && prefix.file_name() == digest[2..4]
                    && !live.contains(digest)
                    && entry.file_type()?.is_file()
                {
                    fs::remove_file(entry.path())?;
                    removed += 1;
                    changed = true;
                }
            }
            if changed {
                operations::sync_dir(&prefix.path())?;
            }
        }
    }
    Ok(removed)
}
