use super::*;
use crate::{
    RepositoryService,
    git::{self, credentials::RemoteAuth},
    operations,
    repository::Binding,
};
use aq_git_protocol::{LFS_READ, ObjectId, Request, Response};
use serde::Deserialize;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    time::Instant,
};

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Source {
    Observation {
        observation_id: String,
        #[serde(rename = "ref")]
        name: String,
    },
    Retention {
        retention_handle: String,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fetch {
    commit: ObjectId,
    inventory_sha256: String,
    source: Source,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadObject {
    commit: ObjectId,
    inventory_sha256: String,
    source: Source,
    sha256: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    attempt_id: Option<String>,
}

impl ReadObject {
    pub(crate) fn parse(params: &Value) -> Result<Self> {
        let read: Self = serde_json::from_value(params.clone()).map_err(|_| invalid_params())?;
        validate_sha256(&read.sha256)?;
        if let Some(attempt) = &read.attempt_id {
            operations::id(attempt)?;
            if read.size.is_none() || !matches!(read.source, Source::Retention { .. }) {
                return Err(invalid_params());
            }
        }
        Ok(read)
    }
}

struct Approved<'a> {
    service: &'a RepositoryService,
    binding: Binding,
    pool: PathBuf,
    commit: &'a str,
    inventory: LfsInventory,
    inventory_sha256: &'a str,
    upstream: Option<RemoteAuth>,
}

impl RepositoryService {
    pub(crate) fn validate_lfs_fetch(params: &Value) -> Result<()> {
        let params: Fetch = serde_json::from_value(params.clone()).map_err(|_| invalid_params())?;
        operations::oid(&params.commit)?;
        validate_sha256(&params.inventory_sha256)?;
        match params.source {
            Source::Observation {
                observation_id,
                name,
            } => {
                operations::id(&observation_id)?;
                aq_git_protocol::validate_ref(&name).map_err(|_| invalid_params())?;
            }
            Source::Retention { retention_handle } => {
                operations::id(&retention_handle)?;
            }
        }
        Ok(())
    }

    pub(crate) fn fetch_lfs(&self, request: &Request) -> Result<Value> {
        let params: Fetch =
            serde_json::from_value(request.params.clone()).map_err(|_| invalid_params())?;
        self.with_lfs_source(
            request,
            &params.commit,
            &params.inventory_sha256,
            &params.source,
            |source| {
                source.hydrate()?;
                Ok(source.receipt())
            },
        )
    }

    /// Authorized stream header and the verified, rewound file descriptor.
    /// Consumers must read exactly the byte length in the header.
    pub fn open_lfs_read(&self, request: Request, admitted: Instant) -> (Response, Option<File>) {
        let result = (|| {
            if self.diagnostics_only || request.operation != LFS_READ {
                return Err(Error::new(
                    "unsupported_feature",
                    "LFS read requires the central repository service",
                ));
            }
            let elapsed = admitted.elapsed().as_millis().min(u64::MAX as u128) as u64;
            let remaining = Self::request_budget_ms(&request).saturating_sub(elapsed);
            let _deadline = git::DeadlineScope::new(std::time::Duration::from_millis(remaining));
            check_deadline()?;
            request
                .validate()
                .map_err(|e| Error::new(e.code, e.message))?;
            let params = ReadObject::parse(&request.params)?;
            let repo = request
                .repository_id
                .as_deref()
                .ok_or_else(invalid_params)?;
            let lock = Self::lock(&self.mutation_locks, repo);
            let _coordination = git::lock_with_deadline(&lock)?;
            let _permit = self.repositories.heavy_budget.acquire()?;
            self.with_lfs_source(
                &request,
                &params.commit,
                &params.inventory_sha256,
                &params.source,
                |source| {
                    let &size = source
                        .inventory
                        .objects
                        .get(&params.sha256)
                        .ok_or_else(|| {
                            Error::new(
                                "lfs_scope_denied",
                                "Requested object is outside the authorized inventory",
                            )
                        })?;
                    if params.size.is_some_and(|expected| expected != size) {
                        return Err(Error::new(
                            "lfs_scope_denied",
                            "Object size differs from the authorized inventory",
                        ));
                    }
                    let object = source.open_object(&params.sha256, size)?;
                    let mut header = json!({
                        "repository_id": source.binding.repository_id,
                        "binding_generation": source.binding.binding_generation,
                        "commit": wire_oid(source.commit),
                        "inventory_sha256": source.inventory_sha256,
                        "sha256": params.sha256,
                        "size": size,
                        "encoding": "raw"
                    });
                    if let Some(attempt) = &params.attempt_id {
                        header["attempt_id"] = json!(attempt);
                    }
                    Ok((header, object))
                },
            )
        })();
        match result {
            Ok((header, file)) => (Response::success(&request, header), Some(file)),
            Err(error) => (
                Response::error(&request, error.code, error.message, error.details),
                None,
            ),
        }
    }

    fn with_lfs_source<T>(
        &self,
        request: &Request,
        oid: &ObjectId,
        digest: &str,
        source: &Source,
        work: impl FnOnce(Approved<'_>) -> Result<T>,
    ) -> Result<T> {
        let commit = operations::oid(oid)?;
        validate_sha256(digest)?;
        let repo = request
            .repository_id
            .as_deref()
            .ok_or_else(invalid_params)?;
        let lifecycle = self.repositories.repository_lifecycle(repo);
        let _lease = git::read_with_deadline(&lifecycle)?;
        let binding = self.repositories.checked_binding(request)?;
        if binding.mode != "central" {
            return Err(Error::new(
                "lfs_scope_denied",
                "LFS hydration and reads require a central binding",
            ));
        }
        let pool = self.repositories.pool_path(repo);
        self.authorize_lfs_source(&binding, &pool, commit, source)?;
        let (inventory, tree) = self.repositories.lfs_inventory(&binding, commit)?;
        let result = inventory.to_json(repo, binding.binding_generation, commit, &tree);
        if result.to_string().len() > LFS_INVENTORY_MAX_BYTES {
            return Err(Error::new(
                "limit_exceeded",
                "LFS inventory response exceeds limit",
            ));
        }
        if result["inventory_sha256"] != digest {
            return Err(Error::new(
                "lfs_inventory_mismatch",
                "Expected the exact authorized LFS inventory digest",
            ));
        }
        let upstream = match source {
            Source::Retention { .. } => None,
            Source::Observation { .. } => {
                let remote = binding
                    .remote_url
                    .as_deref()
                    .ok_or_else(lfs_https_required)?;
                if remote.contains('\\') {
                    return Err(lfs_https_required());
                }
                git::credentials::https_scope(remote).map_err(|_| lfs_https_required())?;
                let auth = RemoteAuth::load_lfs(
                    &self.root,
                    self.repositories.credential_profiles.as_deref(),
                    &binding,
                )?;
                Some(auth)
            }
        };
        work(Approved {
            service: self,
            binding,
            pool,
            commit,
            inventory,
            inventory_sha256: digest,
            upstream,
        })
    }

    fn authorize_lfs_source(
        &self,
        binding: &Binding,
        pool: &Path,
        commit: &str,
        source: &Source,
    ) -> Result<()> {
        let denied = || {
            Error::new(
                "lfs_scope_denied",
                "Source does not authorize this exact Git revision",
            )
        };
        let repo = &binding.repository_id;
        match source {
            Source::Observation {
                observation_id,
                name,
            } => {
                operations::id(observation_id)?;
                if !binding.allowed_refs.contains(name) {
                    return Err(denied());
                }
                let observation: Value = self
                    .root
                    .read_json(format!(
                        "repositories/{repo}/observations/{observation_id}.json"
                    ))?
                    .ok_or_else(denied)?;
                let head = observation["refs"][name].as_str().ok_or_else(denied)?;
                if observation["binding_generation"] != binding.binding_generation
                    || !self.ancestor_at(pool, commit, head)?
                {
                    return Err(denied());
                }
            }
            Source::Retention { retention_handle } => {
                operations::id(retention_handle)?;
                let record = self.root.retention(retention_handle)?.ok_or_else(denied)?;
                if record.repository_id != *repo
                    || record.binding_generation != binding.binding_generation
                {
                    return Err(denied());
                }
                let live = self.active_handle(repo, retention_handle)?;
                let exact = live.refs.iter().any(|reference| reference.oid == commit);
                let covered = self
                    .retained_lfs_coverage(repo, retention_handle)?
                    .is_some_and(|coverage| coverage.contains(commit));
                if !exact && !covered {
                    return Err(denied());
                }
            }
        }
        Ok(())
    }
}

impl Approved<'_> {
    fn open_object(&self, oid: &str, size: u64) -> Result<File> {
        super::store::open(
            &self.service.root,
            &super::store::object_dir(&self.binding.repository_id),
            oid,
            size,
        )
    }

    fn receipt(&self) -> Value {
        json!({
            "repository_id": self.binding.repository_id,
            "binding_generation": self.binding.binding_generation,
            "commit": wire_oid(self.commit),
            "inventory_sha256": self.inventory_sha256,
            "verified_objects": self.inventory.objects.len(),
            "verified_bytes": self.inventory.unique_bytes,
        })
    }

    fn hydrate(&self) -> Result<()> {
        let mut missing = BTreeMap::new();
        let mut bytes = 0_u64;
        for (oid, &size) in &self.inventory.objects {
            match self.open_object(oid, size) {
                Ok(_) => {}
                Err(error)
                    if self.upstream.is_some()
                        && matches!(
                            error.code.as_str(),
                            "lfs_object_unavailable" | "lfs_object_corrupt"
                        ) =>
                {
                    missing.insert(oid, size);
                    bytes += size;
                }
                Err(error) => return Err(error),
            }
        }
        let Some(auth) = &self.upstream else {
            return Ok(());
        };
        if missing.is_empty() {
            return Ok(());
        }
        let dir = self.service.root.create_dir(format!(
            "repositories/{}/lfs-transfer",
            self.binding.repository_id
        ))?;
        let sandbox = tempfile::Builder::new().prefix("fetch-").tempdir_in(dir)?;
        let mut selection = Vec::new();
        for entry in &self.inventory.entries {
            if !missing.contains_key(&entry.sha256) {
                continue;
            }
            write_git_tree_entry(&mut selection, entry);
        }
        self.service.repositories.runner.fetch_lfs(
            sandbox.path(),
            &self.pool,
            self.binding
                .remote_url
                .as_deref()
                .ok_or_else(lfs_https_required)?,
            self.commit,
            auth,
            (&selection, bytes),
        )?;
        let incoming = sandbox.path().join("view.git/lfs/objects");
        for (oid, size) in missing {
            let relative = object_path(oid);
            let source = incoming.join(&relative);
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&source)
                .map_err(object_open_error)?;
            verify(file, size, oid)?.sync_all()?;
            let directory = self.service.root.create_dir(
                super::store::object_dir(&self.binding.repository_id)
                    .join(relative.parent().unwrap()),
            )?;
            fs::rename(source, directory.join(oid))?;
            operations::sync_dir(&directory)?;
        }
        Ok(())
    }
}

fn write_git_tree_entry(output: &mut Vec<u8>, entry: &LfsEntry) {
    use std::io::Write;
    write!(
        output,
        "{} blob {} {}\t",
        entry.mode, entry.blob_oid, entry.blob_size
    )
    .unwrap();
    output.extend(&entry.raw_path);
    output.push(0);
}

pub(super) fn object_path(oid: &str) -> PathBuf {
    PathBuf::from(&oid[..2]).join(&oid[2..4]).join(oid)
}

pub(super) fn validate_sha256(value: &str) -> Result<()> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(invalid_params());
    }
    Ok(())
}

pub(super) fn check_deadline() -> Result<()> {
    if git::remaining_deadline().is_some_and(|remaining| remaining.is_zero()) {
        return Err(Error::new(
            "deadline_exceeded",
            "Git LFS verification exceeded the request deadline",
        ));
    }
    Ok(())
}

pub(crate) fn object_open_error(error: std::io::Error) -> Error {
    if error.kind() == std::io::ErrorKind::NotFound {
        Error::new(
            "lfs_object_unavailable",
            "Git LFS object is missing from custody",
        )
    } else if matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
        corrupt()
    } else {
        error.into()
    }
}

pub(super) fn verify(mut file: File, size: u64, expected: &str) -> Result<File> {
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() != size {
        return Err(corrupt());
    }
    let mut digest = Sha256::new();
    let mut remaining = size;
    let mut buffer = [0_u8; 64 * 1024];
    while remaining > 0 {
        check_deadline()?;
        let count = remaining.min(buffer.len() as u64) as usize;
        let n = file.read(&mut buffer[..count])?;
        if n == 0 {
            return Err(corrupt());
        }
        remaining -= n as u64;
        digest.update(&buffer[..n]);
    }
    if file.read(&mut buffer[..1])? != 0 || hex::encode(digest.finalize()) != expected {
        return Err(corrupt());
    }
    file.rewind()?;
    Ok(file)
}

pub(super) fn corrupt() -> Error {
    Error::new(
        "lfs_object_corrupt",
        "Git LFS object size or SHA-256 differs from the authorized pointer",
    )
}

fn invalid_params() -> Error {
    Error::new(
        "invalid_request",
        "Expected exact commit, inventory digest, and one typed LFS source",
    )
}

fn lfs_https_required() -> Error {
    Error::new(
        "unsupported_feature",
        "Upstream Git LFS fetch requires a bound HTTPS remote",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn local_lfs_verification_checks_size_and_digest_then_rewinds() {
        let data = vec![0x5a; 256 * 1024];
        let digest = hex::encode(Sha256::digest(&data));
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&data).unwrap();
        file.rewind().unwrap();
        let mut read = verify(file.try_clone().unwrap(), data.len() as u64, &digest).unwrap();
        let mut bytes = Vec::new();
        read.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, data);
        for (length, expected) in [
            (data.len() as u64 - 1, digest.as_str()),
            (data.len() as u64, &"a".repeat(64)),
        ] {
            file.rewind().unwrap();
            assert_eq!(
                verify(file.try_clone().unwrap(), length, expected)
                    .unwrap_err()
                    .code,
                "lfs_object_corrupt"
            );
        }
    }
}
