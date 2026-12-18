use super::*;

impl RepositoryManager {
    pub(super) fn compute(&self, r: &Request, b: &Binding) -> Result<Value> {
        let p = &r.params;
        let id = &b.repository_id;
        if !self.pool_path(id).is_dir() {
            return Err(Error::new(
                "object_unavailable",
                "Repository pool is absent; import retained objects",
            ));
        }
        match r.operation.as_str() {
            "contains" => self.query_contains(b, p),
            "inspect" => self.query_inspect(b, p),
            "tree" => self.query_tree(b, p),
            "diff" => self.query_diff(b, p),
            "blob" => self.query_blob(b, p),
            aq_git_protocol::LFS_INVENTORY => self.query_lfs_inventory(b, p),
            "submodules" => self.query_submodules(b, p),
            _ => Err(Error::new("unsupported_feature", "Unknown query")),
        }
    }
    fn query_submodules(&self, b: &Binding, p: &Value) -> Result<Value> {
        let commit = oid(p, "commit")?;
        self.require_commit(b, &commit)?;
        let submodules = super::super::registration::direct_submodules(
            &mut |args| self.git(&b.repository_id, args),
            &commit,
        )?;
        Ok(
            json!({"repository_id":b.repository_id,"binding_generation":b.binding_generation,
            "repository_identity":b.identity,"commit":typed(&commit),
            "gitmodules_blob":submodules.gitmodules_blob,"entries":submodules.entries}),
        )
    }
    fn query_contains(&self, b: &Binding, p: &Value) -> Result<Value> {
        let id = &b.repository_id;
        let ancestor = oid(p, "ancestor")?;
        let descendant = oid(p, "descendant")?;
        self.require_commit(b, &ancestor)?;
        self.require_commit(b, &descendant)?;
        let o = self.runner.run(
            &self.pool_path(id),
            &[
                "merge-base".into(),
                "--is-ancestor".into(),
                ancestor,
                descendant,
            ],
        )?;
        match o.status.code() {
            Some(0) => Ok(json!({"contains":true,"semantics":"strict_commit_ancestry_v1"})),
            Some(1) => Ok(json!({"contains":false,"semantics":"strict_commit_ancestry_v1"})),
            _ => Err(Error::new("git_failed", "Ancestry computation failed")),
        }
    }
    fn query_inspect(&self, b: &Binding, p: &Value) -> Result<Value> {
        let id = &b.repository_id;
        let object = oid(p, "oid")?;
        let (kind, bytes) =
            self.readers
                .object(&self.runner, &self.pool_path(id), &object, 65536)?;
        if kind != "commit" {
            return Err(Error::new("invalid_request", "Expected commit object"));
        }
        if bytes.len() > 65536 {
            return Err(Error::new(
                "limit_exceeded",
                "Commit metadata exceeds 64 KiB",
            ));
        }
        let split = bytes
            .windows(2)
            .position(|w| w == b"\n\n")
            .unwrap_or(bytes.len());
        let headers = &bytes[..split];
        let mut tree = None;
        let mut parents = vec![];
        let mut author = None;
        let mut committer = None;
        for line in headers.split(|x| *x == b'\n') {
            if line.starts_with(b"tree ") {
                tree = Some(typed(std::str::from_utf8(&line[5..]).unwrap_or("")))
            } else if line.starts_with(b"parent ") {
                parents.push(typed(std::str::from_utf8(&line[7..]).unwrap_or("")))
            } else if line.starts_with(b"author ") {
                author = Some(path(&line[7..]))
            } else if line.starts_with(b"committer ") {
                committer = Some(path(&line[10..]))
            }
        }
        Ok(
            json!({"oid":typed(&object),"tree":tree,"parents":parents,"author":author,"committer":committer,"message":path(bytes.get(split+2..).unwrap_or_default())}),
        )
    }
    fn query_tree(&self, b: &Binding, p: &Value) -> Result<Value> {
        let id = &b.repository_id;
        let object = oid(p, "oid")?;
        if p.get("entry").is_some() {
            return self.query_tree_entry(b, p, &object);
        }
        let limit = p["limit"].as_u64().unwrap_or(100);
        if limit == 0 || limit > 1000 {
            return Err(Error::new("limit_exceeded", "Tree limit must be 1..1000"));
        }
        let mut args = vec!["ls-tree".into(), "-z".into()];
        if p["recursive"].as_bool().unwrap_or(false) {
            args.push("-r".into())
        }
        args.push(object);
        let out = self.runner.run(&self.pool_path(id), &args)?;
        if !out.status.success() {
            return Err(Error::new(
                "object_unavailable",
                "Tree object is unavailable",
            ));
        }
        let mut entries = vec![];
        let mut truncated = false;
        for entry in out.stdout.split(|x| *x == 0).filter(|e| !e.is_empty()) {
            if entries.len() >= limit as usize {
                truncated = true;
                break;
            }
            entries.push(parse_tree_entry(entry)?);
        }
        Ok(json!({"entries":entries,"truncated":truncated}))
    }
    /// Read metadata only: never interpret the component as a pathspec or follow its OID.
    fn query_tree_entry(&self, b: &Binding, p: &Value, object: &str) -> Result<Value> {
        if p["limit"] != json!(1) || p.get("recursive").is_some() {
            return Err(Error::new(
                "invalid_request",
                "entry requires limit:1 and no recursive option",
            ));
        }
        let name = literal_tree_name(&p["entry"])?;
        let pool = self.pool_path(&b.repository_id);
        let (kind, mut bytes) =
            self.readers
                .object(&self.runner, &pool, object, BLOB_TREE_MAX_BYTES)?;
        if kind == "commit" {
            let end = bytes
                .iter()
                .position(|b| *b == b'\n')
                .ok_or_else(|| Error::new("git_failed", "Incomplete commit tree header"))?;
            let tree = &bytes[..end];
            let tree = tree
                .strip_prefix(b"tree ")
                .and_then(|v| std::str::from_utf8(v).ok())
                .ok_or_else(|| Error::new("git_failed", "Malformed commit tree header"))?;
            let tree = oid(&json!({"oid":typed(tree)}), "oid")
                .map_err(|_| Error::new("git_failed", "Malformed commit tree OID"))?;
            let (kind, content) =
                self.readers
                    .object(&self.runner, &pool, &tree, BLOB_TREE_MAX_BYTES)?;
            if kind != "tree" {
                return Err(Error::new("git_failed", "Expected tree object"));
            }
            bytes = content;
        } else if kind != "tree" {
            return Err(Error::new(
                "invalid_request",
                "Expected commit or tree object",
            ));
        }
        let entries = exact_tree_entry(&bytes, &name)?
            .into_iter()
            .collect::<Vec<_>>();
        Ok(json!({"entries":entries,"truncated":false}))
    }
    /// One regular file at an exact commit, resolved by walking trees through the persistent
    /// object readers (no pathspec interpretation). Never partial: an oversized file is refused
    /// with its size and no content.
    fn query_blob(&self, b: &Binding, p: &Value) -> Result<Value> {
        let pool = self.pool_path(&b.repository_id);
        let commit = oid(p, "commit")?;
        let max_bytes = p
            .get("max_bytes")
            .ok_or_else(|| Error::new("invalid_request", "max_bytes required"))?
            .as_u64()
            .ok_or_else(|| Error::new("invalid_request", "Invalid query option type"))?;
        if max_bytes == 0 || max_bytes > BLOB_MAX_BYTES as u64 {
            return Err(Error::new(
                "limit_exceeded",
                format!("Blob max_bytes must be 1..{BLOB_MAX_BYTES}"),
            )
            .details(json!({"max_bytes":BLOB_MAX_BYTES})));
        }
        let requested = p["path"]
            .as_str()
            .ok_or_else(|| Error::new("invalid_request", "path required"))?;
        let components = blob_path(requested)?;
        let (kind, bytes) = self.readers.object(&self.runner, &pool, &commit, 65536)?;
        if kind != "commit" {
            return Err(Error::new("invalid_request", "Expected commit object"));
        }
        let mut mode = "40000".to_owned();
        let mut current = bytes
            .strip_prefix(b"tree ")
            .and_then(|rest| rest.get(..40))
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .ok_or_else(|| Error::new("git_failed", "Malformed commit object"))?
            .to_owned();
        for name in components {
            if mode != "40000" {
                return Err(blob_not_found(requested));
            }
            let (kind, tree) =
                self.readers
                    .object(&self.runner, &pool, &current, BLOB_TREE_MAX_BYTES)?;
            if kind != "tree" {
                return Err(Error::new("git_failed", "Expected tree object"));
            }
            (mode, current) = find_tree_entry(&tree, name.as_bytes())?
                .ok_or_else(|| blob_not_found(requested))?;
        }
        if !matches!(mode.as_str(), "100644" | "100755") {
            return Err(
                Error::new("not_a_file", "Path is not a regular file at that commit")
                    .details(json!({"path":requested,"mode":mode})),
            );
        }
        let content = match self
            .readers
            .object(&self.runner, &pool, &current, max_bytes as usize)
        {
            Ok((_, content)) => content,
            Err(e) if e.code == "limit_exceeded" => {
                let size = self.git(
                    &b.repository_id,
                    vec!["cat-file".into(), "-s".into(), current.clone()],
                )?;
                let size = String::from_utf8_lossy(&size).trim().parse::<u64>().ok();
                return Err(Error::new(
                    "too_large",
                    "File exceeds max_bytes; no content is returned",
                )
                .details(json!({"oid":typed(&current),"size":size,"max_bytes":max_bytes})));
            }
            Err(e) => return Err(e),
        };
        Ok(json!({"oid":typed(&current),"size":content.len(),"content_base64":base64(&content)}))
    }
    fn query_lfs_inventory(&self, b: &Binding, p: &Value) -> Result<Value> {
        let commit = oid(p, "commit")?;
        let (inventory, tree) = self.lfs_inventory(b, &commit)?;
        Ok(inventory.to_json(&b.repository_id, b.binding_generation, &commit, &tree))
    }
    pub(crate) fn lfs_inventory(
        &self,
        b: &Binding,
        commit: &str,
    ) -> Result<(crate::lfs::LfsInventory, String)> {
        if !b.allow_lfs() {
            return Err(Error::new(
                "unsupported_feature",
                "LFS inspection is disabled by feature_profile no_attributes_v1",
            ));
        }
        let (inspection, tree) = self.inspect_source_revision(b, commit)?;
        Ok((inspection.lfs, tree))
    }

    pub(crate) fn inspect_source_revision(
        &self,
        b: &Binding,
        commit: &str,
    ) -> Result<(crate::lfs::TreeInspection, String)> {
        let pool = self.pool_path(&b.repository_id);
        let (kind, bytes) = self.readers.object(&self.runner, &pool, commit, 65536)?;
        if kind != "commit" {
            return Err(Error::new("invalid_request", "Expected commit object"));
        }
        let tree = bytes
            .strip_prefix(b"tree ")
            .and_then(|rest| rest.get(..40))
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .filter(|hex| {
                hex.len() == 40
                    && hex
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            })
            .ok_or_else(|| Error::new("git_failed", "Malformed commit object"))?
            .to_owned();
        let mut git_run = |args: &[String], stdin: &[u8]| -> Result<Vec<u8>> {
            let output =
                self.runner
                    .run_with(&pool, args, stdin, &[], self.runner.limits.timeout)?;
            if !output.status.success() {
                return Err(Error::new("git_failed", "Git command failed")
                    .details(json!({"exit_code": output.status.code()})));
            }
            Ok(output.stdout)
        };
        let mut read_blob = |blob_oid: &str, limit: usize| -> Result<Vec<u8>> {
            let (kind, bytes) = self.readers.object(&self.runner, &pool, blob_oid, limit)?;
            if kind != "blob" {
                return Err(Error::new("git_failed", "Expected blob object"));
            }
            Ok(bytes)
        };
        let inspection = crate::lfs::inspect_tree(
            &pool,
            commit,
            b.allow_lfs(),
            true,
            &self.runner,
            &mut git_run,
            &mut read_blob,
        )?;
        Ok((inspection, tree))
    }
    fn query_diff(&self, b: &Binding, p: &Value) -> Result<Value> {
        let id = &b.repository_id;
        let base = oid(p, "base")?;
        let target = oid(p, "target")?;
        self.require_commit(b, &base)?;
        self.require_commit(b, &target)?;
        let limit = p["limit"].as_u64().unwrap_or(100);
        if limit == 0 || limit > 1000 {
            return Err(Error::new("limit_exceeded", "Diff limit must be 1..1000"));
        }
        let bytes = self.git(
            id,
            vec![
                "diff".into(),
                "--no-ext-diff".into(),
                "--no-textconv".into(),
                "--no-renames".into(),
                "--name-status".into(),
                "-z".into(),
                base,
                target,
                "--".into(),
            ],
        )?;
        let mut parts = bytes.split(|x| *x == 0).filter(|x| !x.is_empty());
        let mut entries = vec![];
        let mut truncated = false;
        while let Some(status) = parts.next() {
            let name = parts
                .next()
                .ok_or_else(|| Error::new("git_failed", "Malformed diff output"))?;
            if entries.len() >= limit as usize {
                truncated = true;
                break;
            }
            entries.push(
                json!({"status":std::str::from_utf8(status).unwrap_or("?"),"path":path(name)}),
            );
        }
        Ok(json!({"entries":entries,"truncated":truncated}))
    }
}

/// Largest file a `blob` answer may carry (1 MiB).
pub const BLOB_MAX_BYTES: usize = 1024 * 1024;
/// Largest tree object `blob` reads while resolving a path.
const BLOB_TREE_MAX_BYTES: usize = 16 * 1024 * 1024;

fn blob_not_found(path: &str) -> Error {
    Error::new("not_found", "No such path at that commit").details(json!({"path":path}))
}

/// Split a repository-relative path into exact tree entry names.
fn blob_path(path: &str) -> Result<Vec<&str>> {
    let invalid = || {
        Error::new(
            "invalid_request",
            "path must be a relative file path without empty, '.' or '..' components",
        )
    };
    if path.is_empty() || path.len() > 4096 || path.contains('\0') {
        return Err(invalid());
    }
    let components = path.split('/').collect::<Vec<_>>();
    if components
        .iter()
        .any(|c| c.is_empty() || *c == "." || *c == "..")
    {
        return Err(invalid());
    }
    Ok(components)
}

/// Find `name` in a raw tree object (`<mode> <name>\0<20-byte id>` entries).
fn find_tree_entry(tree: &[u8], name: &[u8]) -> Result<Option<(String, String)>> {
    let malformed = || Error::new("git_failed", "Malformed tree object");
    let mut rest = tree;
    while !rest.is_empty() {
        let space = rest.iter().position(|x| *x == b' ').ok_or_else(malformed)?;
        let nul = rest.iter().position(|x| *x == 0).ok_or_else(malformed)?;
        if nul < space || rest.len() < nul + 21 {
            return Err(malformed());
        }
        if &rest[space + 1..nul] == name {
            let mode = std::str::from_utf8(&rest[..space]).map_err(|_| malformed())?;
            return Ok(Some((
                mode.to_owned(),
                hex::encode(&rest[nul + 1..nul + 21]),
            )));
        }
        rest = &rest[nul + 21..];
    }
    Ok(None)
}

fn parse_tree_entry(entry: &[u8]) -> Result<Value> {
    let tab = entry
        .iter()
        .position(|x| *x == b'\t')
        .ok_or_else(|| Error::new("git_failed", "Malformed tree output"))?;
    let header = std::str::from_utf8(&entry[..tab])
        .map_err(|_| Error::new("git_failed", "Malformed tree header"))?
        .split(' ')
        .collect::<Vec<_>>();
    if header.len() != 3 {
        return Err(Error::new("git_failed", "Malformed tree header"));
    }
    Ok(
        json!({"mode":header[0],"type":header[1],"oid":typed(header[2]),"path":path(&entry[tab+1..])}),
    )
}

// Validate both the envelope and the decoded bytes; hex is a transport encoding only.
fn literal_tree_name(value: &Value) -> Result<Vec<u8>> {
    let invalid = || {
        Error::new(
            "invalid_request",
            "entry must encode one literal path component",
        )
    };
    let fields = value.as_object().ok_or_else(invalid)?;
    if fields.len() != 2 {
        return Err(invalid());
    }
    let text = value["value"].as_str().ok_or_else(invalid)?;
    if text.len() > 8192 {
        return Err(invalid());
    }
    let bytes = match value["encoding"].as_str() {
        Some("utf8") => text.as_bytes().to_vec(),
        Some("hex") => hex::decode(text).map_err(|_| invalid())?,
        _ => return Err(invalid()),
    };
    if bytes.is_empty()
        || bytes.len() > 4096
        || bytes == b"."
        || bytes == b".."
        || bytes.contains(&0)
        || bytes.contains(&b'/')
    {
        return Err(invalid());
    }
    Ok(bytes)
}

/// Validate the complete bounded object before claiming presence or absence.
fn exact_tree_entry(tree: &[u8], name: &[u8]) -> Result<Option<Value>> {
    let malformed = || Error::new("git_failed", "Malformed or ambiguous tree object");
    let mut rest = tree;
    let mut found = None;
    let mut names = std::collections::HashSet::new();
    while !rest.is_empty() {
        let space = rest.iter().position(|b| *b == b' ').ok_or_else(malformed)?;
        let nul = rest.iter().position(|b| *b == 0).ok_or_else(malformed)?;
        if nul <= space + 1 || rest.len() < nul + 21 {
            return Err(malformed());
        }
        let (mode, kind) = match &rest[..space] {
            b"100644" => ("100644", "blob"),
            b"100755" => ("100755", "blob"),
            b"120000" => ("120000", "blob"),
            b"40000" => ("040000", "tree"),
            b"160000" => ("160000", "commit"),
            _ => return Err(malformed()),
        };
        let component = &rest[space + 1..nul];
        if component.contains(&b'/')
            || component == b"."
            || component == b".."
            || !names.insert(component)
        {
            return Err(malformed());
        }
        if component == name {
            found = Some(json!({"mode":mode,"type":kind,
                "oid":typed(&hex::encode(&rest[nul+1..nul+21])),"path":path(component)}));
        }
        rest = &rest[nul + 21..];
    }
    Ok(found)
}
