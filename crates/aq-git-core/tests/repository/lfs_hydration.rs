use super::*;
use aq_git_core::RepositoryService;
use aq_git_protocol::{LFS_FETCH, LFS_INVENTORY, LFS_READ};
use sha2::{Digest, Sha256};
use std::{fs, io::Read, os::unix::fs::PermissionsExt, time::Instant};

#[allow(dead_code)]
#[path = "../support/https.rs"]
mod https;

fn success(service: &RepositoryService, request: Request) -> Value {
    let response = service.execute(request);
    assert!(response.ok, "{:?}", response.error);
    response.result.unwrap()
}

fn private_write(path: &Path, body: &[u8]) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

struct Fixture {
    remote: https::HttpsRemote,
    source: tempfile::TempDir,
    service: RepositoryService,
    repo: String,
    first: String,
    second: String,
    returned: String,
    bytes: Vec<u8>,
    sha256: String,
    grant: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let remote = https::HttpsRemote::new();
        let source = tempfile::tempdir().unwrap();
        let path = source.path();
        git(path, &["init", "-b", "main"]);
        fs::create_dir(path.join("design")).unwrap();
        fs::write(
            path.join("design/.gitattributes"),
            "*.bin filter=lfs diff=lfs merge=lfs -text\n",
        )
        .unwrap();
        let bytes: Vec<u8> = (0..=255).cycle().take(256 * 4096).collect();
        let sha256 = hex::encode(Sha256::digest(&bytes));
        fs::create_dir(remote.temp.path().join("assets")).unwrap();
        let pathspec = "design/brand logo.bin";
        let put =
            |data: &[u8]| {
                let fixture_asset = path.join(".git/fixture-asset");
                fs::write(&fixture_asset, data).unwrap();
                let output = Command::new(test_git::git_lfs_executable())
                    .current_dir(path)
                    .args(["pointer", "--file"])
                    .arg(&fixture_asset)
                    .env_clear()
                    .env(
                        "PATH",
                        format!(
                            "{}:/usr/bin:/bin",
                            test_git::executable().parent().unwrap().display()
                        ),
                    )
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .output()
                    .unwrap();
                assert!(output.status.success());
                let digest = hex::encode(Sha256::digest(data));
                assert_eq!(output.stdout, format!(
                "version https://git-lfs.github.com/spec/v1\noid sha256:{digest}\nsize {}\n",
                data.len()
            ).as_bytes());
                fs::write(path.join(pathspec), output.stdout).unwrap();
                fs::write(remote.temp.path().join("assets").join(digest), data).unwrap();
                git(path, &["add", "."]);
                git(path, &["commit", "-m", "asset pointer"]);
                git(path, &["rev-parse", "HEAD"])
            };
        // This ordinary file resembles a pointer to a missing object. It must
        // never be sent in the upstream Batch.
        fs::write(
            path.join("ordinary.txt"),
            format!(
                "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 931\n",
                "f".repeat(64)
            ),
        )
        .unwrap();
        let first = put(&bytes);
        let second = put(&[bytes.as_slice(), b"revision 2"].concat());
        git(path, &["revert", "--no-edit", &second]);
        let returned = git(path, &["rev-parse", "HEAD"]);
        git(path, &["clone", "--bare", ".", "remote.git"]);
        remote.attach(&path.join("remote.git"));

        let state = path.join("state");
        let wrapper = remote.runner();
        let mut service = RepositoryService::from_state_root_with_git(
            StateRoot::open(&state).unwrap(),
            remote.executable(),
        )
        .unwrap();
        service.repositories.runner = wrapper
            .with_lfs_executable(test_git::git_lfs_executable().into())
            .unwrap();
        let repo = uuid::Uuid::new_v4().to_string();
        service
            .root
            .write_json(
                "credential_profiles.json",
                &json!({"app":{"kind":"github_app","token_dir":remote.temp.path()}}),
            )
            .unwrap();
        let url = remote.app_url();
        let grant = remote.temp.path().join(format!(
            "{repo}-{}.json",
            hex::encode(Sha256::digest(url.as_bytes()))
        ));
        let fixture = Self {
            remote,
            source,
            service,
            repo,
            first,
            second,
            returned,
            bytes,
            sha256,
            grant,
        };
        let initial = fs::read(fixture.remote.temp.path().join("accepted-token")).unwrap();
        fixture.rotate(&initial, 300_000);
        fixture.register(&fixture.repo, fixture.remote.app_url());
        fixture
    }

    fn register(&self, repo: &str, url: &str) {
        success(
            &self.service,
            request(
                repo,
                "repo.register",
                json!({
                    "identity":"fixture/authorized", "mode":"central", "remote_url":url,
                    "allowed_refs":["refs/heads/main"], "credential_profile":"app", "feature_profile":"lfs_v1"
                }),
            ),
        );
    }

    fn rotate(&self, secret: &[u8], valid_ms: i64) {
        private_write(
            &self.grant,
            json!({
                "repository_id": self.repo, "remote_url": self.remote.app_url(),
                "expires_at_ms": chrono::Utc::now().timestamp_millis() + valid_ms,
                "token": std::str::from_utf8(secret).unwrap(),
            })
            .to_string()
            .as_bytes(),
        );
        private_write(&self.remote.temp.path().join("accepted-token"), secret);
    }

    fn mode(&self, mode: &str) {
        fs::write(self.remote.temp.path().join("lfs-mode"), mode).unwrap();
    }

    fn events(&self) -> String {
        fs::read_to_string(self.remote.temp.path().join("events")).unwrap_or_default()
    }

    fn set_main(&self, commit: &str) {
        git(
            &self.source.path().join("remote.git"),
            &["update-ref", "refs/heads/main", commit],
        );
    }

    fn sync(&self) -> Value {
        success(&self.service, request(&self.repo, "repo.sync", json!({})))
    }

    fn fetch_request(&self, commit: &str, observation: &Value) -> Request {
        let result = success(
            &self.service,
            request(&self.repo, LFS_INVENTORY, json!({"commit": oid(commit)})),
        );
        request(
            &self.repo,
            LFS_FETCH,
            json!({
                "commit": oid(commit),
                "inventory_sha256": result["inventory_sha256"],
                "source": {"kind":"observation", "observation_id":observation["observation_id"], "ref":"refs/heads/main"}
            }),
        )
    }

    fn object(&self) -> std::path::PathBuf {
        self.service
            .repositories
            .pool_path(&self.repo)
            .join("lfs/objects")
            .join(&self.sha256[..2])
            .join(&self.sha256[2..4])
            .join(&self.sha256)
    }

    fn read_request(&self, fetch: &Request) -> Request {
        let mut read = fetch.clone();
        read.operation_id = None;
        read.operation = LFS_READ.into();
        read.params["sha256"] = json!(self.sha256);
        read
    }

    fn expect_fetch_error(&self, fetch: Request, code: &str) {
        let response = self.service.execute(fetch);
        assert_eq!(response.error.as_ref().unwrap().code, code, "{response:?}");
        assert!(
            !serde_json::to_string(&response)
                .unwrap()
                .contains("signature=")
        );
    }
}

#[test]
fn lfs_official_client_hydration_exact_history_reuse_and_scope() {
    let f = Fixture::new();
    // A fresh central bare repository fetched Git only after the upstream
    // main advanced to revision 2. The requested ancestor is the first commit.
    f.set_main(&f.second);
    let observation = f.sync();
    assert_eq!(observation["refs"]["refs/heads/main"], f.second);
    let fetch = f.fetch_request(&f.first, &observation);
    let inventory = success(
        &f.service,
        request(&f.repo, LFS_INVENTORY, json!({"commit":oid(&f.first)})),
    );
    assert_eq!(
        inventory["entries"][0]["blob_oid"],
        oid(&git(
            f.source.path(),
            &["rev-parse", &format!("{}:design/brand logo.bin", f.first)]
        ))
    );
    assert_eq!(inventory["entries"][0]["sha256"], f.sha256);
    assert_eq!(inventory["entries"][0]["size"], f.bytes.len());
    assert!(!f.object().exists());
    let receipt = success(&f.service, fetch.clone());
    assert_eq!(receipt["verified_bytes"], f.bytes.len());
    assert_eq!(fs::read(f.object()).unwrap(), f.bytes);
    let pool = f.service.repositories.pool_path(&f.repo);
    assert!(!pool.join("hooks/pre-push").exists());
    assert!(!pool.join("lfs/logs").exists());
    let read = f.read_request(&fetch);
    let (header, file) = f.service.open_lfs_read(read.clone(), Instant::now());
    assert!(header.ok, "{header:?}");
    let mut actual = Vec::new();
    file.unwrap().read_to_end(&mut actual).unwrap();
    assert_eq!(actual, f.bytes);

    let events = f.events();
    assert_eq!(events.matches("verified_fixture_action").count(), 1);
    assert_eq!(success(&f.service, fetch.clone()), receipt);
    assert_eq!(f.events(), events);
    let mut wrong = read.clone();
    wrong.params["sha256"] = json!("a".repeat(64));
    let (denied, file) = f.service.open_lfs_read(wrong, Instant::now());
    assert_eq!(denied.error.unwrap().code, "lfs_scope_denied");
    assert!(file.is_none());

    let mut wrong = fetch.clone();
    wrong.operation_id = Some(uuid::Uuid::new_v4().to_string());
    wrong.repository_id = Some(uuid::Uuid::new_v4().to_string());
    f.expect_fetch_error(wrong, "repository_not_found");
    let mut wrong = read.clone();
    wrong.expected_binding_generation = Some(2);
    let (denied, file) = f.service.open_lfs_read(wrong, Instant::now());
    assert_eq!(denied.error.unwrap().code, "binding_conflict");
    assert!(file.is_none());

    // Revert does not replace the exact revision in the earlier receipt.
    f.set_main(&f.returned);
    f.sync();
    fs::remove_file(&f.grant).unwrap();
    f.expect_fetch_error(fetch, "lfs_grant_revoked");
    let (denied, file) = f.service.open_lfs_read(read, Instant::now());
    assert_eq!(denied.error.unwrap().code, "lfs_grant_revoked");
    assert!(file.is_none());
    assert_eq!(f.events(), events);
}

#[test]
fn lfs_official_client_hydration_rotation_corruption_and_safe_errors() {
    let f = Fixture::new();
    let observation = f.sync();
    let fetch = f.fetch_request(&f.first, &observation);
    let token = format!("fixture-rotation-{}", uuid::Uuid::new_v4());
    f.rotate(token.as_bytes(), 300_000);
    f.mode("missing");
    f.expect_fetch_error(fetch.clone(), "lfs_object_unavailable");
    f.mode("expired");
    f.expect_fetch_error(fetch.clone(), "lfs_remote_denied");
    assert!(f.events().contains("object_action_denied"));
    f.mode("batch-denied");
    f.expect_fetch_error(fetch.clone(), "lfs_remote_denied");
    f.mode("batch-redirect");
    f.expect_fetch_error(fetch.clone(), "lfs_remote_denied");
    assert!(!f.events().contains("batch_redirect_with_auth"));
    f.mode("corrupt");
    f.expect_fetch_error(fetch.clone(), "lfs_object_corrupt");

    f.mode("redirect");
    success(&f.service, fetch.clone());
    assert_eq!(fs::read(f.object()).unwrap(), f.bytes);
    fs::write(f.object(), vec![5_u8; f.bytes.len()]).unwrap();
    let (response, file) = f
        .service
        .open_lfs_read(f.read_request(&fetch), Instant::now());
    assert_eq!(response.error.unwrap().code, "lfs_object_corrupt");
    assert!(file.is_none());
    f.rotate(token.as_bytes(), -1);
    f.expect_fetch_error(fetch.clone(), "lfs_credentials_unavailable");
    f.rotate(token.as_bytes(), 300_000);
    success(&f.service, fetch.clone());
    assert_eq!(fs::read(f.object()).unwrap(), f.bytes);
    assert!(!f.events().contains("received_authorization"));
    assert!(!f.events().contains("batch_redirect_with_auth"));
    assert!(
        fs::read_dir(
            f.service
                .root
                .path()
                .join(format!("repositories/{}/lfs-transfer", f.repo))
        )
        .unwrap()
        .next()
        .is_none()
    );
    let args = fs::read_to_string(f.remote.temp.path().join("git-argv")).unwrap();
    let operation = f
        .service
        .root
        .operation(fetch.operation_id.as_deref().unwrap())
        .unwrap();
    for evidence in [args, serde_json::to_string(&operation).unwrap()] {
        assert!(!evidence.contains(&token));
        assert!(!evidence.contains("signature="));
    }
}

#[test]
fn lfs_official_client_hydration_refuses_endpoint_override_and_wrong_repo() {
    let f = Fixture::new();
    let observation = f.sync();
    let mut fetch = f.fetch_request(&f.first, &observation);
    let other = uuid::Uuid::new_v4().to_string();
    success(
        &f.service,
        request(
            &other,
            "repo.register",
            json!({"identity":"other","mode":"central"}),
        ),
    );
    fetch.repository_id = Some(other);
    f.expect_fetch_error(fetch, "lfs_scope_denied");

    let path = f.source.path();
    fs::write(
        path.join(".lfsconfig"),
        "[lfs]\nurl=https://localhost/wrong\n",
    )
    .unwrap();
    git(path, &["add", ".lfsconfig"]);
    git(path, &["commit", "-m", "endpoint override"]);
    let commit = git(path, &["rev-parse", "HEAD"]);
    git(path, &["push", "remote.git", "main"]);
    let observation = f.sync();
    let fetch = request(
        &f.repo,
        LFS_FETCH,
        json!({
            "commit": oid(&commit), "inventory_sha256": "e".repeat(64),
            "source": {"kind":"observation", "observation_id":observation["observation_id"], "ref":"refs/heads/main"}
        }),
    );
    let response = f.service.execute(fetch);
    assert_eq!(
        response.error.as_ref().unwrap().details["reason"],
        "endpoint_override"
    );
    assert!(f.events().is_empty());
}
