//! A fake AQ transport over the public process/socket protocol, without AQ state.
#[path = "../../test-support/mod.rs"]
mod test_git;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
fn git(path: &Path, args: &[&str]) -> String {
    let output = Command::new(crate::test_git::executable())
        .current_dir(path)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.test")
        .env("GIT_AUTHOR_DATE", "@1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "@1700000000 +0000")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().into()
}
struct Runtime {
    child: Child,
    root: PathBuf,
    socket: PathBuf,
    stopped: bool,
}
impl Runtime {
    fn start(root: PathBuf, socket: PathBuf) -> Self {
        Self::start_with_git(root, socket, None)
    }
    fn start_with_git(root: PathBuf, socket: PathBuf, git: Option<&Path>) -> Self {
        Self::start_with_clients(root, socket, git, None)
    }
    fn start_with_clients(
        root: PathBuf,
        socket: PathBuf,
        git: Option<&Path>,
        lfs: Option<&Path>,
    ) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_aq-git"));
        command
            .arg("--git-executable")
            .arg(git.unwrap_or_else(|| test_git::executable()));
        if let Some(lfs) = lfs {
            command.arg("--git-lfs-executable").arg(lfs);
        }
        let mut child = command
            .arg("--state-dir")
            .arg(&root)
            .arg("--listen")
            .arg(&socket)
            .arg("serve")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while UnixStream::connect(&socket).is_err() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "runtime exited before readiness"
            );
            assert!(Instant::now() < deadline, "runtime did not become ready");
            std::thread::sleep(Duration::from_millis(5));
        }
        Self {
            child,
            root,
            socket,
            stopped: false,
        }
    }
    fn call(&self, repository: &str, operation: &str, params: Value) -> Value {
        let id = uuid::Uuid::new_v4().to_string();
        let request = json!({"protocol_version":1,"request_id":id,"operation":operation,"repository_id":repository,"operation_id":id,"expected_binding_generation":if operation=="repo.register"{0}else{1},"params":params});
        let mut stream = UnixStream::connect(&self.socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        writeln!(stream, "{request}").unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["request_id"], id);
        assert_eq!(response["ok"], true, "{response}");
        response["result"].clone()
    }
    fn stop(&mut self) {
        if !self.stopped {
            unsafe {
                libc::kill(self.child.id() as i32, libc::SIGTERM);
            }
            assert!(self.child.wait().unwrap().success());
            self.stopped = true;
        }
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        if !self.stopped {
            unsafe {
                libc::kill(self.child.id() as i32, libc::SIGTERM);
            }
            let _ = self.child.wait();
        }
    }
}
fn oid(id: &str) -> Value {
    json!({"algorithm":"sha1","hex":id})
}
fn transfer(from: &Runtime, to: &Runtime, artifact: &Value) {
    let handle = artifact["artifact_handle"].as_str().unwrap();
    let source = from.root.join("artifacts").join(handle);
    let incoming = to.root.join("artifacts/incoming").join(handle);
    std::fs::create_dir_all(&incoming).unwrap();
    for name in ["manifest.json", "objects.bundle"] {
        if source.join(name).exists() {
            std::fs::copy(source.join(name), incoming.join(name)).unwrap();
        }
    }
}
#[test]
fn coordinator_worker_receipt_survives_worker_loss_and_publishes() {
    let temp = tempfile::tempdir().unwrap();
    let remote = temp.path().join("remote.git");
    std::fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "--bare"]);
    let seed = temp.path().join("seed");
    std::fs::create_dir(&seed).unwrap();
    git(&seed, &["init", "-b", "main"]);
    std::fs::write(seed.join("hello"), "base\n").unwrap();
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-m", "base"]);
    let base = git(&seed, &["rev-parse", "HEAD"]);
    git(&seed, &["push", remote.to_str().unwrap(), "main"]);
    let mut central = Runtime::start(
        temp.path().join("central"),
        temp.path().join("central.sock"),
    );
    let mut worker = Runtime::start(temp.path().join("worker"), temp.path().join("worker.sock"));
    let repo = uuid::Uuid::new_v4().to_string();
    central.call(&repo,"repo.register",json!({"identity":"standalone-fixture","mode":"central","remote_url":remote,"allow_file_transport":true,"allowed_refs":["refs/heads/main"],"allowed_targets":["refs/heads/main"]}));
    central.call(&repo, "repo.sync", json!({}));
    // AQ provisions a retained base and transfers completed bytes outward.
    let cw = central.call(&repo, "workspace.create", json!({"base":oid(&base)}));
    let cwid = cw["workspace_id"].as_str().unwrap();
    let checkpoint=central.call(&repo,"workspace.checkpoint",json!({"workspace_id":cwid,"expected_generation":1,"expected_head":oid(&base),"quiescent":true,"mode":"head"}));
    let base_artifact=central.call(&repo,"artifact.export",json!({"base":oid(&base),"source":oid(&base),"retention_handle":checkpoint["retention_handle"],"caller_correlation":{"attempt":"base-provisioning"}}));
    central.call(&repo,"workspace.retire",json!({"workspace_id":cwid,"expected_generation":2,"expected_head":oid(&base),"quiescent":true}));
    worker.call(
        &repo,
        "repo.register",
        json!({"identity":"standalone-fixture","mode":"worker","binding_generation":1}),
    );
    transfer(&central, &worker, &base_artifact);
    let imported = worker.call(
        &repo,
        "artifact.import",
        json!({"artifact_handle":base_artifact["artifact_handle"]}),
    );
    assert!(imported["retention_handle"].is_string());
    // The worker polls, receives an assignment, edits only its granted workspace,
    // then posts its retained checkpoint and upload through outbound AQ transport.
    let workspace = worker.call(&repo, "workspace.create", json!({"base":oid(&base)}));
    let wid = workspace["workspace_id"].as_str().unwrap();
    let path = Path::new(workspace["path"].as_str().unwrap());
    std::fs::write(path.join("hello"), "worker source survives worker loss\n").unwrap();
    let source=worker.call(&repo,"workspace.checkpoint",json!({"workspace_id":wid,"expected_generation":1,"expected_head":oid(&base),"quiescent":true,"mode":"all","commit":{"name":"Worker","email":"worker@example.test","message":"retained worker source"}}));
    let source_oid = source["source"].clone();
    let source_artifact=worker.call(&repo,"artifact.export",json!({"base":oid(&base),"source":source_oid,"retention_handle":source["retention_handle"],"caller_correlation":{"attempt":"attempt-1"}}));
    transfer(&worker, &central, &source_artifact);
    let receipt = central.call(
        &repo,
        "artifact.import",
        json!({"artifact_handle":source_artifact["artifact_handle"]}),
    );
    assert!(receipt["retention_handle"].is_string());
    // A central receipt is the durability boundary. AQ attempt acceptance remains
    // separate; after receipt the worker's complete volume can disappear.
    worker.stop();
    std::fs::remove_dir_all(&worker.root).unwrap();
    assert!(!worker.root.exists());
    let capabilities = exchange(
        &central.socket,
        &json!({"protocol_version":1,"request_id":"discover-patch","operation":"capabilities"}),
    );
    assert!(
        capabilities["result"]["operations"]
            .as_array()
            .unwrap()
            .contains(&json!("diff.patch.paths"))
    );
    assert_eq!(
        capabilities["result"]["limits"]["diff_patch_bytes"],
        4194304
    );
    // SHA-256 of the single NUL-terminated path "hello".
    let selection = "f3aefe62965a91903610f0e23cc8a69d5b87cea6d28e75489b0d2ca02ed7993c";
    let scoped = exchange(
        &central.socket,
        &json!({"protocol_version":1,"request_id":"review-patch","operation":"diff.patch.paths",
            "repository_id":repo,"expected_binding_generation":1,
            "params":{"base":oid(&base),"target":source_oid,"paths":["hello"],"selection_sha256":selection}}),
    );
    assert_eq!(scoped["ok"], true, "{scoped}");
    assert!(scoped.get("operation_id").is_none());
    let full = central.call(
        &repo,
        "diff.patch",
        json!({"base":oid(&base),"target":source_oid}),
    );
    let mut expected = full;
    expected["repository_id"] = json!(repo);
    expected["binding_generation"] = json!(1);
    expected["selection_sha256"] = json!(selection);
    assert_eq!(scoped["result"], expected);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), base);

    let candidate=central.call(&repo,"candidate.create",json!({"base":oid(&base),"sources":[{"oid":source_oid,"retention_handle":receipt["retention_handle"]}],"commit":{"name":"Coordinator","email":"coordinator@example.test","message":"approved attempt-1"}}));
    assert_eq!(candidate["state"], "ready");
    let published=central.call(&repo,"publish",json!({"candidate_id":candidate["candidate_id"],"target":"refs/heads/main","expected_old":oid(&base)}));
    assert_eq!(published["outcome"], "applied");
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/main"]),
        source_oid["hex"].as_str().unwrap()
    );
    assert_eq!(
        git(&remote, &["show", "refs/heads/main:hello"]),
        "worker source survives worker loss"
    );
    central.stop();
}

fn seed_publication_remote(temp: &Path) -> (PathBuf, String, String) {
    let remote = temp.join("remote.git");
    std::fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "--bare"]);
    let seed = temp.join("seed");
    std::fs::create_dir(&seed).unwrap();
    git(&seed, &["init", "-b", "main"]);
    std::fs::write(seed.join("a"), "base\n").unwrap();
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-m", "base"]);
    let base = git(&seed, &["rev-parse", "HEAD"]);
    git(&seed, &["checkout", "-b", "source"]);
    std::fs::write(seed.join("a"), "source\n").unwrap();
    git(&seed, &["commit", "-am", "source"]);
    let source = git(&seed, &["rev-parse", "HEAD"]);
    git(&seed, &["push", remote.to_str().unwrap(), "main", "source"]);
    (remote, base, source)
}

struct PushGate {
    ready: PathBuf,
    enabled: PathBuf,
    count: PathBuf,
    wrapper: PathBuf,
}

fn install_push_gate(temp: &Path, state: &Path, repo: &str) -> PushGate {
    use std::os::unix::fs::PermissionsExt;
    let ready = temp.join("ready");
    let blocked = temp.join("blocked");
    for path in [&ready, &blocked] {
        let path = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    }
    let enabled = temp.join("enabled");
    let count = temp.join("push-count");
    let wrapper = temp.join("gated-git");
    let quote = |path: &Path| format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"));
    let pool = state.join(format!("repositories/{repo}/objects.git"));
    let script = crate::test_git::script(format!(
        r#"#!/bin/sh
pushing=false
for arg in "$@"; do if [ "$arg" = push ]; then pushing=true; fi; done
if [ "$pushing" = true ] && [ "$PWD" = {pool} ]; then
    printf 'push\n' >> {count}
    @GIT@ "$@"
    status=$?
    if [ "$status" = 0 ] && [ -f {enabled} ]; then
        printf 'ready\n' > {ready}
        IFS= read -r token < {blocked}
    fi
    exit "$status"
fi
exec @GIT@ "$@"
"#,
        pool = quote(&pool),
        count = quote(&count),
        enabled = quote(&enabled),
        ready = quote(&ready),
        blocked = quote(&blocked)
    ));
    std::fs::write(&wrapper, script).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    PushGate {
        ready,
        enabled,
        count,
        wrapper,
    }
}

fn wait_for_push(gate: &mut impl std::io::Read) {
    let limit = Instant::now() + Duration::from_secs(15);
    let mut notification = Vec::new();
    while !notification.contains(&b'\n') {
        let mut bytes = [0u8; 64];
        match gate.read(&mut bytes) {
            Ok(n) => notification.extend_from_slice(&bytes[..n]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1))
            }
            Err(error) => panic!("{error}"),
        };
        assert!(
            Instant::now() < limit,
            "actual push did not reach its controlled post-write gate"
        );
    }
}

fn crash_engine(runtime: &mut Runtime) {
    let children = std::fs::read_to_string(format!(
        "/proc/{}/task/{}/children",
        runtime.child.id(),
        runtime.child.id()
    ))
    .unwrap();
    let engine = children
        .split_whitespace()
        .next()
        .unwrap()
        .parse::<i32>()
        .unwrap();
    unsafe {
        libc::kill(engine, libc::SIGKILL);
    }
    assert!(!runtime.child.wait().unwrap().success());
    runtime.stopped = true;
}

fn send_request(socket: &Path, request: &Value) -> (usize, String) {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    writeln!(stream, "{request}").unwrap();
    let mut response = String::new();
    let bytes = BufReader::new(stream).read_line(&mut response).unwrap();
    (bytes, response)
}

fn exchange(socket: &Path, request: &Value) -> Value {
    let (_, line) = send_request(socket, request);
    serde_json::from_str(&line).unwrap()
}

fn assert_reconciled(restarted: &Runtime, repo: &str, operation: &str) {
    let target = restarted.call(
        repo,
        "operation.show",
        json!({"target_operation_id":operation}),
    );
    let result = restarted.call(
        repo,
        "operation.reconcile",
        json!({"target_operation_id":operation,"expected_generation":target["generation"]}),
    );
    assert_eq!(result["resolution"]["outcome"], "already_present");
    assert_eq!(result["resolution"]["caused_by_this_operation"], false);
}

#[test]
fn socket_publication_engine_crash_after_real_push_never_repushes_on_restart() {
    use std::{fs::OpenOptions, os::unix::fs::OpenOptionsExt};
    let temp = tempfile::tempdir().unwrap();
    let (remote, base, source) = seed_publication_remote(temp.path());
    let state = temp.path().join("state");
    let socket = temp.path().join("socket");
    let repo = uuid::Uuid::new_v4().to_string();
    let PushGate {
        ready,
        enabled,
        count,
        wrapper,
    } = install_push_gate(temp.path(), &state, &repo);
    let mut runtime = Runtime::start_with_git(state.clone(), socket.clone(), Some(&wrapper));
    runtime.call(&repo,"repo.register",json!({"identity":"crash-fixture","mode":"central","remote_url":remote,"allow_file_transport":true,"allowed_refs":["refs/heads/main","refs/heads/source"],"allowed_targets":["refs/heads/main"]}));
    runtime.call(&repo, "repo.sync", json!({}));
    let workspace = runtime.call(&repo, "workspace.create", json!({"base":oid(&source)}));
    let checkpoint=runtime.call(&repo,"workspace.checkpoint",json!({"workspace_id":workspace["workspace_id"],"expected_generation":1,"expected_head":oid(&source),"quiescent":true,"mode":"head"}));
    let candidate=runtime.call(&repo,"candidate.create",json!({"base":oid(&base),"sources":[{"oid":oid(&source),"retention_handle":checkpoint["retention_handle"]}],"commit":{"name":"Fixture","email":"fixture@example.test","message":"candidate"}}));
    let mut gate = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&ready)
        .unwrap();
    std::fs::write(&enabled, b"gate").unwrap();
    let operation = uuid::Uuid::new_v4().to_string();
    let publish = json!({"protocol_version":1,"request_id":"before-crash","operation":"publish","repository_id":repo,"operation_id":operation,"expected_binding_generation":1,"params":{"candidate_id":candidate["candidate_id"],"target":"refs/heads/main","expected_old":oid(&base)}});
    let sent = publish.clone();
    let destination = socket.clone();
    let caller = std::thread::spawn(move || send_request(&destination, &sent));
    wait_for_push(&mut gate);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), source);
    let intent = runtime.call(
        &repo,
        "operation.show",
        json!({"target_operation_id":operation}),
    );
    assert_eq!(intent["status"], "pending");
    assert_eq!(intent["phase"], "dispatched");
    crash_engine(&mut runtime);
    let (bytes, response) = caller.join().unwrap();
    assert_eq!(
        bytes, 0,
        "engine must not manufacture an acknowledgement: {response}"
    );
    std::fs::remove_file(&enabled).unwrap();
    let mut restarted = Runtime::start_with_git(state, socket.clone(), Some(&wrapper));
    let mut retry = publish;
    retry["request_id"] = json!("after-restart");
    let uncertain = exchange(&socket, &retry);
    assert_eq!(uncertain["request_id"], "after-restart");
    assert_eq!(uncertain["error"]["code"], "operation_indeterminate");
    assert_eq!(std::fs::read_to_string(&count).unwrap(), "push\n");
    assert_reconciled(&restarted, &repo, &operation);
    let historical = exchange(&socket, &retry);
    assert_eq!(historical["ok"], true);
    assert_eq!(historical["result"]["outcome"], "already_present");
    assert_eq!(std::fs::read_to_string(&count).unwrap(), "push\n");
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), source);
    restarted.stop();
}

#[test]
fn submodules_capability_and_parent_only_wire_success_and_failure() {
    let temp = tempfile::tempdir().unwrap();
    let runtime = Runtime::start(temp.path().join("state"), temp.path().join("git.sock"));
    let repo = uuid::Uuid::new_v4().to_string();
    runtime.call(
        &repo,
        "repo.register",
        json!({"identity":"parent-project","mode":"worker"}),
    );
    let capability = exchange(
        &runtime.socket,
        &json!({"protocol_version":1,"request_id":"discover-submodules","operation":"capabilities"}),
    );
    assert!(
        capability["result"]["operations"]
            .as_array()
            .unwrap()
            .contains(&json!("submodules"))
    );
    assert_eq!(
        capability["result"]["git"]["direct_submodules"],
        "committed_declarations_v1"
    );
    assert_eq!(
        capability["result"]["git"]["gitlink_protection"],
        "authorized_pin_update_v1"
    );
    let seed = temp.path().join("parent");
    std::fs::create_dir(&seed).unwrap();
    git(&seed, &["init", "-b", "main"]);
    std::fs::write(
        seed.join(".gitmodules"),
        "[submodule \"shared\"]\npath=deps/shared\nurl=../child.git\n",
    )
    .unwrap();
    git(&seed, &["add", ".gitmodules"]);
    // The child commit is deliberately absent: this reads only parent objects.
    let a = "a".repeat(40);
    git(
        &seed,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{a},deps/shared"),
        ],
    );
    git(&seed, &["commit", "-m", "pinned parent"]);
    let parent = git(&seed, &["rev-parse", "HEAD"]);
    let pool = runtime
        .root
        .join(format!("repositories/{repo}/objects.git"));
    git(
        &pool,
        &["fetch", seed.to_str().unwrap(), "main:refs/heads/retained"],
    );
    let query = |commit: &str| {
        let input = temp.path().join("submodules.request.json");
        std::fs::write(&input, serde_json::to_vec(
            &json!({"protocol_version":1,"request_id":"read-submodules","operation":"submodules",
                "repository_id":repo,"expected_binding_generation":1,"params":{"commit":oid(commit)}})
        ).unwrap()).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_aq-git"))
            .arg("--socket")
            .arg(&runtime.socket)
            .arg("--input")
            .arg(input)
            .arg("--json")
            .arg("submodules")
            .output()
            .unwrap();
        let response: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            output.status.success(),
            response["ok"] == true,
            "{response}"
        );
        response
    };
    let response = query(&parent);
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(response["result"]["commit"], oid(&parent));
    assert_eq!(response["result"]["entries"][0]["oid"], oid(&a));
    assert_eq!(response["result"]["entries"][0]["path"], "deps/shared");
    assert!(response.get("operation_id").is_none());
    std::fs::write(
        seed.join(".gitmodules"),
        "[submodule \"shared\"]\npath=deps/moved\nurl=../private-command.git\n",
    )
    .unwrap();
    git(&seed, &["commit", "-am", "mismatched declaration"]);
    let invalid = git(&seed, &["rev-parse", "HEAD"]);
    git(
        &pool,
        &["fetch", seed.to_str().unwrap(), "main:refs/heads/retained"],
    );
    let response = query(&invalid);
    assert_eq!(response["ok"], false, "{response}");
    assert_eq!(response["error"]["code"], "invalid_submodules");
    assert_eq!(response["error"]["details"]["path"], "deps/moved");
    assert!(!response.to_string().contains("private-command"));
    assert_eq!(query(&parent)["ok"], true);
}

#[test]
fn historical_child_bundle_restores_exact_a_over_trusted_socket() {
    let temp = tempfile::tempdir().unwrap();
    let child = temp.path().join("child-project");
    std::fs::create_dir(&child).unwrap();
    git(&child, &["init", "-b", "main"]);
    std::fs::write(child.join("file"), "A\n").unwrap();
    git(&child, &["add", "."]);
    git(&child, &["commit", "-m", "A"]);
    let a = git(&child, &["rev-parse", "HEAD"]);
    std::fs::write(child.join("file"), "B\n").unwrap();
    git(&child, &["commit", "-am", "B"]);
    let b = git(&child, &["rev-parse", "HEAD"]);
    assert_ne!(a, b);
    let central = Runtime::start(
        temp.path().join("central"),
        temp.path().join("central.sock"),
    );
    let worker = Runtime::start(temp.path().join("worker"), temp.path().join("worker.sock"));
    let repo = uuid::Uuid::new_v4().to_string();
    central.call(&repo, "repo.register", json!({"identity":"child-project","mode":"central","remote_url":child,"allow_file_transport":true,"allowed_refs":["refs/heads/main"]}));
    worker.call(
        &repo,
        "repo.register",
        json!({"identity":"child-project","mode":"worker"}),
    );
    let capabilities = central.call(&repo, "capabilities", json!({}));
    assert!(
        capabilities["operations"]
            .as_array()
            .unwrap()
            .contains(&json!("repo.retain_commit"))
    );
    assert_eq!(
        capabilities["git"]["historical_child_retention"],
        "authorized_commit_v1"
    );
    let retained = central.call(
        &repo,
        "repo.retain_commit",
        json!({"repository_identity":"child-project","commit":oid(&a),"ref":"refs/heads/main"}),
    );
    assert_eq!(retained["commit"], oid(&a));
    let artifact = central.call(
        &repo,
        "artifact.export",
        json!({"base":oid(&a),"source":oid(&a),"retention_handle":retained["retention_handle"]}),
    );
    transfer(&central, &worker, &artifact);
    std::fs::remove_dir_all(child).unwrap();
    let restored = worker.call(
        &repo,
        "artifact.import",
        json!({"artifact_handle":artifact["artifact_handle"]}),
    );
    assert_eq!(restored["source"], oid(&a));
    let checkout = worker.call(&repo, "workspace.create", json!({"base":oid(&a)}));
    let path = Path::new(checkout["path"].as_str().unwrap());
    assert_eq!(git(path, &["rev-parse", "HEAD"]), a);
    assert_eq!(std::fs::read(path.join("file")).unwrap(), b"A\n");
}

#[test]
fn lfs_official_client_reads_only_authorized_checkpoint_custody_over_socket() {
    use std::{fs, io::Read};
    let temp = tempfile::tempdir().unwrap();
    let origin = temp.path().join("origin");
    fs::create_dir(&origin).unwrap();
    git(&origin, &["init", "-b", "main"]);
    fs::write(origin.join("hello"), "hello\n").unwrap();
    git(&origin, &["add", "."]);
    git(&origin, &["commit", "-m", "base"]);
    let base = oid(&git(&origin, &["rev-parse", "HEAD"]));
    let mut service = Runtime::start_with_clients(
        temp.path().join("central"),
        temp.path().join("central.sock"),
        None,
        Some(test_git::git_lfs_executable()),
    );
    let repo = uuid::Uuid::new_v4().to_string();
    service.call(
        &repo,
        "repo.register",
        json!({
            "identity":"custody", "mode":"central", "remote_url":origin,
            "allow_file_transport":true, "allowed_refs":["refs/heads/main"]
        }),
    );
    service.call(&repo, "repo.sync", json!({}));
    let workspace = service.call(&repo, "workspace.create", json!({"base":base}));
    let checkout = Path::new(workspace["path"].as_str().unwrap());
    let asset = b"abc";
    let sha256 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    fs::write(
        checkout.join(".gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    fs::write(
        checkout.join("local.bin"),
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{sha256}\nsize 3\n"),
    )
    .unwrap();
    let directory = checkout.join(".git/lfs/objects/ba/78");
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join(sha256), asset).unwrap();
    let checkpoint = service.call(&repo, "workspace.checkpoint", json!({
        "workspace_id":workspace["workspace_id"], "expected_generation":1,
        "expected_head":base, "quiescent":true, "mode":"all",
        "commit":{"name":"Fixture","email":"fixture@example.test","message":"unpublished checkpoint"}
    }));
    assert_ne!(checkpoint["source"], base);
    let inventory = service.call(
        &repo,
        "lfs.inventory",
        json!({"commit":checkpoint["source"]}),
    );
    let params = json!({
        "commit":checkpoint["source"], "inventory_sha256":inventory["inventory_sha256"],
        "source":{"kind":"retention","retention_handle":checkpoint["retention_handle"]}
    });
    let mut read = json!({
        "protocol_version":1,"request_id":"read-checkpoint","operation":"lfs.read",
        "repository_id":repo,"expected_binding_generation":1,"params":params
    });
    read["params"]["sha256"] = json!(sha256);
    let receipt = service.call(&repo, "lfs.fetch", params);
    assert_eq!(receipt["verified_bytes"], 3);
    let mut socket = UnixStream::connect(&service.socket).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    writeln!(socket, "{read}").unwrap();
    let mut reader = BufReader::new(socket);
    let mut frame = String::new();
    reader.read_line(&mut frame).unwrap();
    let response = aq_git_protocol::decode_response(frame.as_bytes()).unwrap();
    let length = response.result.unwrap()["size"].as_u64().unwrap() as usize;
    let mut served = vec![0; length];
    reader.read_exact(&mut served).unwrap();
    assert_eq!(served, asset);

    let mut wrong = read.clone();
    wrong["params"]["sha256"] = json!("a".repeat(64));
    assert_eq!(
        exchange(&service.socket, &wrong)["error"]["code"],
        "lfs_scope_denied"
    );
    let worker = Runtime::start(temp.path().join("worker"), temp.path().join("worker.sock"));
    worker.call(
        &repo,
        "repo.register",
        json!({"identity":"custody","mode":"worker"}),
    );
    assert_eq!(
        exchange(&worker.socket, &read)["error"]["code"],
        "lfs_scope_denied"
    );
    assert!(
        !worker
            .root
            .join(format!("repositories/{repo}/objects.git/lfs"))
            .exists()
    );
    service.stop();
    let input = temp.path().join("read.json");
    fs::write(&input, read.to_string()).unwrap();
    let output = temp.path().join("exported.bin");
    let response = Command::new(env!("CARGO_BIN_EXE_aq-git"))
        .arg("--state-dir")
        .arg(&service.root)
        .arg("--git-executable")
        .arg(test_git::executable())
        .arg("--git-lfs-executable")
        .arg(test_git::git_lfs_executable())
        .arg("--input")
        .arg(input)
        .arg("--lfs-output")
        .arg(&output)
        .args(["--json", "lfs.read"])
        .output()
        .unwrap();
    assert!(
        response.status.success(),
        "{}",
        String::from_utf8_lossy(&response.stdout)
    );
    assert_eq!(fs::read(output).unwrap(), asset);
}

#[test]
fn lfs_official_client_publish_over_cli_and_socket() {
    use std::{fs, os::unix::fs::PermissionsExt};
    let temp = tempfile::tempdir().unwrap();
    let https_dir = temp.path().join("https");
    fs::create_dir(&https_dir).unwrap();
    let cert = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=127.0.0.1",
            "-addext",
            "subjectAltName=IP:127.0.0.1,DNS:github.com",
            "-keyout",
        ])
        .arg(https_dir.join("key.pem"))
        .arg("-out")
        .arg(https_dir.join("cert.pem"))
        .output()
        .unwrap();
    assert!(cert.status.success());
    let token_path = https_dir.join("token");
    let token = format!("cli-lfs-token-{}", uuid::Uuid::new_v4());
    fs::write(&token_path, &token).unwrap();
    fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(https_dir.join("accepted-token"), &token).unwrap();

    let work = temp.path().join("work");
    fs::create_dir(&work).unwrap();
    git(&work, &["init", "-b", "main"]);
    fs::create_dir(work.join("design")).unwrap();
    fs::write(
        work.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    let v1: Vec<u8> = (0_u8..=255).collect::<Vec<_>>().repeat(4096);
    let mut v2 = v1.clone();
    v2.extend_from_slice(b"revision 2");
    let make_pointer = |bytes: &[u8]| -> (String, String) {
        let tmp_asset = work.join(".git/asset-tmp");
        fs::write(&tmp_asset, bytes).unwrap();
        let sha_out = Command::new("sha256sum").arg(&tmp_asset).output().unwrap();
        assert!(sha_out.status.success());
        let digest = String::from_utf8(sha_out.stdout)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_owned();
        let ptr_out = Command::new(test_git::git_lfs_executable())
            .env_clear()
            .args(["pointer", "--file", tmp_asset.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(ptr_out.status.success());
        let _ = fs::remove_file(&tmp_asset);
        let text = String::from_utf8(ptr_out.stdout).unwrap();
        assert_eq!(
            text,
            format!(
                "version https://git-lfs.github.com/spec/v1\noid sha256:{digest}\nsize {}\n",
                bytes.len()
            )
        );
        (text, digest)
    };
    let (v1_ptr, v1_sha) = make_pointer(&v1);
    let (v2_ptr, v2_sha) = make_pointer(&v2);
    fs::write(work.join("design/brand logo.bin"), &v1_ptr).unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-m", "base asset"]);
    let base = git(&work, &["rev-parse", "HEAD"]);
    let bare = temp.path().join("remote.git");
    git(&work, &["clone", "--bare", ".", bare.to_str().unwrap()]);
    std::os::unix::fs::symlink(&bare, https_dir.join("repo.git")).unwrap();
    fs::create_dir(https_dir.join("assets")).unwrap();
    fs::write(https_dir.join("assets").join(&v1_sha), &v1).unwrap();

    struct DropChild(Child);
    impl Drop for DropChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let server_script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../aq-git-core/tests/support/https_server.py");
    let mut server = DropChild(
        Command::new("python3")
            .arg(&server_script)
            .arg(&https_dir)
            .arg(test_git::executable())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut ports = String::new();
    BufReader::new(server.0.stdout.take().unwrap())
        .read_line(&mut ports)
        .unwrap();
    let port: u16 = ports.split_whitespace().next().unwrap().parse().unwrap();
    let remote_url = format!("https://127.0.0.1:{port}/repo.git");

    let git_wrapper = temp.path().join("git-with-ca");
    fs::write(
        &git_wrapper,
        test_git::script(format!(
            "#!/bin/sh\nexec @GIT@ -c http.sslCAInfo='{}' \"$@\"\n",
            https_dir.join("cert.pem").display()
        )),
    )
    .unwrap();
    fs::set_permissions(&git_wrapper, fs::Permissions::from_mode(0o700)).unwrap();

    let mut service = Runtime::start_with_clients(
        temp.path().join("central"),
        temp.path().join("central.sock"),
        Some(&git_wrapper),
        Some(test_git::git_lfs_executable()),
    );
    fs::write(
        service.root.join("credential_profiles.json"),
        json!({"https":{"kind":"https_token","remote_url":remote_url,"token_path":token_path}})
            .to_string(),
    )
    .unwrap();
    fs::set_permissions(
        service.root.join("credential_profiles.json"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let caps = exchange(
        &service.socket,
        &json!({"protocol_version":1,"request_id":"caps","operation":"capabilities","params":{}}),
    );
    assert_eq!(caps["result"]["git"]["lfs"]["push"], true);
    assert!(
        !caps["result"]["git"]["unsupported_features"]
            .as_array()
            .unwrap()
            .contains(&json!("lfs_push"))
    );

    let repo = uuid::Uuid::new_v4().to_string();
    service.call(
        &repo,
        "repo.register",
        json!({
            "identity":"cli-lfs","mode":"central","remote_url":remote_url,
            "allowed_refs":["refs/heads/main"],"allowed_targets":["refs/heads/main"],
            "allowed_target_prefixes":["refs/heads/aq/"],
            "credential_profile":"https","feature_profile":"lfs_v1"
        }),
    );
    service.call(&repo, "repo.sync", json!({}));

    let workspace = service.call(&repo, "workspace.create", json!({"base": oid(&base)}));
    let ws_path = Path::new(workspace["path"].as_str().unwrap());
    let seed_ws = |sha: &str, data: &[u8]| {
        let d = ws_path
            .join(".git/lfs/objects")
            .join(&sha[..2])
            .join(&sha[2..4]);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join(sha), data).unwrap();
    };
    seed_ws(&v1_sha, &v1);
    seed_ws(&v2_sha, &v2);
    fs::write(ws_path.join("design/brand logo.bin"), &v2_ptr).unwrap();
    let cp1 = service.call(
        &repo,
        "workspace.checkpoint",
        json!({
            "workspace_id": workspace["workspace_id"],
            "expected_generation": 1,
            "expected_head": oid(&base),
            "quiescent": true,
            "mode": "all",
            "commit": {"name":"Fixture","email":"f@example.test","message":"edit asset"}
        }),
    );
    let edited_oid = cp1["source"]["hex"].as_str().unwrap().to_owned();
    fs::write(ws_path.join("design/brand logo.bin"), &v1_ptr).unwrap();
    let cp2 = service.call(
        &repo,
        "workspace.checkpoint",
        json!({
            "workspace_id": workspace["workspace_id"],
            "expected_generation": 2,
            "expected_head": oid(&edited_oid),
            "quiescent": true,
            "mode": "all",
            "commit": {"name":"Fixture","email":"f@example.test","message":"revert asset"}
        }),
    );
    let reverted_oid = cp2["source"]["hex"].as_str().unwrap().to_owned();

    let candidate = service.call(
        &repo,
        "candidate.create",
        json!({
            "base": oid(&base),
            "sources": [{"oid": oid(&reverted_oid), "retention_handle": cp2["retention_handle"]}],
            "commit": {"name":"Candidate","email":"c@example.test","message":"publish lfs"}
        }),
    );
    let cid = candidate["candidate_id"].as_str().unwrap();

    // Publish over the trusted Unix socket; verify both v1 and v2 are confirmed upstream.
    let published = service.call(
        &repo,
        "publish",
        json!({"candidate_id": cid, "target": "refs/heads/main", "expected_old": oid(&base)}),
    );
    assert_eq!(published["outcome"], "applied");
    assert_eq!(published["lfs"]["objects"], 2);
    assert!(https_dir.join("assets").join(&v2_sha).is_file());
    assert_eq!(git(&bare, &["rev-parse", "refs/heads/main"]), reverted_oid);
    assert!(!published.to_string().contains(&token));
    assert!(!published.to_string().contains("signature="));

    service.stop();
    drop(server);
}

#[test]
fn combined_parent_gitlink_and_child_lfs_checkout_scenario() {
    use std::{fs, io::Read};
    let temp = tempfile::tempdir().unwrap();

    // Build disposable child project with an LFS-tracked asset at commit A, then advance main to B.
    let child_src = temp.path().join("child-project");
    fs::create_dir(&child_src).unwrap();
    git(&child_src, &["init", "-b", "main"]);
    fs::create_dir(child_src.join("design")).unwrap();
    fs::write(
        child_src.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    let v1: Vec<u8> = (0_u8..=255).collect::<Vec<_>>().repeat(4096);
    let mut v2 = v1.clone();
    v2.extend_from_slice(b"revision 2");
    let make_pointer = |bytes: &[u8]| -> (String, String) {
        let tmp_asset = child_src.join(".git/asset-tmp");
        fs::write(&tmp_asset, bytes).unwrap();
        let sha_out = Command::new("sha256sum").arg(&tmp_asset).output().unwrap();
        assert!(sha_out.status.success());
        let digest = String::from_utf8(sha_out.stdout)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_owned();
        let ptr_out = Command::new(test_git::git_lfs_executable())
            .env_clear()
            .args(["pointer", "--file", tmp_asset.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(ptr_out.status.success());
        let _ = fs::remove_file(&tmp_asset);
        let text = String::from_utf8(ptr_out.stdout).unwrap();
        assert_eq!(
            text,
            format!(
                "version https://git-lfs.github.com/spec/v1\noid sha256:{digest}\nsize {}\n",
                bytes.len()
            )
        );
        (text, digest)
    };
    let (v1_ptr, v1_sha) = make_pointer(&v1);
    let (v2_ptr, v2_sha) = make_pointer(&v2);
    assert_ne!(v1_sha, v2_sha);
    fs::write(child_src.join("design/brand logo.bin"), &v1_ptr).unwrap();
    fs::write(child_src.join("child.txt"), "child-A\n").unwrap();
    git(&child_src, &["add", "."]);
    git(&child_src, &["commit", "-m", "child A with LFS asset"]);
    let commit_a = git(&child_src, &["rev-parse", "HEAD"]);
    let pointer_a_blob = git(&child_src, &["rev-parse", "HEAD:design/brand logo.bin"]);
    fs::write(child_src.join("design/brand logo.bin"), &v2_ptr).unwrap();
    fs::write(child_src.join("child.txt"), "child-B\n").unwrap();
    git(&child_src, &["commit", "-am", "child B advances main"]);
    let commit_b = git(&child_src, &["rev-parse", "HEAD"]);
    assert_ne!(commit_a, commit_b);

    // Build disposable parent project P pinning deps/shared to exact child commit A.
    let parent_src = temp.path().join("parent-project");
    fs::create_dir(&parent_src).unwrap();
    git(&parent_src, &["init", "-b", "main"]);
    fs::write(parent_src.join("README.md"), "parent-P\n").unwrap();
    fs::write(
        parent_src.join(".gitmodules"),
        "[submodule \"shared\"]\npath=deps/shared\nurl=../child-project.git\n",
    )
    .unwrap();
    git(&parent_src, &["add", "README.md", ".gitmodules"]);
    git(
        &parent_src,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{commit_a},deps/shared"),
        ],
    );
    git(&parent_src, &["commit", "-m", "parent P pins child A"]);
    let commit_p = git(&parent_src, &["rev-parse", "HEAD"]);

    let mut central = Runtime::start_with_clients(
        temp.path().join("central"),
        temp.path().join("central.sock"),
        None,
        Some(test_git::git_lfs_executable()),
    );
    let mut worker = Runtime::start_with_clients(
        temp.path().join("worker"),
        temp.path().join("worker.sock"),
        None,
        Some(test_git::git_lfs_executable()),
    );

    // Verify capabilities and official Git LFS client probe before scenario execution.
    let caps = exchange(
        &central.socket,
        &json!({"protocol_version":1,"request_id":"caps-combined","operation":"capabilities","params":{}}),
    );
    assert_eq!(caps["ok"], true, "{caps}");
    assert_eq!(
        caps["result"]["git"]["direct_submodules"],
        "committed_declarations_v1"
    );
    assert_eq!(
        caps["result"]["git"]["gitlink_protection"],
        "authorized_pin_update_v1"
    );
    assert_eq!(
        caps["result"]["git"]["historical_child_retention"],
        "authorized_commit_v1"
    );
    assert_eq!(caps["result"]["git"]["lfs"]["push"], true);
    assert_eq!(caps["result"]["git"]["lfs"]["read"], "verified_raw_v1");
    let probe = exchange(
        &central.socket,
        &json!({"protocol_version":1,"request_id":"probe-combined","operation":"lfs.probe","params":{}}),
    );
    assert_eq!(probe["ok"], true, "{probe}");
    assert_eq!(probe["result"]["strict_pointer"], true);

    // Register independently authorized parent and child repositories.
    let parent_repo = uuid::Uuid::new_v4().to_string();
    let child_repo = uuid::Uuid::new_v4().to_string();
    central.call(
        &parent_repo,
        "repo.register",
        json!({
            "identity":"parent-project","mode":"central","remote_url":parent_src,
            "allow_file_transport":true,"allowed_refs":["refs/heads/main"],
            "feature_profile":"no_attributes_v1"
        }),
    );
    central.call(
        &child_repo,
        "repo.register",
        json!({
            "identity":"child-project","mode":"central","remote_url":child_src,
            "allow_file_transport":true,"allowed_refs":["refs/heads/main"],
            "feature_profile":"lfs_v1"
        }),
    );
    worker.call(
        &parent_repo,
        "repo.register",
        json!({"identity":"parent-project","mode":"worker","feature_profile":"no_attributes_v1"}),
    );
    worker.call(
        &child_repo,
        "repo.register",
        json!({"identity":"child-project","mode":"worker","feature_profile":"lfs_v1"}),
    );

    // Retain parent P and discover its exact direct gitlink pin A.
    let parent_retained = central.call(
        &parent_repo,
        "repo.retain_ref",
        json!({"ref":"refs/heads/main"}),
    );
    assert_eq!(parent_retained["head"], oid(&commit_p));
    let submodules = central.call(&parent_repo, "submodules", json!({"commit":oid(&commit_p)}));
    assert_eq!(submodules["entries"].as_array().unwrap().len(), 1);
    assert_eq!(submodules["entries"][0]["path"], "deps/shared");
    assert_eq!(submodules["entries"][0]["oid"], oid(&commit_a));

    // Sync child (whose main is at B) and retain exact historical commit A.
    central.call(&child_repo, "repo.sync", json!({}));
    let child_retained = central.call(
        &child_repo,
        "repo.retain_commit",
        json!({"repository_identity":"child-project","commit":oid(&commit_a),"ref":"refs/heads/main"}),
    );
    assert_eq!(child_retained["commit"], oid(&commit_a));

    let seed_object = |base: &Path, sha: &str, bytes: &[u8]| {
        let dir = base.join(&sha[..2]).join(&sha[2..4]);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(sha), bytes).unwrap();
    };
    let central_child_lfs = central
        .root
        .join(format!("repositories/{child_repo}/objects.git/lfs/objects"));
    seed_object(&central_child_lfs, &v1_sha, &v1);
    seed_object(&central_child_lfs, &v2_sha, &v2);

    // Verify child A LFS inventory and central custody stream; v2 from B is denied for commit A.
    let inventory_a = central.call(
        &child_repo,
        "lfs.inventory",
        json!({"commit":oid(&commit_a)}),
    );
    assert_eq!(
        inventory_a["entries"],
        json!([{
            "path":{"encoding":"utf8","value":"design/brand logo.bin"},
            "mode":"100644","blob_oid":oid(&pointer_a_blob),
            "sha256":v1_sha,"size":v1.len()
        }])
    );
    let fetch_params = json!({
        "commit":oid(&commit_a),
        "inventory_sha256":inventory_a["inventory_sha256"],
        "source":{"kind":"retention","retention_handle":child_retained["retention_handle"]}
    });
    let fetched = central.call(&child_repo, "lfs.fetch", fetch_params.clone());
    assert_eq!(fetched["verified_bytes"], v1.len());

    let mut read_a = json!({
        "protocol_version":1,"request_id":"read-child-a","operation":"lfs.read",
        "repository_id":child_repo,"expected_binding_generation":1,"params":fetch_params
    });
    read_a["params"]["sha256"] = json!(v1_sha);
    let mut stream = UnixStream::connect(&central.socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    writeln!(stream, "{read_a}").unwrap();
    let mut reader = BufReader::new(stream);
    let mut header_line = String::new();
    reader.read_line(&mut header_line).unwrap();
    let header = aq_git_protocol::decode_response(header_line.as_bytes()).unwrap();
    assert!(header.ok);
    let expected_len = header.result.unwrap()["size"].as_u64().unwrap() as usize;
    assert_eq!(expected_len, v1.len());
    let mut streamed = vec![0_u8; expected_len];
    reader.read_exact(&mut streamed).unwrap();
    assert_eq!(streamed, v1);

    let mut read_b_on_a = read_a.clone();
    read_b_on_a["params"]["sha256"] = json!(v2_sha);
    assert_eq!(
        exchange(&central.socket, &read_b_on_a)["error"]["code"],
        "lfs_scope_denied"
    );

    // Export separate parent and child artifacts, stage child LFS bytes, and remove upstreams.
    let parent_artifact = central.call(
        &parent_repo,
        "artifact.export",
        json!({"base":oid(&commit_p),"source":oid(&commit_p),"retention_handle":parent_retained["retention_handle"]}),
    );
    let child_artifact = central.call(
        &child_repo,
        "artifact.export",
        json!({"base":oid(&commit_a),"source":oid(&commit_a),"retention_handle":child_retained["retention_handle"]}),
    );
    assert_eq!(child_artifact["lfs"]["objects"], 1);
    transfer(&central, &worker, &parent_artifact);
    transfer(&central, &worker, &child_artifact);
    let child_handle = child_artifact["artifact_handle"].as_str().unwrap();
    seed_object(
        &worker
            .root
            .join(format!("artifacts/incoming/{child_handle}/lfs/objects")),
        &v1_sha,
        &v1,
    );
    fs::remove_dir_all(&parent_src).unwrap();
    fs::remove_dir_all(&child_src).unwrap();

    // Restore parent P and child A independently on the cold worker without upstream access.
    worker.call(
        &parent_repo,
        "artifact.import",
        json!({"artifact_handle":parent_artifact["artifact_handle"]}),
    );
    worker.call(
        &child_repo,
        "artifact.import",
        json!({"artifact_handle":child_handle}),
    );
    let parent_ws = worker.call(
        &parent_repo,
        "workspace.create",
        json!({"base":oid(&commit_p)}),
    );
    let parent_ws_path = Path::new(parent_ws["path"].as_str().unwrap());
    assert_eq!(git(parent_ws_path, &["rev-parse", "HEAD"]), commit_p);
    assert_eq!(
        fs::read(parent_ws_path.join("README.md")).unwrap(),
        b"parent-P\n"
    );
    assert!(!parent_ws_path.join("deps/shared/child.txt").exists());

    let child_ws = worker.call(
        &child_repo,
        "workspace.create",
        json!({"base":oid(&commit_a)}),
    );
    let child_ws_path = Path::new(child_ws["path"].as_str().unwrap());
    assert_eq!(git(child_ws_path, &["rev-parse", "HEAD"]), commit_a);
    assert_eq!(
        fs::read(child_ws_path.join("child.txt")).unwrap(),
        b"child-A\n"
    );
    assert_eq!(
        fs::read_to_string(child_ws_path.join("design/brand logo.bin")).unwrap(),
        v1_ptr
    );
    let worker_inventory = worker.call(
        &child_repo,
        "lfs.inventory",
        json!({"commit":oid(&commit_a)}),
    );
    assert_eq!(
        worker_inventory["inventory_sha256"],
        inventory_a["inventory_sha256"]
    );
    let worker_custody = worker.root.join(format!(
        "repositories/{child_repo}/objects.git/lfs/objects/{}/{}/{v1_sha}",
        &v1_sha[..2],
        &v1_sha[2..4]
    ));
    assert_eq!(fs::read(worker_custody).unwrap(), v1);

    // Worker denies direct lfs.read and cross-repository queries stay isolated.
    assert_eq!(
        exchange(&worker.socket, &read_a)["error"]["code"],
        "lfs_scope_denied"
    );
    let cross_repo = exchange(
        &worker.socket,
        &json!({
            "protocol_version":1,"request_id":"cross-repo","operation":"lfs.inventory",
            "repository_id":parent_repo,"expected_binding_generation":1,
            "params":{"commit":oid(&commit_a)}
        }),
    );
    assert_eq!(cross_repo["ok"], false, "{cross_repo}");

    central.stop();
    worker.stop();
}
