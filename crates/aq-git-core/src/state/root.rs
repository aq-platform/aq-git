use super::journal::PendingImportIndex;
use crate::{Error, Result};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};
/// Deterministic durability fault injection for crash-ordering verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteFault {
    BeforeRename,
    AfterRename,
}
#[derive(Clone)]
pub struct StateRoot {
    pub(crate) inner: Arc<Inner>,
}
pub(crate) struct Inner {
    pub path: PathBuf,
    pub _lock: File,
    pub directory: File,
    pub mutex: Mutex<()>,
    pub pending_imports: OnceLock<PendingImportIndex>,
    pub fault: Mutex<Option<(usize, WriteFault)>>,
    pub owner_pid: u32,
    pub unlock_on_drop: AtomicBool,
}
impl Drop for Inner {
    fn drop(&mut self) {
        if self.unlock_on_drop.load(Ordering::Acquire) && std::process::id() == self.owner_pid {
            // Release the open-file-description flock before closing `_lock` so a
            // sibling thread's transient fork-to-exec child holding an O_CLOEXEC
            // duplicate descriptor cannot keep ownership alive after drop.
            loop {
                if unsafe { libc::flock(self._lock.as_raw_fd(), libc::LOCK_UN) } == 0
                    || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
                {
                    break;
                }
            }
        }
    }
}
fn io(e: std::io::Error) -> Error {
    Error::new(
        if e.kind() == std::io::ErrorKind::NotFound {
            "state_not_found"
        } else {
            "io_error"
        },
        e.to_string(),
    )
}
impl StateRoot {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let root = Self::open_for_recovery(path)?;
        if root.active_incarnation()?.is_some() {
            return Err(Error::new(
                "recovery_blocked",
                "previous owner incarnation has no cleanup evidence",
            ));
        }
        Ok(root)
    }
    pub fn open_for_recovery(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        use std::os::fd::FromRawFd;
        let directory = secure_dirs(path)?;
        let name = std::ffi::CString::new("owner.lock").unwrap();
        let fd = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(io(std::io::Error::last_os_error()));
        }
        let lock = unsafe { File::from_raw_fd(fd) };
        if !lock.metadata().map_err(io)?.is_file() {
            return Err(Error::new(
                "invalid_path",
                "owner lock must be a regular file",
            ));
        }
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(Error::new(
                "state_busy",
                "state root is owned; use --socket",
            ));
        }
        let root = Self {
            inner: Arc::new(Inner {
                path: fs::canonicalize(path).map_err(io)?,
                directory,
                _lock: lock,
                mutex: Mutex::new(()),
                pending_imports: OnceLock::new(),
                fault: Mutex::new(None),
                owner_pid: std::process::id(),
                unlock_on_drop: AtomicBool::new(true),
            }),
        };
        match root.read_json::<serde_json::Value>("format.json")? {
            Some(v) if v["format_version"] != 1 => {
                return Err(Error::new("state_incompatible", "unsupported state format"));
            }
            None => {
                if fs::read_dir(root.path())
                    .map_err(io)?
                    .any(|entry| entry.map(|e| e.file_name() != "owner.lock").unwrap_or(true))
                {
                    return Err(Error::new(
                        "state_corrupt",
                        "state format missing from nonempty state root",
                    ));
                }
                root.write_json("format.json",&serde_json::json!({"format_version":1,"installation_id":uuid::Uuid::new_v4().to_string(),"created_at":chrono::Utc::now().to_rfc3339()}))?
            }
            _ => {}
        }
        Ok(root)
    }
    pub fn path(&self) -> &Path {
        &self.inner.path
    }
    /// Keep the owner lock bound to open-file-description closure instead of
    /// unlocking on drop. Call before forking a child that intentionally shares
    /// lock ownership with its parent (such as the CLI guard/engine pair).
    pub fn retain_lock_across_fork(&self) {
        self.inner.unlock_on_drop.store(false, Ordering::Release);
    }
    fn parent_fd(&self, relative: &Path, create: bool) -> Result<(File, std::ffi::CString)> {
        let components: Vec<_> = relative.components().collect();
        if components.is_empty()
            || components
                .iter()
                .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(Error::new(
                "invalid_path",
                "relative metadata path required",
            ).details(serde_json::json!({"origin":"state_parent_fd","absolute":relative.is_absolute(),"component_count":components.len()})));
        }
        let mut directory = self.inner.directory.try_clone().map_err(io)?;
        use std::os::unix::ffi::OsStrExt;
        for component in &components[..components.len() - 1] {
            let name = std::ffi::CString::new(component.as_os_str().as_bytes())
                .map_err(|_| Error::new("invalid_path", "NUL in path"))?;
            directory = child_directory(&directory, &name, create)?;
        }
        let name = std::ffi::CString::new(components.last().unwrap().as_os_str().as_bytes())
            .map_err(|_| Error::new("invalid_path", "NUL in path"))?;
        Ok((directory, name))
    }
    /// Create metadata directories without following symlinks. The returned path is for trusted managed Git operations.
    pub fn create_dir(&self, relative: impl AsRef<Path>) -> Result<PathBuf> {
        let relative = relative.as_ref();
        let probe = relative.join(".aq-directory-probe");
        let (directory, _) = self.parent_fd(&probe, true)?;
        directory.sync_all().map_err(io)?;
        Ok(self.path().join(relative))
    }
    pub(crate) fn open_lfs_object(&self, relative: &Path) -> Result<File> {
        let (parent, name) = self.parent_fd(relative, false).map_err(|error| {
            if error.code == "state_not_found" {
                crate::lfs::hydration::object_open_error(std::io::ErrorKind::NotFound.into())
            } else {
                error
            }
        })?;
        open_readonly_at(&parent, &name, libc::O_NONBLOCK)
            .map_err(crate::lfs::hydration::object_open_error)
    }

    pub fn read_json<T: DeserializeOwned>(&self, relative: impl AsRef<Path>) -> Result<Option<T>> {
        let open = || {
            let (parent, name) = self.parent_fd(relative.as_ref(), false)?;
            open_readonly_at(&parent, &name, libc::O_NONBLOCK).map_err(io)
        };
        let file = match open() {
            Ok(file) => file,
            Err(error) if error.code == "state_not_found" => return Ok(None),
            Err(error) => return Err(error),
        };
        if !file.metadata().map_err(io)?.is_file() {
            return Err(Error::new(
                "state_corrupt",
                "metadata record must be a regular file",
            ));
        }
        let mut bytes = Vec::new();
        file.take(64 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(io)?;
        if bytes.len() > 64 * 1024 * 1024 {
            return Err(Error::new(
                "limit_exceeded",
                "metadata record exceeds 64 MiB",
            ));
        }
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| Error::new("state_corrupt", e.to_string()))
    }
    pub fn inject_write_failure_once(&self, point: WriteFault) {
        *self.inner.fault.lock().unwrap() = Some((0, point));
    }
    pub fn inject_write_failure_after(&self, successful_writes: usize, point: WriteFault) {
        *self.inner.fault.lock().unwrap() = Some((successful_writes, point));
    }
    fn write_fault(&self, point: WriteFault) -> Result<()> {
        let mut fault = self.inner.fault.lock().unwrap();
        if let Some((remaining, scheduled)) = fault.as_mut()
            && *scheduled == point
        {
            if *remaining > 0 {
                *remaining -= 1;
                return Ok(());
            }
            *fault = None;
            return Err(Error::new("io_error", "injected durability failure"));
        }
        Ok(())
    }
    pub fn write_json(&self, relative: impl AsRef<Path>, value: &impl Serialize) -> Result<()> {
        let data =
            serde_json::to_vec(value).map_err(|e| Error::new("state_encode", e.to_string()))?;
        self.write_bytes(relative, &data)
    }
    pub fn write_bytes(&self, relative: impl AsRef<Path>, data: &[u8]) -> Result<()> {
        use std::os::fd::FromRawFd;
        let (parent, name) = self.parent_fd(relative.as_ref(), true)?;
        let temp = std::ffi::CString::new(format!(".{}.tmp", uuid::Uuid::new_v4())).unwrap();
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                temp.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(io(std::io::Error::last_os_error()));
        }
        let result = (|| {
            let mut f = unsafe { File::from_raw_fd(fd) };
            f.write_all(data).map_err(io)?;
            f.sync_all().map_err(io)?;
            self.write_fault(WriteFault::BeforeRename)?;
            if unsafe {
                libc::renameat(
                    parent.as_raw_fd(),
                    temp.as_ptr(),
                    parent.as_raw_fd(),
                    name.as_ptr(),
                )
            } < 0
            {
                return Err(io(std::io::Error::last_os_error()));
            }
            self.write_fault(WriteFault::AfterRename)?;
            parent.sync_all().map_err(io)
        })();
        if result.is_err() {
            unsafe {
                libc::unlinkat(parent.as_raw_fd(), temp.as_ptr(), 0);
            }
        }
        result
    }
    pub fn active_incarnation(&self) -> Result<Option<String>> {
        let Some(v) = self.read_json::<serde_json::Value>("incarnation.json")? else {
            return Ok(None);
        };
        if v["version"].as_u64() != Some(1) {
            return Err(Error::new(
                "state_incompatible",
                "unsupported incarnation format",
            ));
        }
        let active = v["active"]
            .as_bool()
            .ok_or_else(|| Error::new("state_corrupt", "incarnation missing lifecycle"))?;
        let id = v["id"]
            .as_str()
            .ok_or_else(|| Error::new("state_corrupt", "incarnation missing ID"))?;
        Ok(active.then(|| id.to_owned()))
    }
    pub fn mark_active(&self, id: &str) -> Result<()> {
        super::journal::safe_id(id)?;
        if self.active_incarnation()?.is_some() {
            return Err(Error::new(
                "recovery_blocked",
                "cannot replace an active incarnation",
            ));
        }
        self.write_json("incarnation.json",&serde_json::json!({"version":1,"id":id,"active":true,"guard_pid":std::process::id(),"boot_id":fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default(),"started_at":chrono::Utc::now().to_rfc3339()}))
    }
    /// Start a new incarnation while holding the state root's exclusive owner lock.
    ///
    /// The lock is released by the OS when its holder dies, so holding it proves the
    /// incarnation still marked active has stopped. In that case record the recovery
    /// with both incarnation IDs and fence-clear the old one, as `recovery.clear-fence`
    /// would. Returns the recovered incarnation ID, if there was one.
    pub fn start_incarnation(&self, id: &str) -> Result<Option<String>> {
        super::journal::safe_id(id)?;
        let previous = self.active_incarnation()?;
        if let Some(previous) = &previous {
            let operation_id = uuid::Uuid::new_v4().to_string();
            let record = self.begin_operation(
                &operation_id,
                &serde_json::json!({"operation":"recovery.owner-lock-clear-fence","params":{"cleared_incarnation":previous,"new_incarnation":id}}),
            )?;
            self.mark_clean(previous)?;
            self.complete_operation(
                &operation_id,
                record.generation,
                serde_json::json!({"cleared_incarnation":previous,"new_incarnation":id,"evidence":"owner lock acquired; previous incarnation is not running","local_cleanup_attested":false,"remote_effects_resolved":false}),
            )?;
        }
        self.mark_active(id)?;
        Ok(previous)
    }
    pub fn mark_clean(&self, id: &str) -> Result<()> {
        if self.active_incarnation()?.as_deref() != Some(id) {
            return Err(Error::new(
                "incarnation_conflict",
                "incarnation does not match",
            ));
        }
        self.write_json(
            "incarnation.json",
            &serde_json::json!({"version":1,"id":id,"active":false,"cleaned_at":chrono::Utc::now().to_rfc3339()}),
        )
    }
}
fn open_readonly_at(
    parent: &File,
    name: &std::ffi::CStr,
    extra_flags: i32,
) -> std::io::Result<File> {
    use std::os::fd::FromRawFd;
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | extra_flags;
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn child_directory(parent: &File, name: &std::ffi::CStr, create: bool) -> Result<File> {
    let open = || open_readonly_at(parent, name, libc::O_DIRECTORY);
    match open() {
        Err(error) if create && error.kind() == std::io::ErrorKind::NotFound => {}
        result => return result.map_err(io),
    }
    if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(io(error));
        }
    }
    parent.sync_all().map_err(io)?;
    open().map_err(io)
}

fn secure_dirs(path: &Path) -> Result<File> {
    use std::os::unix::ffi::OsStrExt;
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_err(io)?.join(path)
    };
    let mut directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open("/")
        .map_err(io)?;
    for component in absolute.components() {
        let Component::Normal(part) = component else {
            if matches!(component, Component::RootDir | Component::CurDir) {
                continue;
            }
            return Err(Error::new("invalid_path", "parent traversal forbidden"));
        };
        let name = std::ffi::CString::new(part.as_bytes())
            .map_err(|_| Error::new("invalid_path", "NUL in path"))?;
        directory = child_directory(&directory, &name, true)?;
    }
    Ok(directory)
}
