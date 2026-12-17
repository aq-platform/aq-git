use super::*;
use std::{fs, io::Read, sync::Barrier};

struct Exchange<'a> {
    fixture: &'a Fixture,
    repository: String,
    attempt: String,
    operation: String,
}

impl Exchange<'_> {
    fn headers(&self) -> Vec<String> {
        vec![
            format!("AQ-Repository: {}", self.repository),
            format!("AQ-Base: {}", self.fixture.base),
            format!("AQ-Task-Ref: {}", self.fixture.grant().task_ref),
            format!("AQ-Try-Ref: refs/heads/aq-try/{}", self.attempt),
            "AQ-Max-Push-Bytes: 10000000".into(),
            format!("AQ-Operation: {}", self.operation),
            format!("AQ-Attempt: {}", self.attempt),
            "AQ-Binding-Generation: 1".into(),
        ]
    }

    fn call(
        &self,
        method: &str,
        route: &str,
        headers: &[String],
        body: &[u8],
        length: usize,
    ) -> (u16, String, Vec<u8>) {
        let mut socket = UnixStream::connect(&self.fixture.http_socket).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        write!(
            socket,
            "{method} /{}/aq-lfs/{route} HTTP/1.1\r\nHost: fixture\r\nContent-Length: {length}\r\n",
            self.repository
        )
        .unwrap();
        for header in self.headers().iter().chain(headers) {
            write!(socket, "{header}\r\n").unwrap();
        }
        write!(socket, "\r\n").unwrap();
        if let Err(error) = socket.write_all(body) {
            assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
        }
        let _ = socket.shutdown(Shutdown::Write);
        let mut reader = BufReader::new(socket);
        let mut response = String::new();
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            response.push_str(&line);
        }
        let status = response.split_whitespace().nth(1).unwrap().parse().unwrap();
        let length: usize = response
            .lines()
            .find_map(|line| line.strip_prefix("Content-Length: "))
            .unwrap()
            .parse()
            .unwrap();
        let mut bytes = vec![0; length];
        reader.read_exact(&mut bytes).unwrap();
        (status, response, bytes)
    }

    fn post(&self, route: &str, value: &Value) -> (u16, String, Vec<u8>) {
        let body = serde_json::to_vec(value).unwrap();
        self.call(
            "POST",
            route,
            &["Content-Type: application/json".into()],
            &body,
            body.len(),
        )
    }

    fn upload(
        &self,
        source: &str,
        sha256: &str,
        size: usize,
        body: &[u8],
        length: usize,
    ) -> (u16, Vec<u8>) {
        let (status, _, answer) = self.call(
            "PUT",
            &format!("objects/{sha256}"),
            &[
                "Content-Type: application/octet-stream".into(),
                format!("AQ-LFS-Source: {source}"),
                format!("AQ-LFS-Size: {size}"),
            ],
            body,
            length,
        );
        (status, answer)
    }

    fn peer(&self, args: &[&str]) -> std::process::Output {
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../protocol/v1/examples/source-exchange/peer.py");
        Command::new("python3")
            .arg(script)
            .arg("--socket")
            .arg(&self.fixture.http_socket)
            .args([
                "--repository",
                &self.repository,
                "--attempt",
                &self.attempt,
                "--generation",
                "1",
                "--base",
                &self.fixture.base,
                "--task-ref",
                &self.fixture.grant().task_ref,
                "--try-ref",
                &format!("refs/heads/aq-try/{}", self.attempt),
                "--operation",
                &self.operation,
            ])
            .args(args)
            .output()
            .unwrap()
    }
    fn push(&self, work: &Path, refs: &[&str]) -> std::process::Output {
        let config: Vec<_> = self
            .headers()
            .iter()
            .flat_map(|header| ["-c".into(), format!("http.extraHeader={header}")])
            .collect();
        let args = config
            .iter()
            .map(String::as_str)
            .chain(["push", "-q", "origin"])
            .chain(refs.iter().copied())
            .collect::<Vec<_>>();
        git_in(work, &args)
    }
}

fn digest(path: &Path) -> String {
    let answer = Command::new("sha256sum").arg(path).output().unwrap();
    assert!(answer.status.success());
    String::from_utf8(answer.stdout)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .into()
}

fn official_pointer(path: &Path, size: usize) -> (String, String) {
    let sha256 = digest(path);
    let answer = Command::new(crate::test_git::git_lfs_executable())
        .env_clear()
        .args(["pointer", "--file", path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(answer.status.success(), "{:?}", answer.stderr);
    let text = String::from_utf8(answer.stdout).unwrap();
    assert_eq!(
        text,
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{sha256}\nsize {size}\n")
    );
    (text, sha256)
}

fn stage_bundle(f: &Fixture, work: &Path, tip: &str) -> Value {
    let handle = new_id();
    let transfer = new_id();
    let reference = format!("refs/aq-git/transfers/{transfer}");
    git(work, &["update-ref", &reference, tip]);
    let incoming = f
        .temp
        .path()
        .join(format!("state/artifacts/incoming/{handle}"));
    fs::create_dir_all(&incoming).unwrap();
    let bundle = incoming.join("objects.bundle");
    git(
        work,
        &["bundle", "create", bundle.to_str().unwrap(), &reference],
    );
    fs::write(incoming.join("manifest.json"), json!({
        "format_version":1,"repository_id":f.repository,"repository_identity":"fixture","binding_generation":1,
        "transfer_id":transfer,"object_format":"sha1","base":oid(&f.base),"source":oid(tip),"prerequisites":[],
        "bundle_size":bundle.metadata().unwrap().len(),"bundle_sha256":digest(&bundle),"producer_installation_id":new_id(),
        "reference_only":false
    }).to_string()).unwrap();
    json!({"artifact_handle":handle,"source":oid(tip)})
}

fn clean(f: &Fixture) -> Value {
    let answer = f.call("maintenance", true, json!({"kind":"lfs"}));
    assert_eq!(answer["ok"], true, "{answer}");
    answer["result"].clone()
}

fn release(f: &Fixture, handle: &Value) {
    let record = f.call("retention.inspect", false, json!({"handle_id":handle}));
    assert_eq!(record["ok"], true, "{record}");
    let answer = f.call(
        "retention.release",
        true,
        json!({
            "handle_id":handle,"expected_generation":record["result"]["generation"],
            "refs":record["result"]["refs"],"reason":"fixture consumer released"
        }),
    );
    assert_eq!(answer["ok"], true, "{answer}");
}

fn inventory(f: &Fixture, commit: &str) -> Value {
    let answer = rpc(
        &f.json_socket,
        json!({
            "protocol_version":1,"request_id":"inventory","operation":"lfs.inventory",
            "repository_id":f.repository,"expected_binding_generation":1,"params":{"commit":oid(commit)}
        }),
    );
    assert_eq!(answer["ok"], true, "{answer}");
    answer["result"].clone()
}

#[test]
fn source_exchange_keeps_intermediate_assets_until_the_backup_releases() {
    let f = Fixture::new();
    let caps = f.call("capabilities", false, json!({}));
    assert_eq!(
        caps["result"]["git"]["lfs"]["source_exchange"],
        "verified_range_v1"
    );
    let exchange = Exchange {
        fixture: &f,
        repository: f.repository.clone(),
        attempt: new_id(),
        operation: new_id(),
    };
    let grant = f.grant();
    let worker = f.clone_main("lfs-worker", &grant);
    let task = grant.task_ref;
    let try_ref = format!("refs/heads/aq-try/{}", exchange.attempt);
    let prior = f.commit(&worker, "prior.txt", "prior accepted task\n");
    let task_spec = format!("HEAD:{task}");
    let try_spec = format!("HEAD:{try_ref}");
    f.ok(&worker, &f.grant(), &["push", "-q", "origin", &task_spec]);

    let original = (0_u8..=255).collect::<Vec<_>>().repeat(4096);
    let mut edited = original.clone();
    edited.extend_from_slice(b"revision 2");
    let bytes_file = f.temp.path().join("asset");
    fs::write(&bytes_file, &original).unwrap();
    let (original_pointer, original_hash) = official_pointer(&bytes_file, original.len());
    fs::write(&bytes_file, &edited).unwrap();
    let (edited_pointer, edited_hash) = official_pointer(&bytes_file, edited.len());
    let asset = "design/brand logo.bin";
    fs::create_dir(worker.join("design")).unwrap();
    fs::write(
        worker.join("design/.gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    f.commit(&worker, asset, &original_pointer);
    let edit = f.commit(&worker, asset, &edited_pointer);
    git(&worker, &["revert", "--no-edit", &edit]);
    let revert = git(&worker, &["rev-parse", "HEAD"]);
    let candidate = stage_bundle(&f, &worker, &revert);

    let (status, _, negotiation) = exchange.post("candidate", &candidate);
    assert_eq!(status, 409, "{}", String::from_utf8_lossy(&negotiation));
    let pending: Value = serde_json::from_slice(&negotiation).unwrap();
    let example = exchange.peer(&[
        "candidate",
        candidate["artifact_handle"].as_str().unwrap(),
        &revert,
    ]);
    assert_eq!(example.status.code(), Some(2), "{:?}", example.stderr);
    assert_eq!(
        serde_json::from_slice::<Value>(&example.stdout).unwrap(),
        pending
    );
    let details = &pending["error"]["details"];
    assert_eq!(pending["operation_state"], "pending");
    assert_eq!(details["repository_id"], f.repository);
    assert_eq!(details["attempt_id"], exchange.attempt);
    assert_eq!(details["operation_id"], exchange.operation);
    assert_eq!(details["binding_generation"], 1);
    assert_eq!(details["base"], oid(&f.base));
    assert_eq!(details["source"], oid(&revert));
    assert_eq!(details["missing"].as_array().unwrap().len(), 2);

    let tampered = Exchange {
        fixture: &f,
        repository: f.repository.clone(),
        attempt: new_id(),
        operation: exchange.operation.clone(),
    };
    assert_eq!(
        tampered
            .upload(&revert, &original_hash, original.len(), &[], 0)
            .0,
        403
    );
    assert_eq!(
        exchange
            .upload(&edit, &original_hash, original.len(), &[], 0)
            .0,
        403
    );
    assert_eq!(
        exchange
            .upload(&revert, &original_hash, original.len() - 1, &[], 0)
            .0,
        403
    );
    assert_eq!(
        exchange
            .upload(
                &revert,
                &original_hash,
                original.len(),
                &original[..4096],
                original.len()
            )
            .0,
        422
    );
    let mut damaged = original.clone();
    damaged[0] = 1;
    assert_eq!(
        exchange
            .upload(
                &revert,
                &original_hash,
                original.len(),
                &damaged,
                original.len()
            )
            .0,
        422
    );

    let (a, b) = std::thread::scope(|scope| {
        let one = scope.spawn(|| {
            exchange.upload(
                &revert,
                &original_hash,
                original.len(),
                &original,
                original.len(),
            )
        });
        let two = scope.spawn(|| {
            exchange.upload(
                &revert,
                &original_hash,
                original.len(),
                &original,
                original.len(),
            )
        });
        (one.join().unwrap(), two.join().unwrap())
    });
    assert_eq!(a.0, 200);
    assert_eq!(a, b);
    let uploaded: Value = serde_json::from_slice(&a.1).unwrap();
    assert_eq!(uploaded["sha256"], original_hash);
    assert_eq!(uploaded["size"], original.len());
    assert_eq!(uploaded["source"], oid(&revert));

    // The tip contains the original object. The edit is required by history.
    let (status, _, pending) = exchange.post("candidate", &candidate);
    assert_eq!(status, 409);
    let pending: Value = serde_json::from_slice(&pending).unwrap();
    assert_eq!(
        pending["error"]["details"]["missing"],
        json!([{"sha256":edited_hash,"size":edited.len()}])
    );
    assert!(
        !exchange
            .push(&worker, &[&task_spec, &try_spec])
            .status
            .success()
    );
    let refused = f.rejected(&worker, &f.grant(), &["push", "origin", &task_spec]);
    assert!(refused.contains("verified candidate receipt"), "{refused}");
    assert_eq!(f.ref_show(&task), oid(&prior));
    assert_eq!(f.ref_show(&try_ref), Value::Null);
    assert_eq!(
        git(&worker, &["show", &format!("{edit}:{asset}")]),
        edited_pointer.trim_end()
    );

    assert_eq!(
        exchange
            .upload(&revert, &edited_hash, edited.len(), &edited, edited.len())
            .0,
        200
    );
    let example = exchange.peer(&[
        "upload",
        &revert,
        &edited_hash,
        bytes_file.to_str().unwrap(),
    ]);
    assert!(example.status.success(), "{:?}", example.stderr);
    let verified: Value = serde_json::from_slice(&example.stdout).unwrap();
    assert_eq!(verified["sha256"], edited_hash);
    assert_eq!(verified["size"], edited.len());
    let first_race = Barrier::new(2);
    let (accepted, _) = std::thread::scope(|scope| {
        let maintenance = scope.spawn(|| {
            first_race.wait();
            clean(&f)
        });
        first_race.wait();
        (
            exchange.post("candidate", &candidate),
            maintenance.join().unwrap(),
        )
    });
    assert_eq!(accepted.0, 200, "{}", String::from_utf8_lossy(&accepted.2));
    let receipt: Value = serde_json::from_slice(&accepted.2).unwrap();
    assert_eq!(receipt["operation_state"], "complete");
    assert_eq!(receipt["result"]["lfs"]["objects"], 2);
    assert_eq!(receipt["result"]["source"], oid(&revert));
    assert_eq!(exchange.post("candidate", &candidate).2, accepted.2);
    assert_eq!(
        exchange
            .upload(
                &revert,
                &original_hash,
                original.len(),
                &original,
                original.len()
            )
            .1,
        a.1
    );
    let different_operation = Exchange {
        fixture: &f,
        repository: f.repository.clone(),
        attempt: exchange.attempt.clone(),
        operation: new_id(),
    };
    assert_eq!(different_operation.post("candidate", &candidate).0, 403);
    let push = exchange.push(&worker, &[&task_spec, &try_spec]);
    assert!(
        push.status.success(),
        "{}",
        String::from_utf8_lossy(&push.stderr)
    );
    assert_eq!(f.ref_show(&task), oid(&revert));
    assert_eq!(f.ref_show(&try_ref), oid(&revert));

    let source_handle = &receipt["result"]["retention_handle"];
    let capture_race = Barrier::new(2);
    let backup = std::thread::scope(|scope| {
        let maintenance = scope.spawn(|| {
            capture_race.wait();
            clean(&f)
        });
        capture_race.wait();
        let backup = f.call(
            "artifact.export",
            true,
            json!({
                "source":oid(&revert),"base":oid(&f.base),"retention_handle":source_handle,
                "caller_correlation":{"purpose":"backup"}
            }),
        );
        maintenance.join().unwrap();
        backup
    });
    assert_eq!(backup["ok"], true, "{backup}");
    let backup_handle = &backup["result"]["retention_handle"];
    release(&f, source_handle);
    assert_eq!(clean(&f)["removed_objects"], 0);
    for name in [&task, &try_ref] {
        let deleted = f.call(
            "ref.delete",
            true,
            json!({"ref":name,"remote":false,"expected_old":oid(&revert)}),
        );
        assert_eq!(deleted["ok"], true, "{deleted}");
    }
    assert_eq!(clean(&f)["removed_objects"], 0);

    for (commit, sha256, pointer, bytes) in [
        (&edit, &edited_hash, &edited_pointer, &edited),
        (&revert, &original_hash, &original_pointer, &original),
    ] {
        let inv = inventory(&f, commit);
        let blob_oid = git(&worker, &["rev-parse", &format!("{commit}:{asset}")]);
        assert_eq!(
            git(&worker, &["cat-file", "blob", &blob_oid]),
            pointer.trim_end()
        );
        assert_eq!(
            inv["entries"],
            json!([{
                "path":{"encoding":"utf8","value":asset},"mode":"100644","blob_oid":oid(&blob_oid),
                "sha256":sha256,"size":bytes.len()
            }])
        );
        let read = json!({
            "commit":oid(commit),"retention_handle":backup_handle,"inventory_sha256":inv["inventory_sha256"],
            "sha256":sha256,"size":bytes.len()
        });
        let (status, head, raw) = exchange.post("read", &read);
        assert_eq!(status, 200);
        assert!(head.contains(&format!("AQ-Attempt: {}\r\n", exchange.attempt)));
        assert!(head.contains(&format!("AQ-LFS-SHA256: {sha256}\r\n")));
        assert_eq!(&raw, bytes);
        let output = f.temp.path().join(format!("restored-{commit}"));
        let example = exchange.peer(&[
            "read",
            commit,
            backup_handle.as_str().unwrap(),
            inv["inventory_sha256"].as_str().unwrap(),
            sha256,
            &bytes.len().to_string(),
            output.to_str().unwrap(),
        ]);
        assert!(example.status.success(), "{:?}", example.stderr);
        assert_eq!(fs::read(output).unwrap().as_slice(), bytes);
        let mut forged = read.clone();
        forged["size"] = json!(1);
        assert_eq!(exchange.post("read", &forged).0, 403);

        let other = new_id();
        assert_eq!(
            register(&f.json_socket, &f.remote, &other, json!({}))["ok"],
            true
        );
        let denied = Exchange {
            fixture: &f,
            repository: other,
            attempt: exchange.attempt.clone(),
            operation: exchange.operation.clone(),
        };
        assert_eq!(denied.post("read", &read).0, 403);
    }

    for output in [a.1.as_slice(), accepted.2.as_slice()] {
        assert!(!String::from_utf8_lossy(output).contains(f.temp.path().to_str().unwrap()));
    }
    release(&f, backup_handle);
    assert_eq!(clean(&f)["removed_objects"], 2);
    assert_eq!(clean(&f)["removed_objects"], 0);
}
