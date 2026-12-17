use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Child, Command, Stdio},
};

pub struct HttpsRemote {
    pub temp: tempfile::TempDir,
    child: Child,
    port: u16,
    proxy: u16,
}
impl HttpsRemote {
    pub fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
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
            .arg(temp.path().join("key.pem"))
            .arg("-out")
            .arg(temp.path().join("cert.pem"))
            .output()
            .unwrap();
        assert!(
            cert.status.success(),
            "fixture TLS certificate generation failed"
        );
        fs::write(temp.path().join("token"), "synthetic_https_fixture_token").unwrap();
        fs::set_permissions(temp.path().join("token"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::copy(
            temp.path().join("token"),
            temp.path().join("accepted-token"),
        )
        .unwrap();
        let mut child = Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/support/https_server.py"
            ))
            .arg(temp.path())
            .arg(crate::test_git::executable())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let mut ports = line.split_whitespace();
        let port = ports.next().expect("HTTPS fixture port").parse().unwrap();
        let proxy = ports
            .next()
            .expect("HTTPS fixture proxy port")
            .parse()
            .unwrap();
        Self {
            temp,
            child,
            port,
            proxy,
        }
    }
    pub fn attach(&self, remote: &Path) {
        // The server serves a private link to the fixture's bare repository.
        std::os::unix::fs::symlink(remote, self.temp.path().join("repo.git")).unwrap();
    }
    pub fn url(&self) -> String {
        format!("https://127.0.0.1:{}/repo.git", self.port)
    }
    pub fn profile(&self) -> Value {
        json!({"kind":"https_token","remote_url":self.url(),"token_path":self.temp.path().join("token")})
    }
    #[allow(dead_code)]
    pub fn executable(&self) -> std::path::PathBuf {
        self.temp.path().join("git-with-fixture-ca")
    }
    #[allow(dead_code)]
    pub fn app_url(&self) -> &str {
        "https://github.com/fixture/authorized.git"
    }
    #[allow(dead_code)]
    pub fn cert_path(&self) -> std::path::PathBuf {
        self.temp.path().join("cert.pem")
    }
    #[allow(dead_code)]
    pub fn proxy_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.proxy)
    }
    #[allow(dead_code)]
    pub fn set_mode(&self, mode: &str) {
        fs::write(self.temp.path().join("lfs-mode"), mode).unwrap();
    }
    #[allow(dead_code)]
    pub fn set_interrupt_oid(&self, oid: Option<&str>) {
        let path = self.temp.path().join("lfs-interrupt-oid");
        match oid {
            Some(oid) => fs::write(path, oid).unwrap(),
            None => {
                let _ = fs::remove_file(path);
            }
        }
    }
    #[allow(dead_code)]
    pub fn drop_next_push_response(&self) {
        fs::write(self.temp.path().join("git-push-drop-response"), "1").unwrap();
    }
    #[allow(dead_code)]
    pub fn events(&self) -> String {
        fs::read_to_string(self.temp.path().join("events")).unwrap_or_default()
    }
    pub fn runner(&self) -> aq_git_core::git::GitRunner {
        // Trust only this test certificate while preserving real HTTPS validation
        // and the production helper. No sslVerify=false or URL rewrite.
        let wrapper = self.executable();
        fs::write(
            &wrapper,
            crate::test_git::script(format!(
                "#!/bin/sh\nprintf '%s\\0' \"$@\" >> '{}'\nexec @GIT@ -c http.sslCAInfo='{}' -c http.https://github.com.proxy=http://127.0.0.1:{} \"$@\"\n",
                self.temp.path().join("git-argv").display(),
                self.temp.path().join("cert.pem").display(),
                self.proxy
            )),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
        aq_git_core::git::GitRunner::new(wrapper)
    }
}
impl Drop for HttpsRemote {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
