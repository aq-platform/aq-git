//! Stale ref locks in pools.
//!
//! A Git child that dies without its own cleanup (SIGKILL, the OOM killer) leaves
//! `packed-refs.lock`, `packed-refs.new` or `refs/**/*.lock` behind, and every
//! later ref transaction in that repository fails. Ref-writing children register
//! here while they run. Locks in a repository with no registered writer are stale.
use crate::Result;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
};

#[derive(Default)]
struct Writers {
    running: usize,
    /// One of them was killed, so its locks go when the last one ends.
    killed: bool,
}
/// Ref-writing Git children running in this process, by repository directory.
static LIVE_WRITERS: Mutex<BTreeMap<PathBuf, Writers>> = Mutex::new(BTreeMap::new());

fn live_writers() -> MutexGuard<'static, BTreeMap<PathBuf, Writers>> {
    LIVE_WRITERS
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

/// Git subcommands that write refs.
pub(crate) const REF_WRITERS: &[&str] = &["update-ref", "fetch", "gc", "pack-refs"];

/// Marks a ref-writing Git child as running in a repository until dropped.
pub(crate) struct LiveWriter {
    git_dir: PathBuf,
    /// Set when the child got SIGKILL and could not remove its own locks.
    pub(crate) killed: bool,
}
impl LiveWriter {
    /// `dir` is a bare repository, or a workspace with its `.git` directory.
    pub(crate) fn enter(dir: &Path) -> Self {
        let git_dir = Some(dir.join(".git"))
            .filter(|git_dir| git_dir.is_dir())
            .unwrap_or_else(|| dir.to_owned());
        live_writers().entry(git_dir.clone()).or_default().running += 1;
        Self {
            git_dir,
            killed: false,
        }
    }
}
impl Drop for LiveWriter {
    fn drop(&mut self) {
        let mut all = live_writers();
        let Some(writers) = all.get_mut(&self.git_dir) else {
            return;
        };
        writers.running -= 1;
        writers.killed |= self.killed;
        if writers.running > 0 {
            return;
        }
        let killed = writers.killed;
        all.remove(&self.git_dir);
        drop(all);
        // A failed sweep leaves the lock to the next command that meets it.
        if killed && let Err(error) = clear_stale(&self.git_dir, "writer_killed") {
            eprintln!(
                "{}",
                serde_json::json!({"event":"stale_ref_lock_kept","path":self.git_dir,"error_code":error.code})
            );
        }
    }
}

/// Git's message when a lock or temporary file it creates exclusively already exists.
pub(crate) fn names_existing_lock(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr).contains("File exists")
}

/// Removes the ref lock files of the bare repository `git_dir` unless a
/// ref-writing Git child of this process runs there. Logs and returns each removal.
pub(crate) fn clear_stale(git_dir: &Path, trigger: &str) -> Result<Vec<PathBuf>> {
    // Holding the registry keeps a new writer from starting during the sweep.
    let writers = live_writers();
    if writers.contains_key(git_dir) {
        return Ok(Vec::new());
    }
    let mut candidates = ["packed-refs.lock", "packed-refs.new", "HEAD.lock"]
        .map(|name| git_dir.join(name))
        .to_vec();
    let mut pending = vec![git_dir.join("refs")];
    while let Some(dir) = pending.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() && entry.file_name().as_encoded_bytes().ends_with(b".lock") {
                candidates.push(entry.path());
            }
        }
    }
    let mut removed = Vec::new();
    for path in candidates {
        match fs::remove_file(&path) {
            Ok(()) => {
                eprintln!(
                    "{}",
                    serde_json::json!({"event":"stale_ref_lock_removed","trigger":trigger,"path":path})
                );
                removed.push(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(removed)
}

/// Clears stale ref locks in every pool of the state root. At startup no Git
/// child of this owner runs, so every lock found is stale.
pub(crate) fn clear_stale_in_pools(state_root: &Path) -> Result<()> {
    let repositories = match fs::read_dir(state_root.join("repositories")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for repository in repositories {
        let repository = repository?;
        let pool = repository.path().join("objects.git");
        if repository.file_type()?.is_dir() && fs::symlink_metadata(&pool).is_ok_and(|m| m.is_dir())
        {
            clear_stale(&pool, "startup")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_live_writer_keeps_its_locks() {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path();
        fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
        for name in [
            "packed-refs.lock",
            "packed-refs.new",
            "refs/heads/a.lock",
            "refs/heads/b",
        ] {
            fs::write(git_dir.join(name), "").unwrap();
        }
        let writer = LiveWriter::enter(git_dir);
        assert!(clear_stale(git_dir, "test").unwrap().is_empty());
        drop(writer);
        let mut removed = clear_stale(git_dir, "test").unwrap();
        removed.sort();
        assert_eq!(
            removed,
            ["packed-refs.lock", "packed-refs.new", "refs/heads/a.lock"].map(|n| git_dir.join(n))
        );
        assert!(git_dir.join("refs/heads/b").exists());
    }

    #[test]
    fn a_killed_writers_locks_go_when_the_last_writer_ends() {
        let dir = tempfile::tempdir().unwrap();
        // A workspace: its own files named like ref locks are not touched.
        let lock = dir.path().join(".git/refs/heads/a.lock");
        let tracked = dir.path().join("refs/tracked.lock");
        for file in [&lock, &tracked] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "").unwrap();
        }
        let mut killed = LiveWriter::enter(dir.path());
        let other = LiveWriter::enter(dir.path());
        killed.killed = true;
        drop(killed);
        assert!(lock.exists());
        drop(other);
        assert!(!lock.exists() && tracked.exists());
    }
}
