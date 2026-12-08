use super::*;
use aq_git_protocol::DIFF_PATCH_PATHS;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, ffi::OsString, os::unix::ffi::OsStringExt, path::Path};

/// Base64 expansion of this ceiling fits inside the 8 MiB response frame.
pub const DIFF_PATCH_MAX_BYTES: usize = 4 * 1024 * 1024;
pub const DIFF_PATCH_MAX_PATHS: usize = 2048;
/// Bound the total size of the path arguments, including their NUL terminators.
pub const DIFF_PATCH_PATH_BYTES: usize = 64 * 1024;
const MAX_PATH_BYTES: usize = 4096;

impl RepositoryManager {
    pub(super) fn diff_patch(&self, r: &Request, b: &Binding) -> Result<Value> {
        let pool = self.pool_path(&b.repository_id);
        if !pool.is_dir() {
            return Err(Error::new(
                "object_unavailable",
                "Repository pool is absent; import retained objects",
            ));
        }
        let base = oid(&r.params, "base")?;
        let target = oid(&r.params, "target")?;
        let max_bytes = r.params["max_bytes"]
            .as_u64()
            .unwrap_or(DIFF_PATCH_MAX_BYTES as u64);
        if max_bytes == 0 || max_bytes > DIFF_PATCH_MAX_BYTES as u64 {
            return Err(Error::new(
                "limit_exceeded",
                format!("Patch max_bytes must be 1..{DIFF_PATCH_MAX_BYTES}"),
            )
            .details(json!({"max_bytes":DIFF_PATCH_MAX_BYTES})));
        }
        let selection = (r.operation == DIFF_PATCH_PATHS)
            .then(|| Selection::parse(&r.params))
            .transpose()?;
        self.require_commit(b, &base)?;
        self.require_commit(b, &target)?;
        let args = [
            "diff",
            "--binary",
            "--full-index",
            "--no-ext-diff",
            "--no-textconv",
            &base,
            &target,
            "--",
        ];
        let out = match &selection {
            // Git treats the absence of path arguments as an unfiltered diff.
            Some(selection) if selection.paths.is_empty() => None,
            Some(selection) => {
                let paths = selection.verify(&self.runner, &pool, [&base, &target])?;
                let args = literal_args(args, &paths);
                Some(self.runner.run_bounded(&pool, &args, max_bytes as usize))
            }
            None => Some(self.runner.run(&pool, &args.map(str::to_owned))),
        };
        let patch = match out {
            None => Vec::new(),
            Some(Ok(out)) if out.status.success() && out.stdout.len() <= max_bytes as usize => {
                out.stdout
            }
            Some(Ok(out)) if !out.status.success() => return Err(git_failed(&out)),
            Some(Err(e)) if e.code != "output_limit" => return Err(e),
            _ => {
                return Err(Error::new(
                    "limit_exceeded",
                    "Patch exceeds the byte limit; no partial patch is returned",
                )
                .details(json!({"max_bytes":max_bytes})));
            }
        };
        let mut answer = json!({
            "format":"git_diff_binary_full_index_v1",
            "base":typed(&base),
            "target":typed(&target),
            "size":patch.len(),
            "sha256":hex::encode(Sha256::digest(&patch)),
            "patch":{"encoding":"base64","value":base64(&patch)},
        });
        if let Some(selection) = selection {
            answer["repository_id"] = json!(b.repository_id);
            answer["binding_generation"] = json!(b.binding_generation);
            answer["selection_sha256"] = json!(selection.sha256);
        }
        Ok(answer)
    }
}

struct Selection {
    paths: BTreeSet<Vec<u8>>,
    sha256: String,
}

impl Selection {
    fn parse(params: &Value) -> Result<Self> {
        let values = params["paths"]
            .as_array()
            .ok_or_else(|| Error::new("invalid_request", "paths array required"))?;
        let too_large = || {
            Error::new("limit_exceeded", "Patch path selection exceeds its limit").details(
                json!({"max_paths":DIFF_PATCH_MAX_PATHS,"max_path_bytes":DIFF_PATCH_PATH_BYTES}),
            )
        };
        if values.len() > DIFF_PATCH_MAX_PATHS {
            return Err(too_large());
        }
        let mut paths = BTreeSet::new();
        let mut path_bytes = 0;
        for value in values {
            let path = decode_path(value)?;
            path_bytes += path.len() + 1;
            if path_bytes > DIFF_PATCH_PATH_BYTES {
                return Err(too_large());
            }
            if !paths.insert(path) {
                return Err(Error::new("invalid_request", "Duplicate selected path"));
            }
        }
        let mut hasher = Sha256::new();
        for path in &paths {
            for (slash, _) in path.iter().enumerate().filter(|(_, byte)| **byte == b'/') {
                if paths.contains(&path[..slash]) {
                    return Err(Error::new("invalid_request", "Selected paths overlap"));
                }
            }
            hasher.update(path);
            hasher.update([0]);
        }
        let sha256 = hex::encode(hasher.finalize());
        if params["selection_sha256"].as_str() != Some(sha256.as_str()) {
            return Err(Error::new(
                "invalid_request",
                "selection_sha256 must match the complete path set",
            ));
        }
        Ok(Self { paths, sha256 })
    }

    fn verify(&self, runner: &GitRunner, pool: &Path, commits: [&str; 2]) -> Result<Vec<OsString>> {
        let path_args: Vec<_> = self.paths.iter().cloned().map(OsString::from_vec).collect();
        let mut found = BTreeSet::new();
        // Nonrecursive ls-tree emits at most one record per nonoverlapping selected path.
        let listing_limit = DIFF_PATCH_PATH_BYTES + self.paths.len() * 64;
        for commit in commits {
            let args = literal_args(["ls-tree", "-z", "--full-tree", commit, "--"], &path_args);
            let out = runner.run_bounded(pool, &args, listing_limit)?;
            if !out.status.success() {
                return Err(git_failed(&out));
            }
            let mut side = BTreeSet::new();
            for entry in out.stdout.split_inclusive(|byte| *byte == 0) {
                let (mode, name) = tree_entry(entry)?;
                let selected = self.paths.get(name).ok_or_else(invalid_listing)?;
                if mode == b"040000" {
                    return Err(Error::new(
                        "invalid_request",
                        "Selected path is a directory",
                    ));
                }
                if !side.insert(selected) {
                    return Err(invalid_listing());
                }
            }
            found.extend(side);
        }
        if found.len() != self.paths.len() {
            return Err(Error::new(
                "invalid_request",
                "Selected path is absent from both commits",
            ));
        }
        Ok(path_args)
    }
}

fn decode_path(value: &Value) -> Result<Vec<u8>> {
    let invalid = || {
        Error::new(
            "invalid_request",
            "Expected a literal repository-relative file path",
        )
    };
    let bytes = if let Some(text) = value.as_str().filter(|text| text.len() <= MAX_PATH_BYTES) {
        text.as_bytes().to_vec()
    } else {
        let object = value
            .as_object()
            .filter(|object| object.len() == 2)
            .ok_or_else(invalid)?;
        let encoded = object
            .get("value")
            .and_then(Value::as_str)
            .filter(|s| s.len() <= 2 * MAX_PATH_BYTES);
        match (object.get("encoding").and_then(Value::as_str), encoded) {
            (Some("hex"), Some(encoded)) => hex::decode(encoded).map_err(|_| invalid())?,
            _ => return Err(invalid()),
        }
    };
    if bytes.contains(&0)
        || bytes
            .split(|byte| *byte == b'/')
            .any(|part| matches!(part, b"" | b"." | b".."))
    {
        return Err(invalid());
    }
    Ok(bytes)
}

fn literal_args<const N: usize>(args: [&str; N], paths: &[OsString]) -> Vec<OsString> {
    std::iter::once(OsString::from("--literal-pathspecs"))
        .chain(args.map(OsString::from))
        .chain(paths.iter().cloned())
        .collect()
}

fn invalid_listing() -> Error {
    Error::new("git_failed", "Invalid selected tree entry")
}

fn tree_entry(entry: &[u8]) -> Result<(&[u8], &[u8])> {
    let tab = entry
        .iter()
        .position(|byte| *byte == b'\t')
        .ok_or_else(invalid_listing)?;
    let mode = entry[..tab]
        .split(|byte| *byte == b' ')
        .next()
        .ok_or_else(invalid_listing)?;
    let name = entry[tab + 1..]
        .strip_suffix(&[0])
        .ok_or_else(invalid_listing)?;
    if !matches!(
        mode,
        b"040000" | b"100644" | b"100755" | b"120000" | b"160000"
    ) {
        return Err(invalid_listing());
    }
    Ok((mode, name))
}

fn git_failed(out: &crate::git::GitOutput) -> Error {
    Error::new("git_failed", "Git command failed").details(json!({"exit_code":out.status.code()}))
}
