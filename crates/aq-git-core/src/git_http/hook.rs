//! The `pre-receive` hook of a task push.
//!
//! `aq-git serve` installs a tiny shell script that re-runs its own executable
//! with [`HOOK_MARKER`]. Git runs `pre-receive` inside its object quarantine, so a
//! rejected push leaves no object or ref behind. The hook checks which refs the
//! push updates and that every pushed commit keeps the committed submodule pins
//! and `.gitmodules` metadata of the grant's base (or of main, after a merge with
//! main). LFS sources must match the range already verified by the service.
//! Git itself checks the objects (`receive.fsckObjects`) and the size
//! (`receive.maxInputSize`). The grant arrives in the `AQ_GIT_HTTP_GRANT`
//! environment variable of the `git receive-pack` child, the service's Git
//! executable in `AQ_GIT_HTTP_GIT`.
use super::{Grant, ZERO_OID};
use crate::{Error, Result};
use std::io::Read;

pub(crate) const HOOK_MARKER: &str = "__aq_git_hook_v1";
pub(crate) const GRANT_ENV: &str = "AQ_GIT_HTTP_GRANT";
pub(crate) const APPROVED_SOURCE_ENV: &str = "AQ_GIT_HTTP_APPROVED_SOURCE";
pub(crate) const GIT_ENV: &str = "AQ_GIT_HTTP_GIT";

/// Runs the hook when the process was started as one. Call before argument parsing.
pub fn run_hook_if_requested() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    if args.next()? != HOOK_MARKER {
        return None;
    }
    let kind = args.next().unwrap_or_default();
    let result = match kind.to_str() {
        Some("pre-receive") => pre_receive(),
        _ => Err(Error::new("invalid_request", "unknown hook")),
    };
    Some(match result {
        Ok(()) => 0,
        Err(error) => {
            if error.details.is_null() {
                eprintln!("aq-git: push rejected: {}", error.message);
            } else {
                eprintln!("aq-git: push rejected: {} {}", error.message, error.details);
            }
            1
        }
    })
}

fn pre_receive() -> Result<()> {
    let grant: Grant = std::env::var(GRANT_ENV)
        .map_err(|_| Error::new("invalid_request", "push has no grant"))
        .and_then(|raw| Ok(serde_json::from_str(&raw)?))?;
    let mut input = String::new();
    std::io::stdin()
        .take(1024 * 1024)
        .read_to_string(&mut input)?;
    check_push(&grant, &input)?;
    let git = std::env::var_os(GIT_ENV)
        .ok_or_else(|| Error::new("invalid_request", "push has no Git executable"))?;
    // The Git runner strips inherited configuration. Carry only the object
    // directories Git selected for this receive-pack quarantine.
    let env: Vec<_> = ["GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES"]
        .into_iter()
        .filter_map(|key| std::env::var(key).ok().map(|value| (key.into(), value)))
        .collect();
    let pool = std::env::current_dir()?;
    let runner = crate::git::GitRunner::with_limits(git.into(), Default::default());
    let mut run = |args: &[String], stdin: &[u8]| {
        let output = runner.run_with(&pool, args, stdin, &env, runner.limits.timeout)?;
        if !output.status.success() {
            return Err(Error::new("git_failed", "Git operation failed"));
        }
        Ok(output.stdout)
    };
    protect_push(&grant, &input, &mut |args| run(&args, &[]))?;
    let approved = std::env::var(APPROVED_SOURCE_ENV).ok();
    for update in input.lines().filter(|line| !line.trim().is_empty()) {
        let tip = update.split(' ').nth(1).unwrap(); // checked by check_push above
        if let Some(exact) = &approved {
            if exact != tip {
                return Err(Error::new(
                    "lfs_scope_denied",
                    "Ref update differs from the accepted source",
                ));
            }
        } else {
            require_plain_range(&grant, tip, &pool, &mut run)?;
        }
    }
    Ok(())
}

type GitInput<'a> = dyn FnMut(&[String], &[u8]) -> Result<Vec<u8>> + 'a;

fn require_plain_range(
    grant: &Grant,
    tip: &str,
    pool: &std::path::Path,
    run: &mut GitInput<'_>,
) -> Result<()> {
    let mut baseline = None;
    for candidate in [&grant.base, super::MAIN_REF] {
        if let Ok(oid) = run(
            &[
                "rev-parse".into(),
                "--verify".into(),
                format!("{candidate}^{{commit}}"),
            ],
            &[],
        ) {
            baseline = Some(String::from_utf8_lossy(&oid).trim().to_owned());
            break;
        }
    }
    let mut args = vec!["rev-list".into(), tip.into()];
    if let Some(base) = &baseline {
        args.push(format!("^{base}"));
    }
    let history = run(&args, &[])?;
    let commits = std::str::from_utf8(&history)
        .map_err(|_| Error::new("git_failed", "Invalid push revision list"))?;
    let mut trees = std::collections::BTreeSet::new();
    let mut checked = std::collections::BTreeSet::new();
    // Include the baseline: a source removing its final asset still needs
    // durable bytes for the baseline and any intermediate edits.
    for commit in std::iter::once(tip)
        .chain(baseline.as_deref())
        .chain(commits.lines())
    {
        if checked.insert(commit) {
            let tree = run(&["rev-parse".into(), format!("{commit}^{{tree}}")], &[])?;
            if trees.insert(tree) && tree_uses_lfs(commit, pool, run)? {
                return Err(Error::new(
                    "lfs_scope_denied",
                    "An LFS push requires a verified candidate receipt",
                ));
            }
        }
    }
    Ok(())
}

fn tree_uses_lfs(commit: &str, pool: &std::path::Path, run: &mut GitInput<'_>) -> Result<bool> {
    let tree = run(&["ls-tree".into(), "-rz".into(), commit.into()], &[])?;
    let mut paths = Vec::new();
    let mut attributes = pool.join("info/attributes").exists();
    for entry in tree
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let Some(tab) = entry.iter().position(|byte| *byte == b'\t') else {
            return Err(Error::new("git_failed", "Invalid push tree"));
        };
        let path = &entry[tab + 1..];
        attributes |=
            path.rsplit(|byte| *byte == b'/').next() == Some(b".gitattributes".as_slice());
        if entry.starts_with(b"100644 blob ") || entry.starts_with(b"100755 blob ") {
            paths.extend_from_slice(path);
            paths.push(0);
        }
    }
    if !attributes || paths.is_empty() {
        return Ok(false);
    }
    let values = run(
        &[
            "check-attr".into(),
            format!("--source={commit}"),
            "--stdin".into(),
            "-z".into(),
            "filter".into(),
        ],
        &paths,
    )?;
    Ok(values
        .split(|byte| *byte == 0)
        .skip(2)
        .step_by(3)
        .any(|value| value == b"lfs"))
}

/// Every pushed commit must keep a parent's pins and metadata, and each new
/// tip must keep those of the grant's base or of current main.
pub(crate) fn protect_push(
    grant: &Grant,
    input: &str,
    git: &mut crate::gitlinks::Git,
) -> Result<()> {
    let mut references = vec![];
    for candidate in [grant.base.as_str(), super::MAIN_REF] {
        let resolved = git(vec![
            "rev-parse".into(),
            "--verify".into(),
            "--quiet".into(),
            format!("{candidate}^{{commit}}"),
        ]);
        if let Ok(oid) = resolved {
            let oid = String::from_utf8_lossy(&oid).trim().to_owned();
            if !references.contains(&oid) {
                references.push(oid);
            }
        }
    }
    for update in input.lines().filter(|l| !l.trim().is_empty()) {
        let fields: Vec<&str> = update.split(' ').collect();
        let [_old, new, _reference] = fields[..] else {
            return Err(Error::new("push_rejected", "malformed ref update"));
        };
        crate::gitlinks::protect(git, new, &references, &references)?;
    }
    Ok(())
}

/// The push check. `input` is the hook's stdin (`<old> <new> <ref>` per update):
/// every update must be of the grant's task branch or of the grant's try ref,
/// and none may delete either. Non-fast-forward updates are allowed: the client's
/// lease protects the task branch, and consecutive tries are siblings.
pub(crate) fn check_push(grant: &Grant, input: &str) -> Result<()> {
    let reject = |message: String| Err(Error::new("push_rejected", message));
    for update in input.lines().filter(|l| !l.trim().is_empty()) {
        let fields: Vec<&str> = update.split(' ').collect();
        let [_old, new, reference] = fields[..] else {
            return reject("malformed ref update".into());
        };
        let ref_kind = if reference == grant.task_ref {
            "task"
        } else if grant.try_ref.as_deref() == Some(reference) {
            "try"
        } else {
            return reject(format!(
                "ref {reference} is not the granted task ref {} or try ref",
                grant.task_ref
            ));
        };
        if new == ZERO_OID {
            return reject(format!("deleting the {ref_kind} ref is not allowed"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn grant() -> Grant {
        Grant {
            repository: "7d1f2ad4-0f0b-4c5e-9a46-2b1c1b7a9d11".into(),
            base: "a".repeat(40),
            task_ref: "refs/heads/aq/task-1".into(),
            try_ref: None,
            retained_refs: Vec::new(),
            max_push_bytes: 1000,
            operation: "0b0f1c2e-3a4b-4c5d-8e9f-a0b1c2d3e4f5".into(),
        }
    }
    #[test]
    fn only_updates_of_the_task_ref_pass() {
        let (old, new) = ("b".repeat(40), "c".repeat(40));
        let line = |reference: &str, new: &str| format!("{old} {new} {reference}\n");
        assert!(check_push(&grant(), &line("refs/heads/aq/task-1", &new)).is_ok());
        assert!(check_push(&grant(), &line("refs/heads/aq/task-1", ZERO_OID)).is_err());
        for other in ["refs/heads/main", "refs/heads/aq/task-2", "refs/tags/x"] {
            assert!(check_push(&grant(), &line(other, &new)).is_err(), "{other}");
        }
        let both = line("refs/heads/aq/task-1", &new) + &line("refs/heads/aq/task-2", &new);
        assert!(check_push(&grant(), &both).is_err());
        assert!(check_push(&grant(), "garbage").is_err());
    }
    #[test]
    fn only_the_granted_try_ref_may_be_created_or_force_updated() {
        let try_ref = "refs/heads/aq-try/5e3c2b1a-9d8e-4f7a-b6c5-d4e3f2a1b0c9";
        let other = "refs/heads/aq-try/0b0f1c2e-3a4b-4c5d-8e9f-a0b1c2d3e4f5";
        let granted = Grant {
            try_ref: Some(try_ref.into()),
            ..grant()
        };
        let new = "c".repeat(40);
        let line = |old: &str, new: &str, reference: &str| format!("{old} {new} {reference}\n");
        for old in [ZERO_OID.to_owned(), "b".repeat(40), "d".repeat(40)] {
            assert!(
                check_push(&granted, &line(&old, &new, try_ref)).is_ok(),
                "{old}"
            );
        }
        let error = check_push(&granted, &line(&new, ZERO_OID, try_ref)).unwrap_err();
        assert_eq!(error.code, "push_rejected");
        assert_eq!(error.message, "deleting the try ref is not allowed");
        for bad in [
            other.to_owned(),
            format!("{try_ref}/x"),
            "refs/heads/main".into(),
        ] {
            let error = check_push(&granted, &line(ZERO_OID, &new, &bad)).unwrap_err();
            assert_eq!(error.code, "push_rejected", "{bad}");
        }
        let task = "refs/heads/aq/task-1";
        assert!(check_push(&granted, &line(&new, &"e".repeat(40), task)).is_ok());
        assert!(check_push(&granted, &line(&new, ZERO_OID, task)).is_err());
        assert!(check_push(&grant(), &line(ZERO_OID, &new, try_ref)).is_err());
    }
}
