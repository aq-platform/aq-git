//! Administrator-owned, file-backed credentials. Never serialize credential material.
use super::GitOutput;
use crate::{Error, Result, repository::Binding, state::StateRoot};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Profile {
    SshDeployKey {
        remote_url: String,
        private_key_path: PathBuf,
        known_hosts_path: PathBuf,
    },
    HttpsToken {
        remote_url: String,
        token_path: PathBuf,
    },
}

pub(crate) struct RemoteAuth {
    ssh_command: Option<String>,
    https_token: Option<Arc<File>>,
    config: Vec<String>,
    material: Vec<u8>,
}
fn invalid() -> Error {
    Error::new(
        "invalid_configuration",
        "Remote credential profile is invalid or unavailable",
    )
}
fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
fn path_text(path: &Path) -> Result<&str> {
    let value = path.to_str().ok_or_else(invalid)?;
    if !path.is_absolute() || value.chars().any(char::is_control) {
        return Err(invalid());
    }
    Ok(value)
}
fn validate_permissions(meta: &std::fs::Metadata, secret: bool) -> Result<()> {
    // Secrets must belong to the service identity. Non-secret administrator files
    // (profile configuration, pinned known hosts) may also be root-owned, as is
    // typical for read-only vault or secret mounts.
    let owner_ok = meta.uid() == unsafe { libc::geteuid() } || !secret && meta.uid() == 0;
    let forbidden_mode = if secret { 0o077 } else { 0o022 };
    if !meta.is_file() || !owner_ok {
        return Err(invalid());
    }
    if meta.mode() & forbidden_mode != 0 {
        return Err(invalid());
    }
    Ok(())
}
fn read_file(path: &Path, secret: bool) -> Result<Vec<u8>> {
    path_text(path)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| invalid())?;
    let meta = file.metadata().map_err(|_| invalid())?;
    validate_permissions(&meta, secret)?;
    let mut bytes = Vec::new();
    file.take(1_048_577)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid())?;
    if !(1..=1_048_576).contains(&bytes.len()) {
        return Err(invalid());
    }
    Ok(bytes)
}
fn token_snapshot(token: &[u8]) -> Result<File> {
    let fd = unsafe { libc::memfd_create(c"aq-git-token".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(invalid());
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|_| invalid())?;
    file.write_all(token).map_err(|_| invalid())?;
    file.write_all(b"\n").map_err(|_| invalid())?;
    Ok(file)
}
pub(crate) fn validate_name(value: &serde_json::Value) -> Result<()> {
    if value.is_null() {
        return Ok(());
    }
    let name = value.as_str().ok_or_else(invalid)?;
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b"_.-".contains(&b);
    if !(1..=128).contains(&name.len()) || !name.bytes().all(allowed) {
        return Err(invalid());
    }
    Ok(())
}
/// Where administrator profile configuration lives: either the private state root's
/// `credential_profiles.json` or an explicit operator-selected file (for example a
/// read-only vault mount). The file maps labels to paths and scope only.
pub(crate) fn load_profiles(
    root: &StateRoot,
    external: Option<&Path>,
) -> Result<BTreeMap<String, Profile>> {
    let profiles: BTreeMap<String, Profile> = match external {
        Some(path) => serde_json::from_slice(&read_file(path, false)?).map_err(|_| invalid())?,
        None => root
            .read_json("credential_profiles.json")
            .map_err(|_| invalid())?
            .unwrap_or_default(),
    };
    for label in profiles.keys() {
        validate_name(&serde_json::Value::String(label.clone()))?;
    }
    Ok(profiles)
}
/// Configured labels only; never paths, scope or material.
pub(crate) fn labels(root: &StateRoot, external: Option<&Path>) -> Result<Vec<String>> {
    Ok(load_profiles(root, external)?.into_keys().collect())
}
fn https_scope(url: &str) -> Result<(&str, &str)> {
    let authority = url.strip_prefix("https://").ok_or_else(invalid)?;
    if authority.contains(['?', '#']) {
        return Err(invalid());
    }
    let (host, path) = authority.split_once('/').ok_or_else(invalid)?;
    if path.is_empty() {
        return Err(invalid());
    }
    if host.is_empty() || host.contains('@') {
        return Err(invalid());
    }
    Ok((host, path))
}

fn read_token(token_path: &Path) -> Result<Vec<u8>> {
    let mut bytes = read_file(token_path, true)?;
    // Tokens are one nonempty printable line, with an optional final LF.
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    if !(1..=65_536).contains(&bytes.len()) || !bytes.iter().all(|b| b.is_ascii_graphic()) {
        return Err(invalid());
    }
    Ok(bytes)
}

impl RemoteAuth {
    pub(crate) fn load(
        root: &StateRoot,
        external: Option<&Path>,
        binding: &Binding,
    ) -> Result<Self> {
        let mut auth = Self {
            ssh_command: None,
            https_token: None,
            config: vec!["http.followRedirects=false".into()],
            material: Vec::new(),
        };
        let Some(name) = &binding.credential_profile else {
            if binding
                .remote_url
                .as_deref()
                .is_some_and(|url| url.starts_with("ssh://"))
            {
                return Err(Error::new(
                    "unsupported_feature",
                    "SSH remotes require a named credential profile",
                ));
            }
            return Ok(auth);
        };
        validate_name(&serde_json::Value::String(name.clone()))?;
        if binding.mode != "central" {
            return Err(invalid());
        }
        let profiles = load_profiles(root, external)?;
        let profile = profiles.get(name).ok_or_else(|| {
            Error::new(
                "unsupported_feature",
                "Named credential profile is not configured",
            )
        })?;
        let url = binding.remote_url.as_deref().ok_or_else(invalid)?;
        match profile {
            Profile::SshDeployKey {
                remote_url,
                private_key_path,
                known_hosts_path,
            } => {
                if url != remote_url || !url.starts_with("ssh://") {
                    return Err(invalid());
                }
                auth.use_ssh_key(private_key_path, known_hosts_path)?;
            }
            Profile::HttpsToken {
                remote_url,
                token_path,
            } => {
                if url != remote_url {
                    return Err(invalid());
                }
                let (host, path) = https_scope(url)?;
                auth.use_https_token(token_path, host, path)?;
            }
        }
        Ok(auth)
    }
    fn use_ssh_key(&mut self, private_key_path: &Path, known_hosts_path: &Path) -> Result<()> {
        self.material = read_file(private_key_path, true)?;
        read_file(known_hosts_path, false)?;
        let known_hosts_option = format!(
            "UserKnownHostsFile=\"{}\"",
            path_text(known_hosts_path)?
                .replace('\\', "\\\\")
                .replace('\"', "\\\"")
                .replace('%', "%%")
        );
        self.ssh_command = Some(format!(
            "/usr/bin/ssh -F /dev/null -o BatchMode=yes -o IdentitiesOnly=yes -o IdentityAgent=none -o StrictHostKeyChecking=yes -o GlobalKnownHostsFile=/dev/null -o {} -o PasswordAuthentication=no -o KbdInteractiveAuthentication=no -o UpdateHostKeys=no -i {}",
            quote(&known_hosts_option),
            quote(&path_text(private_key_path)?.replace('%', "%%"))
        ));
        Ok(())
    }
    fn use_https_token(&mut self, token_path: &Path, host: &str, path: &str) -> Result<()> {
        self.material = read_token(token_path)?;
        // Use the same validated bytes for authentication and redaction even if
        // the operator replaces the token file before Git calls its helper.
        let snapshot = token_snapshot(&self.material)?;
        // Git appends get/store/erase. Only get reads the inherited snapshot.
        let helper = format!(
            "!f() {{ [ \"$1\" = get ] || exit 0; protocol= host= path=; while IFS='=' read -r key value; do [ -n \"$key\" ] || break; case \"$key\" in protocol) protocol=$value;; host) host=$value;; path) path=$value;; esac; done; [ \"$protocol\" = https ] && [ \"$host\" = {} ] && [ \"$path\" = {} ] || exit 0; IFS= read -r token < /proc/self/fd/{} || exit 1; printf 'username=x-access-token\\npassword=%s\\n' \"$token\"; }}; f",
            quote(host),
            quote(path),
            snapshot.as_raw_fd()
        );
        self.https_token = Some(Arc::new(snapshot));
        self.config.extend([
            "credential.useHttpPath=true".into(),
            format!("credential.helper={helper}"),
        ]);
        Ok(())
    }
    pub(crate) fn configure(&self, command: &mut Command) {
        // Environment::configure has already cleared all inherited tracing and helpers.
        if let Some(ssh) = &self.ssh_command {
            command
                .env("GIT_SSH_COMMAND", ssh)
                .env("GIT_SSH_VARIANT", "ssh");
        }
        if let Some(token) = &self.https_token {
            let token = Arc::clone(token);
            // Inherit the file only in this child, leaving it close-on-exec
            // for concurrent spawns. The command owns a reference until spawn.
            unsafe {
                command.pre_exec(move || {
                    if libc::fcntl(token.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
    }
    pub(crate) fn arguments(&self, args: &[String]) -> Vec<String> {
        self.config
            .iter()
            .flat_map(|c| ["-c".into(), c.clone()])
            .chain(args.iter().cloned())
            .collect()
    }
    pub(crate) fn finish(&self, mut output: GitOutput) -> Result<GitOutput> {
        let diagnostic = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
        let denied = [
            "permission denied (",
            "authentication failed",
            "host key verification failed",
            "remote host identification has changed",
            "could not read username",
            "could not read password",
            "http basic: access denied",
            "requested url returned error: 401",
            "requested url returned error: 403",
            "repository not found",
        ]
        .iter()
        .any(|text| diagnostic.contains(text));
        if !output.status.success() && denied {
            return Err(Error::new(
                "remote_auth_failed",
                "Remote authentication or host verification failed",
            ));
        }
        // Remote diagnostic text is never part of any response, journal or debug output.
        output.stderr.clear();
        // Defense in depth for a helper/remote that echoes credential material to stdout.
        if !self.material.is_empty() {
            for secret in self
                .material
                .split(|b| *b == b'\n')
                .filter(|s| !s.is_empty())
            {
                let mut start = 0;
                while let Some(offset) = output.stdout[start..]
                    .windows(secret.len())
                    .position(|w| w == secret)
                {
                    let at = start + offset;
                    output
                        .stdout
                        .splice(at..at + secret.len(), b"[REDACTED]".iter().copied());
                    start = at + 10;
                }
            }
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{io::Write, os::unix::fs::PermissionsExt, process::Stdio};

    #[test]
    fn https_helper_is_scoped_get_only_and_not_persistent() {
        let temp = tempfile::tempdir().unwrap();
        let token = temp.path().join("token ' with spaces");
        std::fs::write(&token, "synthetic-token\n").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let root = StateRoot::open(temp.path().join("state")).unwrap();
        root.write_json("credential_profiles.json", &json!({"token":{"kind":"https_token", "remote_url":"https://github.com/org/repo.git", "token_path":token}})).unwrap();
        let binding: Binding = serde_json::from_value(json!({"repository_id":uuid::Uuid::new_v4(),"binding_generation":1,"identity":"fixture","mode":"central","object_format":"sha1","remote_url":"https://github.com/org/repo.git","credential_profile":"token"})).unwrap();
        let auth = RemoteAuth::load(&root, None, &binding).unwrap();
        // Exercise the actual helper via Git's credential protocol, including its
        // config reset and URL matching, without introducing a network dependency.
        let invoke = |operation: &str, input: &[u8], auth: Option<&RemoteAuth>| {
            let args = ["credential".into(), operation.into()];
            let mut command = Command::new(crate::test_git::executable());
            super::super::environment::configure(&mut command);
            if let Some(auth) = auth {
                auth.configure(&mut command);
                command.args(auth.arguments(&args));
            } else {
                command.args(args);
            }
            command
                .current_dir(temp.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let mut child = command.spawn().unwrap();
            child.stdin.take().unwrap().write_all(input).unwrap();
            child.wait_with_output().unwrap()
        };
        let input = b"protocol=https\nhost=github.com\npath=org/repo.git\n\n";
        let replacement = temp.path().join("replacement");
        std::fs::write(&replacement, "renewed-token\n").unwrap();
        std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::rename(replacement, &token).unwrap();
        let output = invoke("fill", input, Some(&auth));
        assert!(output.status.success());
        assert!(
            String::from_utf8(output.stdout)
                .unwrap()
                .contains("password=synthetic-token\n")
        );
        let renewed = RemoteAuth::load(&root, None, &binding).unwrap();
        let output = invoke("fill", input, Some(&renewed));
        assert!(output.status.success());
        assert!(output.stdout.ends_with(b"password=renewed-token\n"));
        for input in [
            b"protocol=https\nhost=other.test\npath=org/repo.git\n\n".as_slice(),
            b"protocol=https\nhost=github.com\npath=other/repo.git\n\n".as_slice(),
            b"protocol=http\nhost=github.com\npath=org/repo.git\n\n".as_slice(),
        ] {
            let output = invoke("fill", input, Some(&auth));
            assert!(!output.status.success());
            assert!(output.stdout.is_empty());
        }
        assert!(invoke("approve", input, Some(&auth)).status.success());
        assert!(invoke("reject", input, Some(&auth)).status.success());
        assert!(!invoke("fill", input, None).status.success());
        assert_eq!(std::fs::read_to_string(&token).unwrap(), "renewed-token\n");
    }
}
