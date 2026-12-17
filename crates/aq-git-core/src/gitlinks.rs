//! Protection of committed direct submodule pins (mode `160000` gitlinks) and
//! their root `.gitmodules` metadata on every incoming ref and final candidate.
//!
//! Ordinary work never changes a pin or the metadata blob. Every new commit must
//! keep the link state of one of its parents (a new root commit carries none), so
//! an intermediate tamper is refused even when a later commit reverts it. The
//! final tree must keep the authorized base's link state exactly, or differ from
//! it only by one server-authorized [`PinUpdate`]. Only `git diff-tree` output of
//! the parent repository is read; no child repository, URL or update command is
//! ever consulted.
use crate::{Error, Result, operations, service::RepositoryService};
use aq_git_protocol::ObjectId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(crate) const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const GITLINK: &str = "160000";
const ABSENT_MODE: &str = "000000";
const METADATA: &str = ".gitmodules";
/// New commits inspected per protected ref update before refusing as too large.
pub(crate) const MAX_PROTECTED_COMMITS: usize = 10_000;
pub(crate) type Git<'a> = dyn FnMut(Vec<String>) -> Result<Vec<u8>> + 'a;

/// One changed gitlink or `.gitmodules` entry between two trees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LinkChange {
    pub path: String,
    pub old_mode: String,
    pub old_oid: String,
    pub new_mode: String,
    pub new_oid: String,
}
impl LinkChange {
    fn reason(&self) -> &'static str {
        let (old, new) = (self.old_mode == GITLINK, self.new_mode == GITLINK);
        if !old && !new {
            return match (self.old_mode.as_str(), self.new_mode.as_str()) {
                (ABSENT_MODE, _) => "metadata_added",
                (_, ABSENT_MODE) => "metadata_deleted",
                _ => "metadata_changed",
            };
        }
        match (old, new) {
            (true, true) => "pin_moved",
            (false, true) if self.old_mode == ABSENT_MODE => "pin_added",
            (true, false) if self.new_mode == ABSENT_MODE => "pin_deleted",
            _ => "pin_replaced",
        }
    }
}

fn wire(mode: &str, oid: &str) -> Value {
    if mode == ABSENT_MODE {
        Value::Null
    } else {
        operations::wire_oid(oid)
    }
}

/// A refused change, preferring a pin over metadata. Details carry the path,
/// reason and OIDs only, never declaration contents.
fn violation(commit: &str, changes: &[LinkChange]) -> Error {
    let change = changes
        .iter()
        .find(|c| c.old_mode == GITLINK || c.new_mode == GITLINK)
        .unwrap_or(&changes[0]);
    Error::new(
        "gitlink_protected",
        "ordinary work cannot change submodule pins or .gitmodules metadata",
    )
    .details(json!({"commit":operations::wire_oid(commit),"path":change.path,"reason":change.reason(),
        "expected":wire(&change.old_mode,&change.old_oid),"actual":wire(&change.new_mode,&change.new_oid)}))
}

pub(crate) fn pin_conflict(path: &str, expected_old: &str, actual: Option<&str>) -> Error {
    Error::new(
        "pin_conflict",
        "the parent no longer records the expected old submodule pin",
    )
    .details(
        json!({"path":path,"expected_old":operations::wire_oid(expected_old),
        "actual":actual.map(operations::wire_oid)}),
    )
}

fn denied(reason: &str) -> Error {
    Error::new(
        "pin_update_denied",
        "submodule pin update is not authorized by a trusted delivery receipt",
    )
    .details(json!({"reason":reason}))
}

/// Gitlink and `.gitmodules` changes between two tree-ish objects.
pub(crate) fn link_changes(git: &mut Git, from: &str, to: &str) -> Result<Vec<LinkChange>> {
    let raw = git(vec![
        "diff-tree".into(),
        "-r".into(),
        "-z".into(),
        "--raw".into(),
        "--no-abbrev".into(),
        "--no-renames".into(),
        "--ignore-submodules=none".into(),
        from.into(),
        to.into(),
    ])?;
    let malformed = || Error::new("git_failed", "malformed diff-tree output");
    let mut fields = raw.split(|b| *b == 0).filter(|f| !f.is_empty());
    let mut changes = vec![];
    while let Some(header) = fields.next() {
        let path = fields.next().ok_or_else(malformed)?;
        let header = std::str::from_utf8(header)
            .ok()
            .and_then(|h| h.strip_prefix(':'))
            .ok_or_else(malformed)?;
        let parts = header.split(' ').collect::<Vec<_>>();
        let [old_mode, new_mode, old_oid, new_oid, _status] = parts[..] else {
            return Err(malformed());
        };
        let path = String::from_utf8_lossy(path).into_owned();
        if old_mode == GITLINK || new_mode == GITLINK || path == METADATA {
            changes.push(LinkChange {
                path,
                old_mode: old_mode.into(),
                old_oid: old_oid.into(),
                new_mode: new_mode.into(),
                new_oid: new_oid.into(),
            });
        }
    }
    Ok(changes)
}

/// Whether `commit` has a root `.gitmodules` entry of any type.
pub(crate) fn has_metadata(git: &mut Git, commit: &str) -> Result<bool> {
    let raw = git(vec![
        "ls-tree".into(),
        "-z".into(),
        "--full-tree".into(),
        commit.into(),
        "--".into(),
        METADATA.into(),
    ])?;
    Ok(raw
        .split(|b| *b == 0)
        .any(|entry| entry.ends_with(b"\t.gitmodules")))
}

/// The exact `(mode, oid)` entry at literal `path` of `commit`, if any.
pub(crate) fn entry_at(
    git: &mut Git,
    commit: &str,
    path: &str,
) -> Result<Option<(String, String)>> {
    let raw = git(vec![
        "ls-tree".into(),
        "-z".into(),
        "--full-tree".into(),
        commit.into(),
        "--".into(),
        path.into(),
    ])?;
    for entry in raw.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let Some(tab) = entry.iter().position(|b| *b == b'\t') else {
            return Err(Error::new("git_failed", "malformed tree entry"));
        };
        if &entry[tab + 1..] != path.as_bytes() {
            continue;
        }
        let header = String::from_utf8_lossy(&entry[..tab]).into_owned();
        let fields = header.split(' ').collect::<Vec<_>>();
        if let [mode, _, oid] = fields[..] {
            return Ok(Some((mode.into(), oid.into())));
        }
        return Err(Error::new("git_failed", "malformed tree entry"));
    }
    Ok(None)
}

/// Every commit reachable from `tip` but not from `exclude` keeps the link
/// state of one of its parents; a new root commit carries no link state.
/// Parents are inspected before children, so the first change is reported.
pub(crate) fn check_history(git: &mut Git, tip: &str, exclude: &[String]) -> Result<()> {
    let mut args = vec![
        "rev-list".into(),
        "--parents".into(),
        "--topo-order".into(),
        "--reverse".into(),
        format!("--max-count={}", MAX_PROTECTED_COMMITS + 1),
        tip.into(),
        "--not".into(),
    ];
    args.extend(exclude.iter().cloned());
    let listed = git(args)?;
    let listed = String::from_utf8_lossy(&listed);
    let lines = listed.lines().filter(|l| !l.is_empty()).collect::<Vec<_>>();
    if lines.len() > MAX_PROTECTED_COMMITS {
        return Err(Error::new(
            "limit_exceeded",
            "too many new commits to verify submodule pin protection",
        )
        .details(json!({"max_commits":MAX_PROTECTED_COMMITS})));
    }
    for line in lines {
        let mut ids = line.split(' ');
        let commit = ids.next().unwrap_or_default();
        let parents = ids.collect::<Vec<_>>();
        let bases = if parents.is_empty() {
            vec![EMPTY_TREE]
        } else {
            parents
        };
        let mut first = None;
        let mut kept = false;
        for parent in bases {
            let changes = link_changes(git, parent, commit)?;
            if changes.is_empty() {
                kept = true;
                break;
            }
            first.get_or_insert(changes);
        }
        if !kept {
            let changes = first.unwrap_or_default();
            return Err(violation(commit, &changes));
        }
    }
    Ok(())
}

/// Ordinary protection of an incoming `tip`. The final link state must equal
/// one of `references` (the first is reported on refusal; none skips the final
/// comparison). New history relative to `exclude` is inspected commit by commit
/// whenever the tip or an exclusion carries `.gitmodules`; a plain repository
/// keeps its existing behaviour apart from the final comparison.
pub(crate) fn protect(
    git: &mut Git,
    tip: &str,
    references: &[String],
    exclude: &[String],
) -> Result<()> {
    if let Some(first) = references.first() {
        let mut refused = None;
        for reference in references {
            let changes = link_changes(git, reference, tip)?;
            if changes.is_empty() {
                refused = None;
                break;
            }
            if reference == first {
                refused = Some(violation(tip, &changes));
            }
        }
        if let Some(error) = refused {
            return Err(error);
        }
    }
    let mut parent = has_metadata(git, tip)?;
    for reference in exclude {
        if parent {
            break;
        }
        parent = has_metadata(git, reference)?;
    }
    if parent {
        check_history(git, tip, exclude)?;
    }
    Ok(())
}

/// Final candidate comparison: identical link state, or exactly the authorized
/// transition of one gitlink with unchanged metadata.
pub(crate) fn check_final(
    git: &mut Git,
    base: &str,
    tip: &str,
    update: Option<&PinUpdate>,
) -> Result<()> {
    let changes = link_changes(git, base, tip)?;
    let Some(update) = update else {
        return match changes.is_empty() {
            false => Err(violation(tip, &changes)),
            true => Ok(()),
        };
    };
    let expected = LinkChange {
        path: update.path.clone(),
        old_mode: GITLINK.into(),
        old_oid: update.old_oid.hex.clone(),
        new_mode: GITLINK.into(),
        new_oid: update.delivered_oid.hex.clone(),
    };
    if changes == [expected.clone()] {
        return Ok(());
    }
    if let Some(change) = changes.iter().find(|c| c.path == update.path)
        && (change.old_mode != GITLINK || change.old_oid != expected.old_oid)
    {
        return Err(pin_conflict(
            &update.path,
            &expected.old_oid,
            (change.old_mode == GITLINK).then_some(change.old_oid.as_str()),
        ));
    }
    match changes.iter().find(|c| **c != expected) {
        Some(change) => Err(violation(tip, std::slice::from_ref(change))),
        None => Err(Error::new(
            "gitlink_protected",
            "the authorized submodule pin update is not present",
        )
        .details(json!({"commit":operations::wire_oid(tip),"path":update.path,"reason":"pin_not_updated"}))),
    }
}

/// Replace exactly one gitlink entry of `commit`'s tree and return the new
/// root tree. Only the parent's tree objects are read and written.
pub(crate) fn replace_gitlink(
    git: &mut Git,
    mktree: &mut Mktree,
    commit: &str,
    path: &str,
    old: &str,
    new: &str,
) -> Result<String> {
    let components = path.split('/').collect::<Vec<_>>();
    let root = String::from_utf8_lossy(&git(vec![
        "rev-parse".into(),
        format!("{commit}^{{tree}}"),
    ])?)
    .trim()
    .to_owned();
    rewrite(git, mktree, &root, &components, path, old, new)
}
/// Writes one tree from `git mktree -z` input and returns its OID.
pub(crate) type Mktree<'a> = dyn FnMut(Vec<u8>) -> Result<Vec<u8>> + 'a;

fn rewrite(
    git: &mut Git,
    mktree: &mut Mktree,
    tree: &str,
    components: &[&str],
    path: &str,
    old: &str,
    new: &str,
) -> Result<String> {
    let listing = git(vec!["ls-tree".into(), "-z".into(), tree.into()])?;
    let mut out = Vec::with_capacity(listing.len());
    let mut found = false;
    for entry in listing.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let tab = entry
            .iter()
            .position(|b| *b == b'\t')
            .ok_or_else(|| Error::new("git_failed", "malformed tree entry"))?;
        let name = &entry[tab + 1..];
        if name != components[0].as_bytes() {
            out.extend_from_slice(entry);
            out.push(0);
            continue;
        }
        found = true;
        let header = String::from_utf8_lossy(&entry[..tab]).into_owned();
        let fields = header.split(' ').collect::<Vec<_>>();
        let [mode, kind, oid] = fields[..] else {
            return Err(Error::new("git_failed", "malformed tree entry"));
        };
        let replaced = if components.len() == 1 {
            if mode != GITLINK || oid != old {
                return Err(pin_conflict(path, old, (mode == GITLINK).then_some(oid)));
            }
            format!("{GITLINK} commit {new}")
        } else {
            if mode != "040000" {
                return Err(pin_conflict(path, old, None));
            }
            let child = rewrite(git, mktree, oid, &components[1..], path, old, new)?;
            format!("{mode} {kind} {child}")
        };
        out.extend_from_slice(replaced.as_bytes());
        out.push(b'\t');
        out.extend_from_slice(name);
        out.push(0);
    }
    if !found {
        return Err(pin_conflict(path, old, None));
    }
    let tree = mktree(out)?;
    Ok(String::from_utf8_lossy(&tree).trim().to_owned())
}

/// The server-authorized transition of one direct gitlink from the exact old
/// pin to a protected delivered child commit.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PinUpdate {
    pub parent_repository_id: String,
    pub parent_commit: ObjectId,
    pub modules_blob_oid: ObjectId,
    pub path: String,
    pub old_oid: ObjectId,
    pub child_repository_id: String,
    pub child_binding_generation: u64,
    pub delivered_oid: ObjectId,
    pub delivery_receipt_id: String,
}

impl RepositoryService {
    /// `git mktree -z --missing` in `path`: gitlink targets are child objects.
    pub(crate) fn mktree_at(&self, path: &std::path::Path, input: Vec<u8>) -> Result<Vec<u8>> {
        let output = self.repositories.runner.run_with(
            path,
            &["mktree".into(), "-z".into(), "--missing".into()],
            &input,
            &[],
            std::time::Duration::from_secs(120),
        )?;
        if !output.status.success() {
            return Err(Error::new("git_failed", "Git operation failed"));
        }
        Ok(output.stdout)
    }

    /// Prove the exact old pin in `base` and the delivered child commit from a
    /// trusted retention receipt of the registered child repository. A
    /// worker-supplied value never substitutes for the service's own records.
    pub(crate) fn authorize_pin_update(
        &self,
        parent: &str,
        base: &str,
        update: &PinUpdate,
    ) -> Result<()> {
        for value in [
            &update.parent_commit,
            &update.modules_blob_oid,
            &update.old_oid,
            &update.delivered_oid,
        ] {
            operations::oid(value)?;
        }
        operations::id(&update.parent_repository_id)?;
        operations::id(&update.child_repository_id)?;
        operations::id(&update.delivery_receipt_id)?;
        if update.parent_repository_id != parent {
            return Err(denied("parent_repository_mismatch"));
        }
        if update.parent_commit.hex != base {
            return Err(denied("parent_commit_mismatch"));
        }
        if update.child_repository_id == parent {
            return Err(denied("child_is_parent"));
        }
        if update.old_oid == update.delivered_oid {
            return Err(Error::new(
                "invalid_request",
                "pin update must change the gitlink",
            ));
        }
        let pool = self.repositories.pool_path(parent);
        let mut git = |args| self.git_at(&pool, args);
        let (metadata, entries) = crate::repository::direct_submodules(&mut git, base)?;
        if metadata.as_deref() != Some(update.modules_blob_oid.hex.as_str()) {
            return Err(denied("metadata_mismatch"));
        }
        let Some(entry) = entries.iter().find(|e| e["path"] == update.path) else {
            return Err(denied("path_not_declared"));
        };
        let actual = entry["oid"]["hex"].as_str().unwrap_or_default();
        if actual != update.old_oid.hex {
            return Err(pin_conflict(
                &update.path,
                &update.old_oid.hex,
                Some(actual),
            ));
        }
        let child = update.child_repository_id.as_str();
        let binding = self
            .repositories
            .binding(child)
            .map_err(|_| denied("child_not_registered"))?;
        if binding.binding_generation != update.child_binding_generation {
            return Err(Error::new(
                "binding_conflict",
                "child binding generation differs from the authorized pin update",
            )
            .details(json!({"binding_generation":binding.binding_generation})));
        }
        self.trusted_receipt(child, update)
    }

    fn trusted_receipt(&self, child: &str, update: &PinUpdate) -> Result<()> {
        let receipt = update.delivery_receipt_id.as_str();
        let delivered = update.delivered_oid.hex.as_str();
        let record = self
            .root
            .retention(receipt)?
            .ok_or_else(|| denied("receipt_not_found"))?;
        let matches = record.repository_id == child
            && record.resource == "retained_commit"
            && record.binding_generation == update.child_binding_generation
            && record.refs.iter().any(|r| r.oid == delivered);
        if !matches {
            return Err(denied("receipt_mismatch"));
        }
        if record.state != crate::state::RetentionState::Active {
            return Err(denied("receipt_released"));
        }
        let operation = self
            .root
            .operation(receipt)?
            .ok_or_else(|| denied("receipt_untrusted"))?;
        let result = operation.result.unwrap_or(Value::Null);
        let trusted = operation.status == crate::state::OperationStatus::Complete
            && operation.payload["operation"] == aq_git_protocol::REPO_RETAIN_COMMIT
            && operation.payload["repository_id"] == child
            && result["repository_id"] == child
            && result["binding_generation"] == update.child_binding_generation
            && result["commit"]["hex"] == delivered;
        if !trusted {
            return Err(denied("receipt_untrusted"));
        }
        self.active_handle(child, receipt)
            .map_err(|_| denied("receipt_released"))?;
        self.commit_exists(child, delivered)
    }
}
