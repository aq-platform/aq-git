use super::*;
use crate::git::credentials::RemoteAuth;
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt};

const PUSH_BATCH_SIZE: usize = 128;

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

    fn prepare_lfs_sandbox(
        &self,
        sandbox: &Path,
        pool: &Path,
        remote: &str,
        commit: &str,
        auth: &RemoteAuth,
        fetch_selection: Option<&[u8]>,
    ) -> Result<(PathBuf, PathBuf)> {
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
        if let Some(selection) = fetch_selection {
            fs::write(view.join("selection"), selection)?;
        }
        fs::write(
            view.join("config"),
            "[core]\n repositoryformatversion = 0\n bare = true\n hooksPath = /dev/null\n attributesFile = /dev/null\n[credential]\n helper =\n[lfs]\n basicTransfersOnly = true\n locksverify = false\n[lfs \"transfer\"]\n maxretries = 1\n[protocol]\n allow = never\n",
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
        // pinned client. For fetch, ls-tree accepts the selected exact commit only.
        let command = bin.join("git");
        // The bound credential cannot change during one run. After the client
        // rejects it once, refuse further fills so an upstream 401 fails fast
        // instead of resending the same credential until the deadline.
        let rejected = sandbox.join("credential-rejected");
        let rejected = rejected.to_str().ok_or_else(|| {
            Error::new(
                "invalid_configuration",
                "Git LFS requires a UTF-8 sandbox path",
            )
        })?;
        let ls_tree_arm = if fetch_selection.is_some() {
            format!(
                r#"    ls-tree)
        [ "$#" = 6 ] && [ "$2" = -r ] && [ "$3" = -l ] &&
            [ "$4" = -z ] && [ "$5" = --full-tree ] && [ "$6" = '{commit}' ] || exit 1
        exec /bin/cat selection
        ;;
"#
            )
        } else {
            String::new()
        };
        fs::write(
            &command,
            format!(
                r#"#!/bin/sh
git='{}'
while [ "$1" = -c ]; do
    case "$2" in filter.lfs.*) shift 2;; *) exit 1;; esac
done
case "$1" in
{ls_tree_arm}    credential)
        case "$2" in
            reject) : > '{rejected}'; exit 0;;
            fill) [ -e '{rejected}' ] && exit 1;;
        esac
        exec "$git" "$@"
        ;;
    version|--version|rev-parse|config|symbolic-ref|show|remote)
        exec "$git" "$@"
        ;;
    *) exit 1;;
esac
"#,
                git.replace('\'', "'\\''"),
                rejected = rejected.replace('\'', "'\\''"),
            ),
        )?;
        fs::set_permissions(&command, fs::Permissions::from_mode(0o700))?;
        Ok((view, bin))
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
        let (view, bin) =
            self.prepare_lfs_sandbox(sandbox, pool, remote, commit, auth, Some(selection))?;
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
            || diagnostic.contains("credential fill")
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

    /// Uploads and confirms the exact required Git LFS objects against the bound
    /// destination using the official `git-lfs push --object-id` client.
    /// Callers must verify every object locally in `pool/lfs/objects` first.
    pub(crate) fn push_lfs(
        &self,
        sandbox: &Path,
        pool: &Path,
        remote: &str,
        commit: &str,
        auth: &RemoteAuth,
        transfer: (&BTreeMap<String, u64>, Duration),
    ) -> Result<()> {
        let (objects, timeout) = transfer;
        if objects.is_empty() {
            return Ok(());
        }
        let parser = self.lfs_client()?;
        self.ensure_executable_unchanged()?;
        let (view, bin) = self.prepare_lfs_sandbox(sandbox, pool, remote, commit, auth, None)?;
        let pool_objects = pool.join("lfs/objects");
        let view_objects = view.join("lfs/objects");
        let mut total_bytes = 0_u64;
        for (oid, &size) in objects {
            let bucket = Path::new(&oid[..2]).join(&oid[2..4]);
            let dst_dir = view_objects.join(&bucket);
            fs::create_dir_all(&dst_dir)?;
            let src = pool_objects.join(&bucket).join(oid);
            fs::hard_link(&src, dst_dir.join(oid))?;
            total_bytes = total_bytes.saturating_add(size);
        }
        let oids: Vec<&str> = objects.keys().map(String::as_str).collect();
        for chunk in oids.chunks(PUSH_BATCH_SIZE) {
            let mut args = Vec::with_capacity(3 + chunk.len());
            args.push("push");
            args.push("--object-id");
            args.push("aq-bound");
            args.extend(chunk.iter().copied());
            let output = parser.run_internal(
                &view,
                &args,
                RunOptions {
                    remote_auth: Some(auth),
                    executable_path: Some(&bin),
                    disk_budget: Some((&view, total_bytes.saturating_add(16 * 1024 * 1024))),
                    ..RunOptions::new(timeout)
                },
            )?;
            if !output.status.success() {
                return Err(classify_push_error(&output.stderr));
            }
        }
        Ok(())
    }
}

fn classify_push_error(stderr: &[u8]) -> Error {
    // Diagnostics are classified into fixed error codes and never returned or logged.
    let diagnostic = without_urls(&String::from_utf8_lossy(stderr).to_ascii_lowercase());
    let (code, message) = if diagnostic.contains("expected oid")
        || diagnostic.contains("size mismatch")
        || diagnostic.contains("does not match")
<<<<<<< HEAD
        || contains_status(&diagnostic, "422")
=======
        || has_status(&diagnostic, "422")
>>>>>>> refs/remotes/central/main
    {
        (
            "lfs_object_corrupt",
            "Uploaded Git LFS object failed verification",
        )
    } else if diagnostic.contains("authorization error")
        || diagnostic.contains("authentication required")
        || diagnostic.contains("could not read username")
        || diagnostic.contains("could not read password")
        || diagnostic.contains("credential fill")
        || diagnostic.contains("access denied")
        || diagnostic.contains("forbidden")
<<<<<<< HEAD
        || contains_status(&diagnostic, "401")
        || contains_status(&diagnostic, "403")
=======
        || has_status(&diagnostic, "401")
        || has_status(&diagnostic, "403")
>>>>>>> refs/remotes/central/main
    {
        (
            "lfs_remote_denied",
            "The upstream Git LFS service denied object upload",
        )
    } else {
        (
            "lfs_object_unavailable",
            "The official client could not upload or confirm the required Git LFS objects",
        )
    };
    Error::new(code, message)
}

<<<<<<< HEAD
/// Matches an HTTP status code only as a standalone token, so digits inside the signed
/// URLs, expiry stamps, ports and object IDs that git-lfs echoes never select a class.
fn contains_status(diagnostic: &str, status: &str) -> bool {
    diagnostic.match_indices(status).any(|(start, _)| {
        let bytes = diagnostic.as_bytes();
        let before = start.checked_sub(1).map(|i| bytes[i]);
        let after = bytes.get(start + status.len()).copied();
        !before.is_some_and(|b| b.is_ascii_alphanumeric())
            && !after.is_some_and(|b| b.is_ascii_alphanumeric())
    })
=======
/// Drops every word that contains a URL. Transfer failures quote the signed
/// action URL, whose port, expiry and signature carry arbitrary digits.
fn without_urls(diagnostic: &str) -> String {
    diagnostic
        .lines()
        .map(|line| {
            line.split(' ')
                .filter(|word| !word.contains("://"))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Matches an HTTP status only as a whole token, such as `[403]` or `HTTP 401`,
/// never as digits inside a port, address, timestamp or object ID.
fn has_status(diagnostic: &str, status: &str) -> bool {
    diagnostic
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| token == status)
>>>>>>> refs/remotes/central/main
}

#[cfg(test)]
mod tests {
<<<<<<< HEAD
    use super::classify_push_error;

    #[test]
    fn push_error_status_codes_ignore_digits_inside_urls_and_oids() {
        let code = |stderr: &str| classify_push_error(stderr.as_bytes()).code;
        let pipe = "lfs: put \"https://127.0.0.1:4220/objects/a4031b?op=upload&expires=1797554035&signature=e4220f\": write tcp 127.0.0.1:39636->127.0.0.1:4220: write: broken pipe";
        assert_eq!(code(pipe), "lfs_object_unavailable");
        assert_eq!(
            code("[1b9c] fixture upload denied: [403] fixture upload denied"),
            "lfs_remote_denied"
        );
        assert_eq!(code("http: 401 unauthorized"), "lfs_remote_denied");
        assert_eq!(code("verify failed: [422] rejected"), "lfs_object_corrupt");
=======
    use super::*;

    fn code(stderr: &str) -> String {
        classify_push_error(stderr.as_bytes()).code
    }

    #[test]
    fn push_transport_failures_ignore_status_like_digits_in_urls_and_addresses() {
        let oid = "1b9c85b5c8df1a268097a1025205d65da5b1c0511bb8d8a5c0d4df0a0405c926";
        // Port, expiry, signature and client address each contain 401, 403 or 422.
        let url = format!(
            "https://127.0.0.1:40321/objects/{oid}?op=upload&expires=1797540342&signature=ab403cd4010422ef"
        );
        for stderr in [
            format!("LFS: Put \"{url}\": use of closed network connection\n"),
            format!(
                "LFS: Put \"{url}\": write tcp 127.0.0.1:40311->127.0.0.1:42234: write: broken pipe\n"
            ),
            format!("LFS: Put {url}: EOF\n"),
        ] {
            assert_eq!(code(&stderr), "lfs_object_unavailable", "{stderr}");
        }
    }

    #[test]
    fn push_denials_and_verification_failures_keep_their_classification() {
        let url = "https://127.0.0.1:35303/objects/ab?op=upload&expires=1&signature=cd";
        for stderr in [
            format!("LFS: Authorization error: {url}\nCheck that you have proper access"),
            "[1b9c] fixture upload denied: [403] fixture upload denied\n".to_owned(),
            "[1b9c] unauthorized: [401] denied\n".to_owned(),
            "fatal: could not read Username for 'https://127.0.0.1:1/batch'\n".to_owned(),
            "`git credential fill` error: exit status 1\n".to_owned(),
        ] {
            assert_eq!(code(&stderr), "lfs_remote_denied", "{stderr}");
        }
        assert_eq!(
            code(&format!("LFS: Put \"{url}\": [422] unprocessable\n")),
            "lfs_object_corrupt"
        );
        assert_eq!(
            code("Uploaded object size mismatch\n"),
            "lfs_object_corrupt"
        );
>>>>>>> refs/remotes/central/main
    }
}
