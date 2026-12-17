use super::{
    Path, Sha256,
    hydration::{check_deadline, corrupt, object_path, verify},
};
use crate::{Error, RepositoryService, Result, operations, state::StateRoot};
use sha2::Digest;
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::PathBuf,
};

pub(crate) fn unavailable(error: &Error) -> bool {
    matches!(
        error.code.as_str(),
        "lfs_object_unavailable" | "lfs_object_corrupt"
    )
}

pub(crate) fn object_dir(repo: &str) -> PathBuf {
    PathBuf::from(format!("repositories/{repo}/objects.git/lfs/objects"))
}

pub(crate) fn staging_dir(repo: &str, operation: &str) -> PathBuf {
    PathBuf::from(format!("repositories/{repo}/lfs-staged/{operation}"))
}

pub(crate) fn open(root: &StateRoot, directory: &Path, digest: &str, size: u64) -> Result<File> {
    let file = root.open_lfs_object(&directory.join(object_path(digest)))?;
    verify(file, size, digest)
}

pub(crate) fn open_durable(
    root: &StateRoot,
    directory: &Path,
    digest: &str,
    size: u64,
) -> Result<File> {
    let file = open(root, directory, digest, size)?;
    // A previous writer may have been interrupted after rename but before
    // acknowledging the directory sync. Harden reused bytes before pinning.
    file.sync_all()?;
    root.create_dir(directory.join(object_path(digest).parent().unwrap()))?;
    Ok(file)
}

pub(crate) fn verify_upload(input: &mut dyn Read, digest: &str, size: u64) -> Result<()> {
    copy_verified(input, &mut std::io::sink(), digest, size)
}

/// Installs under repository mutation coordination. Existing readers keep their
/// verified file descriptor when a damaged inode is replaced.
pub(crate) fn install(
    service: &RepositoryService,
    directory: &Path,
    digest: &str,
    size: u64,
    input: &mut dyn Read,
) -> Result<()> {
    // Replays still check every submitted byte. They need no additional
    // disk space when the installed object verifies.
    match open_durable(&service.root, directory, digest, size) {
        Ok(_) => return verify_upload(input, digest, size),
        Err(error) if unavailable(&error) => {}
        Err(error) => return Err(error),
    }
    let limits = service.artifact_limits()?;
    if size > limits.max_expanded_bytes {
        return Err(Error::new(
            "limit_exceeded",
            "LFS object exceeds the artifact byte limit",
        ));
    }
    let scratch = service.root.create_dir("lfs-upload-tmp")?;
    crate::artifact::reserve(&scratch, size, limits.disk_reserve_bytes)?;
    let mut temporary = tempfile::NamedTempFile::new_in(scratch)?;
    copy_verified(input, &mut temporary, digest, size)?;
    temporary.as_file().sync_all()?;
    let relative = directory.join(object_path(digest));
    let destination = service.root.create_dir(relative.parent().unwrap())?;
    temporary
        .persist(destination.join(digest))
        .map_err(|e| e.error)?;
    operations::sync_dir(&destination)
}

fn copy_verified(
    input: &mut dyn Read,
    output: &mut dyn Write,
    digest: &str,
    size: u64,
) -> Result<()> {
    let mut sha256 = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let mut remaining = size;
    while remaining > 0 {
        check_deadline()?;
        let length = remaining.min(buffer.len() as u64) as usize;
        let count = input.read(&mut buffer[..length])?;
        if count == 0 {
            return Err(corrupt());
        }
        output.write_all(&buffer[..count])?;
        sha256.update(&buffer[..count]);
        remaining -= count as u64;
    }
    check_deadline()?;
    if input.read(&mut buffer[..1])? != 0 || hex::encode(sha256.finalize()) != digest {
        return Err(corrupt());
    }

    Ok(())
}

pub(crate) fn recover_uploads(root: &StateRoot) -> Result<()> {
    let scratch = root.path().join("lfs-upload-tmp");
    if scratch.symlink_metadata().is_ok() {
        operations::checked_directory(&scratch)?;
        fs::remove_dir_all(&scratch)?;
        operations::sync_dir(root.path())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lfs_store_streams_with_exact_digest_and_survives_restart_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let directory = Path::new("verified");
        let data: Vec<_> = (0_u8..=255).collect::<Vec<_>>().repeat(4096);
        let sha256 = hex::encode(Sha256::digest(&data));
        let size = data.len() as u64;
        let path = root.path().join(directory).join(object_path(&sha256));
        let service = RepositoryService::open(root.path()).unwrap();
        let mut corrupt_bytes = data.clone();
        corrupt_bytes[0] = 1;
        let mut long = data.clone();
        long.push(1);
        for invalid in [&data[..data.len() - 1], &long, &corrupt_bytes] {
            assert_eq!(
                install(&service, directory, &sha256, size, &mut &invalid[..])
                    .unwrap_err()
                    .code,
                "lfs_object_corrupt"
            );
            assert!(!path.exists());
        }
        // A request interrupted after partial input cannot install any bytes.
        let mut interrupted = (&data[..65536]).chain(Interrupted);
        assert!(install(&service, directory, &sha256, size, &mut interrupted).is_err());
        assert!(!path.exists());

        install(&service, directory, &sha256, size, &mut &data[..]).unwrap();
        let ino = {
            use std::os::unix::fs::MetadataExt;
            path.metadata().unwrap().ino()
        };
        install(&service, directory, &sha256, size, &mut &data[..]).unwrap();
        assert_eq!(ino, {
            use std::os::unix::fs::MetadataExt;
            path.metadata().unwrap().ino()
        });
        assert!(install(&service, directory, &sha256, size, &mut &corrupt_bytes[..]).is_err());

        let mut verified = open(&service.root, directory, &sha256, size).unwrap();
        let mut output = Vec::new();
        verified.read_to_end(&mut output).unwrap();
        assert_eq!(output, data);
        fs::write(&path, &corrupt_bytes).unwrap();
        assert_eq!(
            open(&service.root, directory, &sha256, size)
                .unwrap_err()
                .code,
            "lfs_object_corrupt"
        );
        install(&service, directory, &sha256, size, &mut &data[..]).unwrap();

        let scratch = root.path().join("lfs-upload-tmp");
        fs::write(scratch.join("interrupted"), b"partial").unwrap();
        drop(service);
        let restarted = RepositoryService::open(root.path()).unwrap();
        assert!(!scratch.exists());
        assert!(open(&restarted.root, directory, &sha256, size).is_ok());
    }

    struct Interrupted;
    impl Read for Interrupted {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
    }
}
