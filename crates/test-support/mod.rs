//! Shared real-Git lookup for fixtures; production executable policy is unchanged.
#![allow(dead_code)]
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::OnceLock,
};

pub fn executable() -> &'static Path {
    static GIT: OnceLock<PathBuf> = OnceLock::new();
    GIT.get_or_init(|| {
        const FALLBACK: &str = "/usr/bin/git";
        let search_path = std::env::var_os("PATH").unwrap_or_default();
        let candidates = std::env::var_os("AQ_GIT_TEST_GIT")
            .map(PathBuf::from)
            .into_iter()
            .chain(std::env::split_paths(&search_path).map(|dir| dir.join("git")))
            .chain([PathBuf::from(FALLBACK)]);
        for path in candidates {
            if let Ok(path) = path.canonicalize()
                && let Ok(metadata) = path.metadata()
                && metadata.is_file()
                && metadata.permissions().mode() & 0o111 != 0
            {
                return path;
            }
        }
        panic!("git not found: tried AQ_GIT_TEST_GIT, then git on PATH, then {FALLBACK}");
    })
}

pub fn git_lfs_executable() -> &'static Path {
    static GIT_LFS: OnceLock<PathBuf> = OnceLock::new();
    GIT_LFS.get_or_init(|| {
        let search_path = std::env::var_os("PATH").unwrap_or_default();
        let candidates = std::env::var_os("AQ_GIT_TEST_GIT_LFS")
            .map(PathBuf::from)
            .into_iter()
            .chain(std::env::split_paths(&search_path).map(|dir| dir.join("git-lfs")))
            .chain(["/usr/local/bin/git-lfs", "/usr/bin/git-lfs"].map(PathBuf::from));
        for path in candidates {
            if let Ok(path) = path.canonicalize()
                && let Ok(metadata) = path.metadata()
                && metadata.is_file()
                && metadata.permissions().mode() & 0o111 != 0
            {
                return path;
            }
        }
        panic!(
            "git-lfs not found: install pinned official git-lfs or set AQ_GIT_TEST_GIT_LFS; tried AQ_GIT_TEST_GIT_LFS, PATH, /usr/local/bin/git-lfs, /usr/bin/git-lfs"
        );
    })
}

/// Substitute a shell-quoted absolute executable into a generated fixture script.
pub fn script(template: impl AsRef<str>) -> String {
    let quoted = format!(
        "'{}'",
        executable()
            .to_str()
            .expect("UTF-8 Git fixture path")
            .replace('\'', "'\\''")
    );
    template.as_ref().replace("@GIT@", &quoted)
}
