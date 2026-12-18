//! Read-only Git LFS pointer inspection and per-revision asset discovery.
//!
//! Uses Git's effective attributes at the exact committed tree (`git check-attr --source`)
//! and the official Git LFS strict pointer parser. Never executes clean/smudge filters,
//! hooks, repository-selected commands, global attributes, or `.lfsconfig` endpoint overrides.

use crate::repository::DirectSubmodules;
use crate::{Error, Result, operations::wire_oid};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub(crate) mod hydration;
pub(crate) mod retention;
pub(crate) mod store;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

pub const LFS_POINTER_VERSION: &str = "https://git-lfs.github.com/spec/v1";
pub const LFS_POINTER_MAX_BYTES: usize = 1024;
pub const MAX_ATTRIBUTE_FILES: usize = 32;
pub const MAX_ATTRIBUTE_FILE_BYTES: usize = 65_536;
pub const LFS_INVENTORY_MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_PATH_BYTES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LfsPointer {
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LfsEntry {
    pub raw_path: Vec<u8>,
    pub mode: String,
    pub blob_oid: String,
    blob_size: usize,
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LfsInventory {
    pub entries: Vec<LfsEntry>,
    pub objects: BTreeMap<String, u64>,
    pub unique_bytes: u64,
}

impl LfsInventory {
    pub fn to_json(
        &self,
        repository_id: &str,
        binding_generation: u64,
        commit: &str,
        tree: &str,
    ) -> Value {
        let entries: Vec<Value> = self
            .entries
            .iter()
            .map(|entry| {
                json!({
                    "path": wire_path(&entry.raw_path),
                    "mode": entry.mode,
                    "blob_oid": wire_oid(&entry.blob_oid),
                    "sha256": entry.sha256,
                    "size": entry.size,
                })
            })
            .collect();
        let objects: Vec<Value> = self
            .objects
            .iter()
            .map(|(sha256, size)| json!({"sha256": sha256, "size": size}))
            .collect();
        let mut result = json!({
            "repository_id": repository_id,
            "binding_generation": binding_generation,
            "commit": wire_oid(commit),
            "tree": wire_oid(tree),
            "entries": entries,
            "objects": objects,
            "totals": {
                "entries": self.entries.len(),
                "unique_objects": self.objects.len(),
                "unique_bytes": self.unique_bytes,
            }
        });
        result["inventory_sha256"] = json!(hex::encode(Sha256::digest(result.to_string())));
        result
    }
}

pub(crate) fn wire_path(bytes: &[u8]) -> Value {
    match std::str::from_utf8(bytes) {
        Ok(s) => json!({"encoding": "utf8", "value": s}),
        Err(_) => json!({"encoding": "hex", "value": hex::encode(bytes)}),
    }
}

pub(crate) fn validate_tree_path(path: &[u8]) -> Result<()> {
    let invalid = || {
        Error::new("invalid_path", "Invalid repository tree path").details(json!({
            "path": wire_path(path),
            "reason": "invalid_path_component"
        }))
    };
    if path.is_empty() || path.len() > MAX_PATH_BYTES || path.contains(&0) {
        return Err(invalid());
    }
    if path.split(|b| *b == b'/').any(|part| {
        part.is_empty() || part == b"." || part == b".." || part.eq_ignore_ascii_case(b".git")
    }) {
        return Err(invalid());
    }
    Ok(())
}

fn pointer_error(path: &[u8], blob_oid: &str, reason: &str, message: &str) -> Error {
    Error::new("lfs_pointer_invalid", message).details(json!({
        "path": wire_path(path),
        "blob_oid": wire_oid(blob_oid),
        "reason": reason,
    }))
}

/// Parse a canonical Git LFS v1 pointer without touching working-tree files or smudging.
pub fn parse_pointer(bytes: &[u8], path: &[u8], blob_oid: &str) -> Result<LfsPointer> {
    if bytes.len() > LFS_POINTER_MAX_BYTES {
        return Err(pointer_error(
            path,
            blob_oid,
            "exceeds_pointer_size",
            "LFS-tracked blob exceeds canonical pointer size limit",
        ));
    }
    if bytes.is_empty() {
        return Err(pointer_error(
            path,
            blob_oid,
            "empty_pointer",
            "LFS-tracked file is empty instead of a canonical pointer",
        ));
    }
    if bytes.contains(&b'\r') {
        return Err(pointer_error(
            path,
            blob_oid,
            "noncanonical_line_ending",
            "LFS pointer uses noncanonical CR/CRLF line endings",
        ));
    }
    if !bytes.ends_with(b"\n") {
        return Err(pointer_error(
            path,
            blob_oid,
            "missing_trailing_newline",
            "LFS pointer must end with a single LF newline",
        ));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| {
        pointer_error(
            path,
            blob_oid,
            "non_utf8_pointer",
            "LFS-tracked blob is not valid UTF-8 pointer text",
        )
    })?;
    let body = &text[..text.len() - 1];
    let mut lines = body.split('\n');
    let Some(version_line) = lines.next() else {
        return Err(pointer_error(
            path,
            blob_oid,
            "malformed_pointer",
            "Malformed LFS pointer: missing version header",
        ));
    };
    if version_line != format!("version {LFS_POINTER_VERSION}") {
        return Err(pointer_error(
            path,
            blob_oid,
            "invalid_version",
            "Malformed or unsupported LFS pointer version header",
        ));
    }

    let mut sha256: Option<String> = None;
    let mut size: Option<u64> = None;
    let mut prev_key: Option<&str> = None;
    for line in lines {
        let Some((key, value)) = line.split_once(' ') else {
            return Err(pointer_error(
                path,
                blob_oid,
                "malformed_pointer",
                "Malformed LFS pointer line",
            ));
        };
        if key.is_empty() || value.is_empty() || value.contains(' ') {
            return Err(pointer_error(
                path,
                blob_oid,
                "noncanonical_whitespace",
                "LFS pointer contains noncanonical whitespace",
            ));
        }
        if prev_key.is_some_and(|prev| key <= prev) {
            return Err(pointer_error(
                path,
                blob_oid,
                "noncanonical_key_order",
                "LFS pointer keys are out of canonical order or duplicated",
            ));
        }
        prev_key = Some(key);
        match key {
            "oid" => {
                let hex = value.strip_prefix("sha256:").ok_or_else(|| {
                    pointer_error(
                        path,
                        blob_oid,
                        "invalid_oid",
                        "LFS pointer oid must use sha256:<hex>",
                    )
                })?;
                if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                    return Err(pointer_error(
                        path,
                        blob_oid,
                        "invalid_oid",
                        "LFS pointer oid must be 64 lowercase hexadecimal digits",
                    ));
                }
                sha256 = Some(hex.to_owned());
            }
            "size" => {
                if value.len() > 1 && value.starts_with('0') {
                    return Err(pointer_error(
                        path,
                        blob_oid,
                        "noncanonical_size",
                        "LFS pointer size cannot have leading zeros",
                    ));
                }
                let parsed: u64 = value
                    .parse::<i64>()
                    .ok()
                    .and_then(|v| u64::try_from(v).ok())
                    .ok_or_else(|| {
                        pointer_error(
                            path,
                            blob_oid,
                            "invalid_size",
                            "LFS pointer size must be a nonnegative 64-bit integer",
                        )
                    })?;
                size = Some(parsed);
            }
            _ => {
                return Err(pointer_error(
                    path,
                    blob_oid,
                    "unsupported_pointer_key",
                    &format!("Unsupported LFS pointer key '{key}'"),
                ));
            }
        }
    }

    let (Some(sha256), Some(size)) = (sha256, size) else {
        return Err(pointer_error(
            path,
            blob_oid,
            "incomplete_pointer",
            "LFS pointer must declare both oid and size",
        ));
    };
    // The official client encodes a zero-length object as empty content, so a
    // textual size-zero pointer is never canonical.
    if size == 0 {
        return Err(pointer_error(
            path,
            blob_oid,
            "noncanonical_empty_object",
            "Zero-length LFS objects must use empty content instead of a textual pointer",
        ));
    }
    let canonical = format!("version {LFS_POINTER_VERSION}\noid sha256:{sha256}\nsize {size}\n");
    if bytes != canonical.as_bytes() {
        return Err(pointer_error(
            path,
            blob_oid,
            "noncanonical_pointer",
            "LFS pointer is not in canonical byte form",
        ));
    }
    Ok(LfsPointer { sha256, size })
}

struct RegularEntry {
    mode: String,
    blob_oid: String,
    path: Vec<u8>,
}

pub(crate) struct TreeInspection {
    pub(crate) lfs: LfsInventory,
    pub(crate) submodules: DirectSubmodules,
}

fn is_dotfile(path: &[u8], name: &[u8]) -> bool {
    path == name
        || (path.len() > name.len()
            && path.ends_with(name)
            && path[path.len() - name.len() - 1] == b'/')
}

pub(crate) fn inspect_tree(
    repo_dir: &Path,
    commit: &str,
    allow_lfs: bool,
    allow_gitlinks: bool,
    runner: &crate::git::GitRunner,
    git_run: &mut impl FnMut(&[String], &[u8]) -> Result<Vec<u8>>,
    read_blob: &mut impl FnMut(&str, usize) -> Result<Vec<u8>>,
) -> Result<TreeInspection> {
    let entries_raw = git_run(&["ls-tree".into(), "-rz".into(), commit.into()], &[])?;
    let mut seen_paths: BTreeSet<Vec<u8>> = BTreeSet::new();
    let mut attribute_files = 0usize;
    let mut has_lfs_filter = false;
    let mut has_submodules = false;
    let mut regular_entries = Vec::new();

    for entry in entries_raw.split(|x| *x == 0).filter(|x| !x.is_empty()) {
        let Some(tab) = entry.iter().position(|x| *x == b'\t') else {
            return Err(Error::new("git_failed", "malformed tree output"));
        };
        let header = std::str::from_utf8(&entry[..tab])
            .map_err(|_| Error::new("git_failed", "malformed tree entry"))?;
        let fields: Vec<_> = header.split_ascii_whitespace().collect();
        let [mode, kind, oid] = fields.as_slice() else {
            return Err(Error::new("git_failed", "malformed tree entry"));
        };
        if *mode == "160000" && !allow_gitlinks {
            return Err(Error::new(
                "unsupported_feature",
                "submodules are not supported",
            ));
        }
        let entry_path = &entry[tab + 1..];
        has_submodules |= *mode == "160000"
            || entry_path == b".gitmodules"
            || entry_path.starts_with(b".gitmodules/");
        validate_tree_path(entry_path)?;
        if !seen_paths.insert(entry_path.to_vec()) {
            return Err(Error::new("invalid_path", "Duplicate path in tree")
                .details(json!({"path": wire_path(entry_path)})));
        }

        if is_dotfile(entry_path, b".lfsconfig") {
            return Err(Error::new(
                "unsupported_feature",
                "Repository LFS endpoint override (.lfsconfig) is unsupported",
            )
            .details(json!({"reason": "endpoint_override", "path": wire_path(entry_path)})));
        }

        if is_dotfile(entry_path, b".gitattributes") {
            attribute_files += 1;
            if attribute_files > MAX_ATTRIBUTE_FILES
                || !matches!(*mode, "100644" | "100755")
                || *kind != "blob"
            {
                return Err(Error::new(
                    "unsupported_feature",
                    "unsupported attributes metadata",
                ));
            }
            let body = match read_blob(oid, MAX_ATTRIBUTE_FILE_BYTES) {
                Ok(body) => body,
                Err(error) if error.code == "limit_exceeded" => {
                    return Err(Error::new(
                        "unsupported_feature",
                        "attributes metadata too large",
                    ));
                }
                Err(error) => return Err(error),
            };
            let scan =
                crate::metadata_attributes::validate_attributes(&body, allow_lfs, entry_path)?;
            has_lfs_filter |= scan.has_lfs_filter;
        }

        if matches!(*mode, "100644" | "100755") && *kind == "blob" {
            regular_entries.push(RegularEntry {
                mode: (*mode).to_owned(),
                blob_oid: (*oid).to_owned(),
                path: entry_path.to_vec(),
            });
        }
    }

    let submodules = if allow_gitlinks && has_submodules {
        crate::repository::direct_submodules(&mut |args| git_run(&args, &[]), commit)?
    } else {
        DirectSubmodules::default()
    };

    if !has_lfs_filter || regular_entries.is_empty() {
        return Ok(TreeInspection {
            submodules,
            lfs: LfsInventory {
                entries: Vec::new(),
                objects: BTreeMap::new(),
                unique_bytes: 0,
            },
        });
    }

    if repo_dir.join("info/attributes").exists() || repo_dir.join(".git/info/attributes").exists() {
        return Err(Error::new(
            "unsupported_feature",
            "repository-local info/attributes overrides are unsupported",
        ));
    }

    let mut stdin = Vec::new();
    for entry in &regular_entries {
        stdin.extend_from_slice(&entry.path);
        stdin.push(0);
    }
    let attr_out = git_run(
        &[
            "check-attr".into(),
            format!("--source={commit}"),
            "--stdin".into(),
            "-z".into(),
            "-a".into(),
        ],
        &stdin,
    )?;

    let lfs_paths = parse_check_attr(&attr_out)?;

    let mut entries = Vec::new();
    let mut objects = BTreeMap::new();
    let mut unique_bytes = 0u64;

    for entry in regular_entries {
        if !lfs_paths.contains(&entry.path) {
            continue;
        }
        let blob = match read_blob(&entry.blob_oid, LFS_POINTER_MAX_BYTES) {
            Ok(bytes) => bytes,
            Err(error) if error.code == "limit_exceeded" => {
                return Err(pointer_error(
                    &entry.path,
                    &entry.blob_oid,
                    "exceeds_pointer_size",
                    "LFS-tracked blob exceeds canonical pointer size limit",
                ));
            }
            Err(error) => return Err(error),
        };
        let ptr = parse_pointer(&blob, &entry.path, &entry.blob_oid)?;
        if !runner.check_lfs_pointer(&blob)? {
            return Err(pointer_error(
                &entry.path,
                &entry.blob_oid,
                "noncanonical_pointer",
                "Official Git LFS parser rejected the tracked pointer; re-track the source asset",
            ));
        }
        if let Some(&existing_size) = objects.get(&ptr.sha256) {
            if existing_size != ptr.size {
                return Err(Error::new(
                    "lfs_pointer_inconsistent",
                    "LFS pointers for the same SHA-256 declare conflicting byte lengths",
                )
                .details(json!({
                    "sha256": ptr.sha256,
                    "expected_size": existing_size,
                    "found_size": ptr.size,
                    "path": wire_path(&entry.path),
                })));
            }
        } else {
            objects.insert(ptr.sha256.clone(), ptr.size);
            unique_bytes = unique_bytes
                .checked_add(ptr.size)
                .ok_or_else(|| Error::new("limit_exceeded", "LFS unique byte total overflow"))?;
        }
        entries.push(LfsEntry {
            raw_path: entry.path,
            mode: entry.mode,
            blob_oid: entry.blob_oid,
            blob_size: blob.len(),
            sha256: ptr.sha256,
            size: ptr.size,
        });
    }

    entries.sort_by(|a, b| a.raw_path.cmp(&b.raw_path));

    Ok(TreeInspection {
        submodules,
        lfs: LfsInventory {
            entries,
            objects,
            unique_bytes,
        },
    })
}

fn parse_check_attr(output: &[u8]) -> Result<BTreeSet<Vec<u8>>> {
    let mut lfs_paths = BTreeSet::new();
    let mut parts = output.split(|b| *b == 0).peekable();
    while let Some(path) = parts.next() {
        if path.is_empty() && parts.peek().is_none() {
            break;
        }
        let Some(attr) = parts.next() else {
            return Err(Error::new("git_failed", "malformed check-attr output"));
        };
        let Some(value) = parts.next() else {
            return Err(Error::new("git_failed", "malformed check-attr output"));
        };
        match attr {
            b"filter" => match value {
                b"lfs" => {
                    lfs_paths.insert(path.to_vec());
                }
                b"unset" | b"" | b"unspecified" => {
                    lfs_paths.remove(path);
                }
                _ => {
                    let val = String::from_utf8_lossy(value);
                    return Err(Error::new(
                        "unsupported_feature",
                        format!("unsupported effective filter '{val}'"),
                    )
                    .details(json!({
                        "reason": "unsupported_filter",
                        "attribute": "filter",
                        "value": val,
                        "path": wire_path(path),
                    })));
                }
            },
            b"diff" | b"merge" => {
                if !matches!(value, b"lfs" | b"unset" | b"" | b"unspecified") {
                    let attr_name = String::from_utf8_lossy(attr);
                    return Err(Error::new(
                        "unsupported_feature",
                        format!("unsupported effective attribute '{attr_name}'"),
                    )
                    .details(json!({
                        "reason": "unsupported_attribute",
                        "attribute": attr_name,
                        "path": wire_path(path),
                    })));
                }
            }
            b"text" => {
                if !matches!(value, b"unset" | b"set" | b"" | b"unspecified") {
                    return Err(Error::new(
                        "unsupported_feature",
                        "unsupported effective text attribute",
                    )
                    .details(json!({
                        "reason": "unsupported_attribute",
                        "attribute": "text",
                        "path": wire_path(path),
                    })));
                }
            }
            b"whitespace" => {}
            _ => {
                let attr_name = String::from_utf8_lossy(attr);
                return Err(Error::new(
                    "unsupported_feature",
                    format!("unsupported effective attribute '{attr_name}'"),
                )
                .details(json!({
                    "reason": "unsupported_attribute",
                    "attribute": attr_name,
                    "path": wire_path(path),
                })));
            }
        }
    }
    Ok(lfs_paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_tree_paths_have_a_distinct_actionable_error() {
        for path in [
            b"".as_slice(),
            b"/root",
            b"../asset",
            b"a/../asset",
            b".git/config",
            b"a/.GIT/config",
            b"a//asset",
            b"a/.",
            b"a\0b",
        ] {
            let error = validate_tree_path(path).unwrap_err();
            assert_eq!(error.code, "invalid_path");
            assert_eq!(error.details["reason"], "invalid_path_component");
        }
        assert!(validate_tree_path(b"design/brand logo.bin").is_ok());
        assert!(validate_tree_path(b"design/asset-\xff.bin").is_ok());
    }

    #[test]
    fn canonical_pointer_parses_and_noncanonical_fails() {
        let oid = "a".repeat(64);
        let oid_ref = oid.as_str();
        let valid =
            format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 1048576\n");
        let parsed =
            parse_pointer(valid.as_bytes(), b"design/brand logo.bin", &"b".repeat(40)).unwrap();
        assert_eq!(parsed.sha256, oid);
        assert_eq!(parsed.size, 1_048_576);

        let zero =
            format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 0\n");
        assert_eq!(
            parse_pointer(zero.as_bytes(), b"empty.bin", &"b".repeat(40))
                .unwrap_err()
                .code,
            "lfs_pointer_invalid"
        );

        let upper = "A".repeat(64);
        let cases = [
            "".to_owned(),
            "not a pointer\n".to_owned(),
            format!("version https://git-lfs.github.com/spec/v2\noid sha256:{oid_ref}\nsize 10\n"),
            format!("version https://git-lfs.github.com/spec/v1\nsize 10\noid sha256:{oid_ref}\n"),
            format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid_ref}\nsize 10"),
            format!(
                "version https://git-lfs.github.com/spec/v1\r\noid sha256:{oid_ref}\r\nsize 10\r\n"
            ),
            format!("version https://git-lfs.github.com/spec/v1\noid sha256:{upper}\nsize 10\n"),
            format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid_ref}\nsize 010\n"),
            format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid_ref}\nsize -1\n"),
            format!(
                "version https://git-lfs.github.com/spec/v1\next-0-foo bar\noid sha256:{oid_ref}\nsize 10\n"
            ),
            format!("version https://git-lfs.github.com/spec/v1\noid  sha256:{oid_ref}\nsize 10\n"),
        ];
        for bad in cases {
            assert_eq!(
                parse_pointer(bad.as_bytes(), b"bad.bin", &"b".repeat(40))
                    .unwrap_err()
                    .code,
                "lfs_pointer_invalid",
                "{bad:?}"
            );
        }
    }
}
