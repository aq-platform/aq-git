use super::*;
use crate::git::credentials::RemoteAuth;
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt};

impl GitRunner {
    pub fn probe_lfs_clients(&self) -> Result<Value> {
        let parser = self.lfs_client()?;
        let git = Self::version(self, "--version", "git version ")?;
        let lfs = Self::version(parser, "version", "git-lfs/")?;
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1\n",
            "a".repeat(64)
        );
        if !self.check_lfs_pointer(pointer.as_bytes())? {
            return Err(Error::new(
                "lfs_client_unavailable",
                "Git LFS failed the strict pointer probe",
            ));
        }
        Ok(json!({"git_version":git,"git_lfs_version":lfs,"strict_pointer":true}))
    }

    fn version(runner: &Self, arg: &str, prefix: &str) -> Result<String> {
        let output = runner.run_bounded(Path::new("/"), &[arg.into()], 1024)?;
        let version = String::from_utf8_lossy(&output.stdout);
        let version = version.trim();
        if !output.status.success()
            || !version.starts_with(prefix)
            || !version.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
        {
            return Err(Error::new(
                "lfs_client_unavailable",
                "Configured client failed its version probe",
            ));
        }
        Ok(version.into())
    }

    /// Runs Git LFS with a private Git configuration and a tree listing restricted
    /// to approved pointer blobs. The official fetch scanner otherwise tries any
    /// pointer-shaped blob, irrespective of the commit's effective attributes.
    pub(crate) fn fetch_lfs(
        &self,
        sandbox: &Path,
        pool: &Path,
        remote: &str,
        commit: &str,
        auth: &RemoteAuth,
        transfer: (&[u8], u64),
    ) -> Result<()> {
        let (selection, bytes) = transfer;
        let parser = self.lfs_client()?;
        self.ensure_executable_unchanged()?;
        let view = sandbox.join("view.git");
        let bin = sandbox.join("bin");
        fs::create_dir(&bin)?;
        fs::create_dir_all(view.join("objects/info"))?;
        fs::create_dir(view.join("refs"))?;
        fs::create_dir(view.join("lfs"))?;
        // The client falls back to stderr when it cannot write a panic log.
        // The runner keeps both its output streams private and returns fixed errors.
        fs::File::create(view.join("lfs/logs"))?;
        fs::write(view.join("HEAD"), format!("{commit}\n"))?;
        // Git LFS also looks for media next to alternates. An alias to the
        // Git object directory keeps a corrupt custody file out of that search.
        let alias = sandbox.join("git-objects");
        std::os::unix::fs::symlink(pool.join("objects"), &alias)?;
        let mut alternates = alias.into_os_string().into_encoded_bytes();
        if alternates.contains(&b'\n') {
            return Err(Error::new(
                "invalid_configuration",
                "Git LFS requires a pool path without newlines",
            ));
        }
        alternates.push(b'\n');
        fs::write(view.join("objects/info/alternates"), alternates)?;
        fs::write(view.join("selection"), selection)?;
        fs::write(
            view.join("config"),
            "[core]\n repositoryformatversion = 0\n bare = true\n hooksPath = /dev/null\n attributesFile = /dev/null\n[credential]\n helper =\n[lfs]\n basicTransfersOnly = true\n[lfs \"transfer\"]\n maxretries = 1\n[protocol]\n allow = never\n",
        )?;
        for (key, value) in std::iter::once(("remote.aq-bound.url", remote)).chain(
            auth.config()
                .iter()
                .filter_map(|setting| setting.split_once('=')),
        ) {
            let output = self.run(
                &view,
                &[
                    "config".into(),
                    "--local".into(),
                    "--add".into(),
                    key.into(),
                    value.into(),
                ],
            )?;
            if !output.status.success() {
                return Err(Error::new(
                    "lfs_client_unavailable",
                    "Could not configure the isolated Git LFS repository",
                ));
            }
        }
        let git = self.git.to_str().ok_or_else(|| {
            Error::new(
                "invalid_configuration",
                "Git executable path must be UTF-8 for Git LFS",
            )
        })?;
        // Git LFS invokes Git by basename. Delegate only the commands used by the
        // pinned fetch client. ls-tree accepts the selected exact commit only.
        let command = bin.join("git");
        fs::write(
            &command,
            format!(
                r#"#!/bin/sh
git='{}'
while [ "$1" = -c ]; do
    case "$2" in filter.lfs.*) shift 2;; *) exit 1;; esac
done
case "$1" in
    ls-tree)
        [ "$#" = 6 ] && [ "$2" = -r ] && [ "$3" = -l ] &&
            [ "$4" = -z ] && [ "$5" = --full-tree ] && [ "$6" = '{}' ] || exit 1
        exec /bin/cat selection
        ;;
    version|--version|rev-parse|config|credential|symbolic-ref|show|remote)
        exec "$git" "$@"
        ;;
    *) exit 1;;
esac
"#,
                git.replace('\'', "'\\''"),
                commit
            ),
        )?;
        fs::set_permissions(&command, fs::Permissions::from_mode(0o700))?;
        let output = parser.run_internal(
            &view,
            &["fetch", "aq-bound", commit],
            RunOptions {
                remote_auth: Some(auth),
                executable_path: Some(&bin),
                // Include space for metadata and incomplete transfer files.
                disk_budget: Some((&view, bytes.saturating_add(16 * 1024 * 1024))),
                ..RunOptions::new(self.limits.timeout)
            },
        )?;
        if output.status.success() {
            return Ok(());
        }
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        let (code, message) = if diagnostic.contains("expected OID") {
            (
                "lfs_object_corrupt",
                "Downloaded Git LFS bytes failed verification",
            )
        } else if diagnostic.contains("Authorization error")
            || diagnostic.contains("Authentication required")
            || diagnostic.contains("could not read Username")
        {
            (
                "lfs_remote_denied",
                "The upstream Git LFS service denied access",
            )
        } else {
            (
                "lfs_object_unavailable",
                "The official client could not fetch the authorized Git LFS objects",
            )
        };
        Err(Error::new(code, message))
    }
}
