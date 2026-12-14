//! Linux task pressure. Cgroup pids count includes threads and zombies.
use serde::Serialize;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Serialize)]
pub struct ProcessHealth {
    pub status: &'static str,
    pub processes: usize,
    pub threads: usize,
    pub own_threads: usize,
    pub pids_current: Option<u64>,
    pub pids_limit: Option<u64>,
    pub warning_percent: u64,
}
impl ProcessHealth {
    pub fn sample() -> Self {
        let mut processes = 0;
        let mut threads = 0;
        if let Ok(entries) = std::fs::read_dir("/proc") {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().parse::<u32>().is_ok() {
                    processes += 1;
                    threads += thread_count(&entry.path()).unwrap_or(0);
                }
            }
        }
        let (current, limit) = task_accounting(cgroup_paths());
        Self {
            status: pressure(current, limit),
            processes,
            threads,
            own_threads: thread_count(Path::new("/proc/self")).unwrap_or(0),
            pids_current: current,
            pids_limit: limit,
            warning_percent: 80,
        }
    }
}
fn task_accounting(paths: impl IntoIterator<Item = PathBuf>) -> (Option<u64>, Option<u64>) {
    paths
        .into_iter()
        .filter_map(|path| read_pids(&path))
        // Parent limits also constrain this process. Report the most utilized
        // scope so a quiet nested group cannot hide pressure from siblings.
        .max_by_key(|(current, limit)| match (current, limit) {
            (Some(_), Some(0)) => (true, u128::MAX),
            (Some(current), Some(limit)) => {
                (true, u128::from(*current) * 10000 / u128::from(*limit))
            }
            _ => (false, 0),
        })
        .unwrap_or((None, None))
}
fn pressure(current: Option<u64>, limit: Option<u64>) -> &'static str {
    match (current, limit) {
        (Some(current), Some(limit)) if current >= limit => "unhealthy",
        (Some(current), Some(limit)) if current.saturating_mul(100) >= limit.saturating_mul(80) => {
            "warning"
        }
        (Some(_), _) => "healthy",
        _ => "unknown",
    }
}
fn thread_count(path: &Path) -> Option<usize> {
    std::fs::read_to_string(path.join("status"))
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("Threads:")?.trim().parse().ok())
}
fn cgroup_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(groups) = std::fs::read_to_string("/proc/self/cgroup") {
        for line in groups.lines() {
            let parts: Vec<_> = line.splitn(3, ':').collect();
            if parts.len() != 3 {
                continue;
            }
            let root = if parts[1].is_empty() {
                "/sys/fs/cgroup"
            } else if parts[1].split(',').any(|name| name == "pids") {
                "/sys/fs/cgroup/pids"
            } else {
                continue;
            };
            let relative = Path::new(parts[2].trim_start_matches('/'));
            if relative
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
            {
                let group = Path::new(root).join(relative);
                for ancestor in group.ancestors() {
                    if !ancestor.starts_with(root) {
                        break;
                    }
                    paths.push(ancestor.to_path_buf());
                }
            }
        }
    }
    // Cgroup namespaces commonly expose the container's group at the mount root.
    paths.extend([
        PathBuf::from("/sys/fs/cgroup"),
        PathBuf::from("/sys/fs/cgroup/pids"),
    ]);
    paths
}
fn read_pids(path: &Path) -> Option<(Option<u64>, Option<u64>)> {
    let current = std::fs::read_to_string(path.join("pids.current"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let raw_limit = std::fs::read_to_string(path.join("pids.max")).ok()?;
    let limit = if raw_limit.trim() == "max" {
        None
    } else {
        Some(raw_limit.trim().parse().ok()?)
    };
    Some((Some(current), limit))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_groups_do_not_hide_parent_pressure() {
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("child");
        std::fs::create_dir(&child).unwrap();
        std::fs::write(dir.path().join("pids.current"), "450").unwrap();
        std::fs::write(dir.path().join("pids.max"), "512").unwrap();
        std::fs::write(child.join("pids.current"), "1").unwrap();
        std::fs::write(child.join("pids.max"), "32").unwrap();
        let paths = || [child.clone(), dir.path().to_path_buf()];
        assert_eq!(task_accounting(paths()), (Some(450), Some(512)));
        std::fs::write(child.join("pids.current"), "32").unwrap();
        assert_eq!(task_accounting(paths()), (Some(32), Some(32)));
        std::fs::write(child.join("pids.max"), "max").unwrap();
        assert_eq!(task_accounting(paths()), (Some(450), Some(512)));
    }
    #[test]
    fn pids_include_threads_and_warn_before_exhaustion() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pids.current"), "410\n").unwrap();
        std::fs::write(dir.path().join("pids.max"), "512\n").unwrap();
        let (current, limit) = read_pids(dir.path()).unwrap();
        assert_eq!(pressure(current, limit), "warning");
        assert_eq!(pressure(Some(512), limit), "unhealthy");
        assert_eq!(pressure(Some(25), limit), "healthy");
        assert_eq!(pressure(None, None), "unknown");
        std::fs::write(dir.path().join("pids.max"), "max\n").unwrap();
        assert_eq!(read_pids(dir.path()).unwrap(), (Some(410), None));
        let live = ProcessHealth::sample();
        assert!(live.processes > 0 && live.threads >= live.own_threads && live.own_threads > 0);
    }
}
