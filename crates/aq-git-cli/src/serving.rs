use super::socket::{Admission, serve_connection};
use super::*;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::sync::atomic::{AtomicBool, Ordering};

const RUNTIME_DIR: &str = "/run/aq-git";

pub(super) fn run_server(
    args: Args,
    state: Option<StateRoot>,
    runtime: tokio::runtime::Runtime,
) -> CliResult<i32> {
    args.state_dir
        .as_ref()
        .ok_or("serve requires --state-dir")?;
    let socket = args.listen.as_ref().ok_or("serve requires --listen PATH")?;
    let service = direct_service(
        state.unwrap(),
        args.git_executable,
        args.git_lfs_executable,
        args.credential_profiles,
    )?;
    let service = Arc::new(service);
    let runtime_dir = std::path::Path::new(RUNTIME_DIR);
    let git_http = args
        .git_http_socket
        .as_deref()
        .map(|path| start_git_http(path, service.clone(), runtime_dir))
        .transpose()?;
    let sweeper = start_temp_pack_sweeper(service.clone())?;
    let health = crate::health::HealthMonitor::start(service.clone())?;
    let served = runtime.block_on(serve(
        socket,
        service,
        runtime_dir,
        warm_pending_import_index,
    ));
    health.stop();
    sweeper.stop();
    if let Some((server, path, identity)) = git_http {
        stop_git_http(server, &path, identity);
    }
    served?;
    Ok(0)
}

fn warm_pending_import_index(service: Arc<RepositoryService>, stop: Arc<AtomicBool>) {
    let start = std::time::Instant::now();
    match service.index_pending_imports(|| stop.load(Ordering::Relaxed)) {
        Ok(true) => eprintln!(
            "{}",
            json!({"event":"pending_import_index_ready","elapsed_ms":start.elapsed().as_millis()})
        ),
        Err(error) => eprintln!(
            "{}",
            json!({"event":"pending_import_index_failed","error_code":error.code})
        ),
        Ok(false) => {}
    }
}
/// Removes stale pool temporary packs on start and then every configured
/// interval, reporting each sweep as one JSON line in the service log (stderr).
struct TempPackSweeper {
    stop: std::sync::mpsc::Sender<()>,
    thread: std::thread::JoinHandle<()>,
}
impl TempPackSweeper {
    fn stop(self) {
        drop(self.stop);
        let _ = self.thread.join();
    }
}
fn start_temp_pack_sweeper(
    service: Arc<RepositoryService>,
) -> Result<TempPackSweeper, Box<dyn std::error::Error>> {
    // Refuse an invalid configuration at startup rather than sweeping with a guess.
    let mut config = service.temp_pack_sweep_config()?;
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let thread = std::thread::Builder::new()
        .name("temp-pack-sweep".into())
        .spawn(move || {
            let mut trigger = "start";
            loop {
                match service.sweep_stale_temp_packs() {
                    Ok(report) => eprintln!(
                        "{}",
                        json!({"event":"temp_pack_sweep","trigger":trigger,"max_age_secs":config.max_age_secs,
                            "pools_scanned":report.pools_scanned,"files_removed":report.files_removed,
                            "bytes_removed":report.bytes_removed,"files_kept_open":report.files_kept_open,
                            "staging_directories_removed":report.staging_directories_removed,"errors":report.errors})
                    ),
                    Err(error) => eprintln!(
                        "{}",
                        json!({"event":"temp_pack_sweep","trigger":trigger,"error_code":error.code,"message":error.message})
                    ),
                }
                trigger = "periodic";
                match stopped.recv_timeout(config.interval()) {
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    _ => return,
                }
                if let Ok(current) = service.temp_pack_sweep_config() {
                    config = current;
                }
            }
        })?;
    Ok(TempPackSweeper { stop, thread })
}
async fn serve(
    path: &std::path::Path,
    service: Arc<RepositoryService>,
    runtime_dir: &std::path::Path,
    warm_index: impl FnOnce(Arc<RepositoryService>, Arc<AtomicBool>) + Send + 'static,
) -> Result<(), Box<dyn std::error::Error>> {
    let path = absolute_path(path)?;
    let path = path.as_path();
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let listener = bind_service_socket(path, &service, runtime_dir).await?;
    let bound_metadata = std::fs::symlink_metadata(path)?;
    let stop_index = Arc::new(AtomicBool::new(false));
    let index_task = {
        let service = service.clone();
        let stop = stop_index.clone();
        tokio::task::spawn_blocking(move || warm_index(service, stop))
    };
    let limits = service.repositories.runner.limits();
    let connections = super::socket::semaphore(limits.max_connections);
    let admission = Admission::new(limits);
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _=interrupt.recv()=>break,
            _=terminate.recv()=>break,
            Some(_)=tasks.join_next(),if !tasks.is_empty()=>{},
            accepted=listener.accept()=>{
                let(stream,_)=accepted?;
                let Ok(connection)=connections.clone().try_acquire_owned() else {
                    let response=Response::failure("","overloaded","Connection limit reached",json!({}));
                    if let Ok(mut bytes)=serde_json::to_vec(&response){bytes.push(b'\n');let _=stream.try_write(&bytes);}
                    continue;
                };
                let service=service.clone();
                let admission=admission.clone();
                tasks.spawn(async move {
                    let _connection=connection;
                    serve_connection(stream,service,admission).await;
                });
            }
        }
    }
    drop(listener);
    stop_index.store(true, Ordering::Relaxed);
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    if index_task.await.is_err() {
        eprintln!(
            "{}",
            json!({"event":"pending_import_index_failed","error_code":"index_worker_failed"})
        );
    }
    let current = std::fs::symlink_metadata(path)?;
    if identity(&current) != identity(&bound_metadata) {
        return Err("Bound socket path was replaced; refusing to remove replacement".into());
    }
    std::fs::remove_file(path)?;
    service.root.write_json("service-socket.json",&json!({"active":false,"path":path,"device":bound_metadata.dev(),"inode":bound_metadata.ino()}))?;
    Ok(())
}
async fn bind_service_socket(
    path: &std::path::Path,
    service: &RepositoryService,
    runtime_dir: &std::path::Path,
) -> CliResult<tokio::net::UnixListener> {
    remove_stale_socket(path, service, runtime_dir).await?;
    let listener = tokio::net::UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    let bound = std::fs::symlink_metadata(path)?;
    service.root.write_json(
        "service-socket.json",
        &json!({"active":true,"path":path,"device":bound.dev(),"inode":bound.ino()}),
    )?;
    Ok(listener)
}
fn absolute_path(path: &std::path::Path) -> std::io::Result<PathBuf> {
    Ok(if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    })
}
async fn remove_stale_socket(
    path: &std::path::Path,
    service: &RepositoryService,
    runtime_dir: &std::path::Path,
) -> CliResult<()> {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return Ok(());
    };
    if !metadata.file_type().is_socket() {
        return Err("Refusing to replace a non-socket path".into());
    }
    match tokio::time::timeout(
        std::time::Duration::from_millis(250),
        tokio::net::UnixStream::connect(path),
    )
    .await
    {
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::ConnectionRefused => {}
        _ => return Err("Refusing to replace a live or unverified socket".into()),
    }
    if !in_runtime_dir(path, runtime_dir) {
        let owner: Option<serde_json::Value> = service.root.read_json("service-socket.json")?;
        if !owner
            .as_ref()
            .is_some_and(|o| o["active"] == true && owns_socket(o, path, &metadata))
        {
            return Err("Stale socket is not recorded as owned by this state root".into());
        }
    }
    unlink_unchanged_socket(path, &metadata)
}
fn unlink_unchanged_socket(path: &std::path::Path, metadata: &std::fs::Metadata) -> CliResult<()> {
    let rechecked = std::fs::symlink_metadata(path)?;
    if identity(&rechecked) != identity(metadata) {
        return Err("Socket changed during ownership verification".into());
    }
    std::fs::remove_file(path)?;
    Ok(())
}
/// The running endpoint, its socket path and the (device, inode) it bound.
type GitHttpHandle = (aq_git_core::git_http::GitHttpServer, PathBuf, (u64, u64));
/// Binds the Git smart-HTTP socket with the same ownership rules as the JSON
/// socket: stale sockets in the private runtime directory may be replaced even
/// when their recorded identity was lost or changed across a reboot.
fn start_git_http(
    path: &std::path::Path,
    service: Arc<RepositoryService>,
    runtime_dir: &std::path::Path,
) -> Result<GitHttpHandle, Box<dyn std::error::Error>> {
    let path = absolute_path(path)?;
    if let Ok(metadata) = std::fs::symlink_metadata(&path) {
        if !metadata.file_type().is_socket() {
            return Err("Refusing to replace a non-socket path".into());
        }
        if !matches!(
            std::os::unix::net::UnixStream::connect(&path),
            Err(ref e) if e.kind() == std::io::ErrorKind::ConnectionRefused
        ) {
            return Err("Refusing to replace a live or unverified socket".into());
        }
        if !in_runtime_dir(&path, runtime_dir) {
            let owner: Option<serde_json::Value> =
                service.root.read_json("git-http-socket.json")?;
            if !owner
                .as_ref()
                .is_some_and(|o| owns_socket(o, &path, &metadata))
            {
                return Err(
                    "Stale Git HTTP socket is not recorded as owned by this state root".into(),
                );
            }
        }
        unlink_unchanged_socket(&path, &metadata)?;
    }
    let listener = std::os::unix::net::UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    let bound = std::fs::symlink_metadata(&path)?;
    let identity = identity(&bound);
    service.root.write_json(
        "git-http-socket.json",
        &json!({"path":path,"device":identity.0,"inode":identity.1}),
    )?;
    let server =
        aq_git_core::git_http::GitHttpServer::start(service, listener, std::env::current_exe()?)?;
    Ok((server, path, identity))
}
fn stop_git_http(
    server: aq_git_core::git_http::GitHttpServer,
    path: &std::path::Path,
    bound_identity: (u64, u64),
) {
    server.stop();
    // Remove only the socket this process bound, never a replacement.
    if std::fs::symlink_metadata(path).is_ok_and(|m| identity(&m) == bound_identity) {
        let _ = std::fs::remove_file(path);
    }
}

fn in_runtime_dir(path: &std::path::Path, runtime_dir: &std::path::Path) -> bool {
    // Compare resolved parents, so aliases work but `..` and symlink escapes
    // cannot extend recovery to a socket outside aq-git's runtime directory.
    path.parent()
        .and_then(|parent| std::fs::canonicalize(parent).ok())
        .zip(std::fs::canonicalize(runtime_dir).ok())
        .is_some_and(|(parent, runtime)| parent == runtime)
}

fn identity(metadata: &std::fs::Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}
fn owns_socket(
    owner: &serde_json::Value,
    path: &std::path::Path,
    metadata: &std::fs::Metadata,
) -> bool {
    owner["path"].as_str() == path.to_str()
        && owner["device"].as_u64().zip(owner["inode"].as_u64()) == Some(identity(metadata))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn capabilities_respond_while_pending_import_index_is_building() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("service.sock");
        let state = temp.path().join("state");
        let service = Arc::new(RepositoryService::open(&state).unwrap());
        let (index_started, started) = tokio::sync::oneshot::channel();
        let (resume_index, resume) = tokio::sync::oneshot::channel();
        let server = serve(&path, service, temp.path(), move |_, _| {
            index_started.send(()).unwrap();
            let _ = resume.blocking_recv();
        });
        tokio::pin!(server);
        let probe = async {
            started.await.unwrap();
            let request = decode_request(br#"{"protocol_version":1,"request_id":"ready","operation":"capabilities","params":{}}"#).unwrap();
            let response = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                client(path.clone(), &request),
            )
            .await
            .expect("capabilities needs to respond within the caller deadline")
            .unwrap();
            assert!(response.ok);
            resume_index.send(()).unwrap();
        };
        tokio::select! {
            () = probe => {}
            result = &mut server => panic!("service exited before the readiness probe: {result:?}"),
        }
    }

    async fn assert_serves(
        listener: tokio::net::UnixListener,
        http: &Path,
        service: Arc<RepositoryService>,
    ) {
        let socket = listener
            .local_addr()
            .unwrap()
            .as_pathname()
            .unwrap()
            .to_path_buf();
        let serving = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let admission = Admission::new(service.repositories.runner.limits());
            serve_connection(stream, service, admission).await;
        });
        let request = decode_request(
            br#"{"protocol_version":1,"request_id":"restarted","operation":"capabilities","params":{}}"#,
        ).unwrap();
        assert!(client(socket, &request).await.unwrap().ok);
        serving.await.unwrap();

        let mut stream = tokio::net::UnixStream::connect(http).await.unwrap();
        stream
            .write_all(b"GET /x/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        // A request without a grant reaches the HTTP handler and is rejected.
        assert!(reply.starts_with("HTTP/1.1 400 "), "{reply}");
    }

    #[tokio::test]
    async fn stopped_server_sockets_rebind_and_serve_without_matching_records() {
        let _no_concurrent_git_spawn = GIT_SPAWN_TEST_LOCK.lock().await;
        for missing_records in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let runtime = temp.path().join("run");
            std::fs::create_dir(&runtime).unwrap();
            let socket = runtime.join("central.sock");
            let http = runtime.join("git-http.sock");
            let state = temp.path().join("state");
            let service = Arc::new(RepositoryService::open(&state).unwrap());
            let (server, _, _) = start_git_http(&http, service.clone(), &runtime).unwrap();
            let listener = bind_service_socket(&socket, &service, &runtime)
                .await
                .unwrap();
            // Stop both listeners without unlinking, as after an unclean shutdown.
            drop(listener);
            server.stop();
            for (path, record) in [
                (&socket, "service-socket.json"),
                (&http, "git-http-socket.json"),
            ] {
                assert_eq!(
                    std::os::unix::net::UnixStream::connect(path)
                        .unwrap_err()
                        .kind(),
                    std::io::ErrorKind::ConnectionRefused
                );
                if missing_records {
                    std::fs::remove_file(state.join(record)).unwrap();
                } else {
                    let metadata = std::fs::symlink_metadata(path).unwrap();
                    // Simulate a device changing across a boot and an inactive record.
                    service.root.write_json(record, &json!({"active":false,"path":path,"device":metadata.dev().wrapping_add(1),"inode":metadata.ino()})).unwrap();
                }
            }
            drop(service);
            let service = Arc::new(RepositoryService::open(&state).unwrap());
            let (server, path, bound) = start_git_http(&http, service.clone(), &runtime).unwrap();
            let listener = bind_service_socket(&socket, &service, &runtime)
                .await
                .unwrap();
            for (path, record) in [
                (&socket, "service-socket.json"),
                (&http, "git-http-socket.json"),
            ] {
                let owner = service
                    .root
                    .read_json::<serde_json::Value>(record)
                    .unwrap()
                    .unwrap();
                assert!(owns_socket(
                    &owner,
                    path,
                    &std::fs::symlink_metadata(path).unwrap()
                ));
                assert_eq!(
                    std::fs::symlink_metadata(path)
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600
                );
            }
            assert_eq!(
                service
                    .root
                    .read_json::<serde_json::Value>("service-socket.json")
                    .unwrap()
                    .unwrap()["active"],
                true
            );
            assert_serves(listener, &http, service).await;
            stop_git_http(server, &path, bound);
        }
    }

    #[tokio::test]
    async fn live_runtime_sockets_are_refused_even_without_records() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = temp.path().join("run");
        std::fs::create_dir(&runtime).unwrap();
        let service = Arc::new(RepositoryService::open(temp.path().join("state")).unwrap());
        for (name, record) in [
            ("central.sock", "service-socket.json"),
            ("git-http.sock", "git-http-socket.json"),
        ] {
            let path = runtime.join(name);
            let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
            let before = std::fs::symlink_metadata(&path).unwrap();
            let error = if record == "service-socket.json" {
                bind_service_socket(&path, &service, &runtime)
                    .await
                    .err()
                    .unwrap()
            } else {
                start_git_http(&path, service.clone(), &runtime)
                    .err()
                    .unwrap()
            };
            assert!(
                error.to_string().contains("live or unverified socket"),
                "{error}"
            );
            assert_eq!(
                identity(&std::fs::symlink_metadata(&path).unwrap()),
                identity(&before)
            );
            assert!(std::os::unix::net::UnixStream::connect(&path).is_ok());
            drop(listener);
        }
    }

    #[tokio::test]
    async fn unowned_stale_sockets_outside_runtime_are_refused() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = temp.path().join("run");
        std::fs::create_dir(&runtime).unwrap();
        std::os::unix::fs::symlink(temp.path(), runtime.join("outside")).unwrap();
        let service = Arc::new(RepositoryService::open(temp.path().join("state")).unwrap());
        for path in [
            temp.path().join("direct.sock"),
            runtime.join("../escape.sock"),
            runtime.join("outside/symlink.sock"),
        ] {
            let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
            let before = std::fs::symlink_metadata(&path).unwrap();
            drop(listener);
            let json_error = bind_service_socket(&path, &service, &runtime)
                .await
                .unwrap_err();
            let http_error = start_git_http(&path, service.clone(), &runtime)
                .err()
                .unwrap();
            assert!(json_error.to_string().contains("not recorded as owned"));
            assert!(http_error.to_string().contains("not recorded as owned"));
            assert_eq!(
                identity(&std::fs::symlink_metadata(&path).unwrap()),
                identity(&before)
            );
        }
    }
}
