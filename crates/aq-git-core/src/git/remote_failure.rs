//! Bounded, redacted diagnostics and stable cause classification for failed remote Git commands.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{os::unix::process::ExitStatusExt, process::ExitStatus};

/// Maximum number of bytes retained in `Error.details.stderr_tail`.
pub const STDERR_TAIL_MAX_BYTES: usize = 2048;
/// Maximum number of lines retained in `Error.details.stderr_tail`.
pub const STDERR_TAIL_MAX_LINES: usize = 20;

const REDACTED: &str = "[REDACTED]";

/// Stable machine-readable cause classes for failed remote Git operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteFailureClass {
    AuthFailed,
    NotFound,
    Network,
    Dns,
    Tls,
    Timeout,
    Killed,
    Protocol,
    Unknown,
}

impl RemoteFailureClass {
    pub const ALL: [&'static str; 9] = [
        "auth_failed",
        "not_found",
        "network",
        "dns",
        "tls",
        "timeout",
        "killed",
        "protocol",
        "unknown",
    ];
}

/// Sanitized, bounded failure evidence from a remote Git child process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteFailure {
    pub cause_class: RemoteFailureClass,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    pub stderr_tail: String,
    pub stderr_truncated: bool,
}

impl RemoteFailure {
    /// Redacts, strips control characters, classifies, and bounds stderr from a failed remote child.
    /// Raw stderr is never retained or logged.
    pub fn from_output(
        status: ExitStatus,
        raw_stderr: &[u8],
        known_secrets: &[Vec<u8>],
        helper_nonce: Option<[u8; 16]>,
    ) -> Self {
        let mut secrets = collect_secrets(known_secrets, helper_nonce);
        secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        secrets.dedup();

        let redacted_bytes = redact_raw_bytes(raw_stderr, &secrets);
        let cleaned = sanitize_text(&String::from_utf8_lossy(&redacted_bytes));
        let mut redacted = redact_patterns(&cleaned);
        // Re-apply known UTF-8 secrets after control-character stripping in case
        // control characters split a secret byte sequence in raw stderr.
        redacted = redact_utf8_secrets(&redacted, &secrets);

        let exit_code = status.code();
        let signal = status.signal();
        let cause_class = classify(exit_code, signal, &redacted);
        let (stderr_tail, stderr_truncated) =
            truncate_tail(&redacted, STDERR_TAIL_MAX_BYTES, STDERR_TAIL_MAX_LINES);

        Self {
            cause_class,
            exit_code,
            signal,
            stderr_tail,
            stderr_truncated,
        }
    }

    pub fn to_details(&self) -> Value {
        let mut details = serde_json::Map::new();
        details.insert("cause_class".into(), json!(self.cause_class));
        if let Some(code) = self.exit_code {
            details.insert("exit_code".into(), json!(code));
        }
        if let Some(signal) = self.signal {
            details.insert("signal".into(), json!(signal));
        }
        details.insert("stderr_tail".into(), json!(self.stderr_tail));
        details.insert("stderr_truncated".into(), json!(self.stderr_truncated));
        Value::Object(details)
    }
}

/// Details for a protocol-level remote failure when the child exited 0 with malformed output.
pub(crate) fn protocol_failure_details() -> Value {
    json!({
        "cause_class": RemoteFailureClass::Protocol,
        "stderr_tail": "",
        "stderr_truncated": false,
    })
}

fn collect_secrets(known_secrets: &[Vec<u8>], helper_nonce: Option<[u8; 16]>) -> Vec<Vec<u8>> {
    let mut secrets = Vec::new();
    for secret in known_secrets {
        if !secret.is_empty() {
            secrets.push(secret.clone());
        }
        for line in secret.split(|b| *b == b'\n' || *b == b'\r') {
            if !line.is_empty() {
                secrets.push(line.to_vec());
            }
        }
    }
    if let Some(nonce) = helper_nonce {
        secrets.push(nonce.to_vec());
        let id = uuid::Uuid::from_bytes(nonce);
        let hyphenated = id.to_string();
        let simple = id.simple().to_string();
        secrets.push(hyphenated.as_bytes().to_vec());
        secrets.push(hyphenated.to_ascii_uppercase().into_bytes());
        secrets.push(simple.as_bytes().to_vec());
        secrets.push(simple.to_ascii_uppercase().into_bytes());
    }
    secrets
}

fn redact_raw_bytes(input: &[u8], secrets: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = input.to_vec();
    for secret in secrets {
        if secret.is_empty() {
            continue;
        }
        let mut start = 0;
        while start + secret.len() <= bytes.len() {
            let Some(offset) = bytes[start..]
                .windows(secret.len())
                .position(|window| window == secret.as_slice())
            else {
                break;
            };
            let at = start + offset;
            bytes.splice(at..at + secret.len(), REDACTED.as_bytes().iter().copied());
            start = at + REDACTED.len();
        }
    }
    bytes
}

fn redact_utf8_secrets(input: &str, secrets: &[Vec<u8>]) -> String {
    let mut text = input.to_owned();
    for secret in secrets {
        if let Ok(secret_str) = std::str::from_utf8(secret)
            && !secret_str.is_empty()
            && text.contains(secret_str)
        {
            text = text.replace(secret_str, REDACTED);
        }
    }
    text
}

/// Strips ANSI escape sequences, normalizes line endings, and removes control characters.
fn sanitize_text(input: &str) -> String {
    let stripped_ansi = strip_ansi_escapes(input);
    let mut out = String::with_capacity(stripped_ansi.len());
    let mut chars = stripped_ansi.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' => out.push('\n'),
            '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn strip_ansi_escapes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() {
            match bytes[i + 1] {
                // CSI sequence: ESC [ ... final byte 0x40..=0x7e
                b'[' => {
                    i += 2;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                    continue;
                }
                // OSC sequence: ESC ] ... BEL or ESC \
                b']' => {
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    continue;
                }
                _ => {}
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn redact_patterns(input: &str) -> String {
    let without_pem = redact_pem_blocks(input);
    without_pem
        .split('\n')
        .map(redact_line)
        .collect::<Vec<_>>()
        .join("\n")
}

fn redact_pem_blocks(input: &str) -> String {
    let mut out = Vec::new();
    let mut in_private_key = false;
    for line in input.split('\n') {
        if !in_private_key && line.contains("-----BEGIN ") && line.contains("PRIVATE KEY-----") {
            in_private_key = true;
            out.push(REDACTED);
            if line.contains("-----END ") && line.contains("PRIVATE KEY-----") {
                in_private_key = false;
            }
            continue;
        }
        if in_private_key {
            if line.contains("-----END ") && line.contains("PRIVATE KEY-----") {
                in_private_key = false;
            }
            continue;
        }
        out.push(line);
    }
    out.join("\n")
}

fn redact_line(line: &str) -> String {
    let s = redact_sensitive_headers(line);
    let s = redact_url_credentials_and_queries(&s);
    let s = redact_scp_credentials(&s);
    let s = redact_auth_schemes(&s);
    let s = redact_key_value_secrets(&s);
    redact_known_token_shapes(&s)
}

fn redact_sensitive_headers(line: &str) -> String {
    const HEADERS: [&str; 7] = [
        "authorization:",
        "proxy-authorization:",
        "x-api-key:",
        "x-auth-token:",
        "private-token:",
        "cookie:",
        "set-cookie:",
    ];
    let lower = line.to_ascii_lowercase();
    for header in HEADERS {
        let mut search = 0;
        while let Some(offset) = lower[search..].find(header) {
            let start = search + offset;
            let boundary_ok = start == 0 || {
                let prev = lower.as_bytes()[start - 1];
                !(prev.is_ascii_alphanumeric() || prev == b'-' || prev == b'_')
            };
            if boundary_ok {
                let prefix_end = start + header.len();
                return format!("{} {REDACTED}", &line[..prefix_end]);
            }
            search = start + 1;
        }
    }
    line.to_owned()
}

fn is_url_delimiter(b: u8) -> bool {
    b.is_ascii_whitespace()
        || matches!(
            b,
            b'\'' | b'"' | b'`' | b'<' | b'>' | b'(' | b')' | b'[' | b']' | b',' | b';'
        )
}

fn is_authority_delimiter(b: u8) -> bool {
    is_url_delimiter(b) || matches!(b, b'/' | b'?' | b'#')
}

fn has_valid_scheme(prefix: &str) -> bool {
    let bytes = prefix.as_bytes();
    let mut start = bytes.len();
    while start > 0 {
        let b = bytes[start - 1];
        if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.') {
            start -= 1;
        } else {
            break;
        }
    }
    start < bytes.len() && bytes[start].is_ascii_alphabetic()
}

fn redact_url_credentials_and_queries(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut pos = 0;
    while let Some(rel) = line[pos..].find("://") {
        let sep = pos + rel;
        if !has_valid_scheme(&line[pos..sep]) {
            out.push_str(&line[pos..sep + 3]);
            pos = sep + 3;
            continue;
        }
        out.push_str(&line[pos..sep + 3]);
        let auth_start = sep + 3;
        let mut auth_end = auth_start;
        while auth_end < bytes.len() && !is_authority_delimiter(bytes[auth_end]) {
            auth_end += 1;
        }
        let authority = &line[auth_start..auth_end];
        if let Some(at) = authority.rfind('@') {
            out.push_str(REDACTED);
            out.push_str(&authority[at..]);
        } else {
            out.push_str(authority);
        }
        let mut url_end = auth_end;
        while url_end < bytes.len() && !is_url_delimiter(bytes[url_end]) {
            url_end += 1;
        }
        let rest = &line[auth_end..url_end];
        if let Some(q) = rest.find('?') {
            out.push_str(&rest[..q + 1]);
            let (query, fragment) = match rest[q + 1..].find('#') {
                Some(f) => (&rest[q + 1..q + 1 + f], &rest[q + 1 + f..]),
                None => (&rest[q + 1..], ""),
            };
            out.push_str(&redact_query_string(query));
            out.push_str(fragment);
        } else {
            out.push_str(rest);
        }
        pos = url_end;
    }
    out.push_str(&line[pos..]);
    out
}

fn is_sensitive_param_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    [
        "token",
        "secret",
        "password",
        "passwd",
        "pass",
        "key",
        "auth",
        "sig",
        "signature",
        "credential",
        "jwt",
        "session",
        "cookie",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn redact_query_string(query: &str) -> String {
    query
        .split('&')
        .map(|part| match part.split_once('=') {
            Some((k, _)) if is_sensitive_param_key(k) => format!("{k}={REDACTED}"),
            _ => part.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Redacts SCP-style `user:password@host:path` occurrences outside URLs.
fn redact_scp_credentials(line: &str) -> String {
    let mut out = Vec::new();
    for token in line.split(' ') {
        if !token.contains("://")
            && let Some(at) = token.rfind('@')
        {
            let before = &token[..at];
            let after = &token[at + 1..];
            // Strip leading quote/punctuation from userinfo check.
            let prefix_len = before
                .bytes()
                .take_while(|b| matches!(b, b'\'' | b'"' | b'(' | b'[' | b'<'))
                .count();
            let userinfo = &before[prefix_len..];
            if !userinfo.is_empty()
                && userinfo.contains(':')
                && !userinfo.starts_with('[')
                && !after.is_empty()
                && after.contains(':')
            {
                out.push(format!("{}{REDACTED}@{after}", &before[..prefix_len]));
                continue;
            }
        }
        out.push(token.to_owned());
    }
    out.join(" ")
}

fn redact_auth_schemes(line: &str) -> String {
    let mut current = redact_scheme_token(line, "bearer", false);
    current = redact_scheme_token(&current, "basic", true);
    current
}

fn redact_scheme_token(line: &str, scheme: &str, require_base64: bool) -> String {
    let lower = line.to_ascii_lowercase();
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find(scheme) {
        let start = pos + rel;
        let end_scheme = start + scheme.len();
        let before_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let after_space = end_scheme < bytes.len() && bytes[end_scheme] == b' ';
        if !before_ok || !after_space {
            out.push_str(&line[pos..end_scheme]);
            pos = end_scheme;
            continue;
        }
        let mut val_start = end_scheme;
        while val_start < bytes.len() && bytes[val_start] == b' ' {
            val_start += 1;
        }
        if line[val_start..].starts_with(REDACTED) {
            let next = val_start + REDACTED.len();
            out.push_str(&line[pos..next]);
            pos = next;
            continue;
        }
        let mut val_end = val_start;
        while val_end < bytes.len()
            && !bytes[val_end].is_ascii_whitespace()
            && !matches!(bytes[val_end], b'\'' | b'"' | b',' | b';' | b')' | b']')
        {
            val_end += 1;
        }
        let value = &line[val_start..val_end];
        let matches_value = !value.is_empty()
            && value != REDACTED
            && (!require_base64
                || (value.len() >= 8
                    && value.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_')
                    })));
        if matches_value {
            out.push_str(&line[pos..val_start]);
            out.push_str(REDACTED);
            pos = val_end;
        } else {
            out.push_str(&line[pos..end_scheme]);
            pos = end_scheme;
        }
    }
    out.push_str(&line[pos..]);
    out
}

fn redact_key_value_secrets(line: &str) -> String {
    const KEYS: [&str; 13] = [
        "access_token",
        "refresh_token",
        "id_token",
        "client_secret",
        "private_key",
        "passphrase",
        "credential",
        "password",
        "api_key",
        "apikey",
        "passwd",
        "secret",
        "token",
    ];
    let mut current = line.to_owned();
    for key in KEYS {
        current = redact_named_key(&current, key);
    }
    current
}

fn redact_named_key(line: &str, key: &str) -> String {
    let lower = line.to_ascii_lowercase();
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find(key) {
        let start = pos + rel;
        let end_key = start + key.len();
        let before_ok = start == 0 || {
            let prev = bytes[start - 1];
            !(prev.is_ascii_alphanumeric() || prev == b'_')
        };
        if !before_ok {
            out.push_str(&line[pos..end_key]);
            pos = end_key;
            continue;
        }
        let mut sep = end_key;
        if sep < bytes.len() && matches!(bytes[sep], b'"' | b'\'') {
            sep += 1;
        }
        if sep >= bytes.len() || !matches!(bytes[sep], b'=' | b':') {
            out.push_str(&line[pos..end_key]);
            pos = end_key;
            continue;
        }
        let delim = bytes[sep];
        let mut val_start = sep + 1;
        while val_start < bytes.len() && bytes[val_start] == b' ' {
            val_start += 1;
        }
        let quote = if val_start < bytes.len() && matches!(bytes[val_start], b'"' | b'\'') {
            let q = bytes[val_start];
            val_start += 1;
            Some(q)
        } else {
            None
        };
        if line[val_start..].starts_with(REDACTED) {
            let next = val_start + REDACTED.len();
            out.push_str(&line[pos..next]);
            pos = next;
            continue;
        }
        let mut val_end = val_start;
        while val_end < bytes.len() {
            let b = bytes[val_end];
            if let Some(q) = quote {
                if b == q {
                    break;
                }
            } else if b.is_ascii_whitespace()
                || matches!(b, b',' | b';' | b'&' | b'\'' | b'"' | b')' | b']' | b'}')
            {
                break;
            }
            val_end += 1;
        }
        let value = &line[val_start..val_end];
        // For ':' require at least one non-empty value token so prose like "secret:" is left alone.
        if !value.is_empty() && value != REDACTED && (delim == b'=' || value.len() >= 2) {
            out.push_str(&line[pos..val_start]);
            out.push_str(REDACTED);
            pos = val_end;
        } else {
            out.push_str(&line[pos..end_key]);
            pos = end_key;
        }
    }
    out.push_str(&line[pos..]);
    out
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

fn redact_known_token_shapes(line: &str) -> String {
    // Prefix table built without embedding any credential-shaped literals.
    let dynamic_prefixes = [
        ["gh", "p_"].concat(),
        ["gh", "o_"].concat(),
        ["gh", "u_"].concat(),
        ["gh", "s_"].concat(),
        ["gh", "r_"].concat(),
        ["github_", "pat_"].concat(),
        ["gl", "pat-"].concat(),
        ["gl", "ptt-"].concat(),
        ["gl", "dt-"].concat(),
        ["aq", "a_"].concat(),
        ["s", "k-"].concat(),
    ];
    let mut current = line.to_owned();
    for prefix in &dynamic_prefixes {
        current = redact_prefixed_tokens(&current, prefix);
    }
    redact_jwt_tokens(&current)
}

fn redact_prefixed_tokens(line: &str, prefix: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut pos = 0;
    while let Some(rel) = line[pos..].find(prefix) {
        let start = pos + rel;
        let before_ok = start == 0 || !is_token_char(bytes[start - 1]);
        let body_start = start + prefix.len();
        let mut end = body_start;
        while end < bytes.len() && is_token_char(bytes[end]) {
            end += 1;
        }
        let body_len = end - body_start;
        if before_ok && body_len >= 6 {
            out.push_str(&line[pos..start]);
            out.push_str(REDACTED);
            pos = end;
        } else {
            out.push_str(&line[pos..body_start]);
            pos = body_start;
        }
    }
    out.push_str(&line[pos..]);
    out
}

fn redact_jwt_tokens(line: &str) -> String {
    let jwt_prefix = ["ey", "J"].concat();
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut pos = 0;
    while let Some(rel) = line[pos..].find(&jwt_prefix) {
        let start = pos + rel;
        let before_ok = start == 0 || !is_token_char(bytes[start - 1]);
        let mut end = start;
        while end < bytes.len()
            && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-' | b'.'))
        {
            end += 1;
        }
        let candidate = &line[start..end];
        let parts: Vec<&str> = candidate.split('.').collect();
        let looks_like_jwt = before_ok
            && parts.len() == 3
            && parts[0].len() >= 10
            && parts[1].len() >= 10
            && !parts[2].is_empty();
        if looks_like_jwt {
            out.push_str(&line[pos..start]);
            out.push_str(REDACTED);
            pos = end;
        } else {
            out.push_str(&line[pos..start + jwt_prefix.len()]);
            pos = start + jwt_prefix.len();
        }
    }
    out.push_str(&line[pos..]);
    out
}

fn classify(
    exit_code: Option<i32>,
    signal: Option<i32>,
    redacted_stderr: &str,
) -> RemoteFailureClass {
    if let Some(sig) = signal {
        return if sig == libc::SIGALRM {
            RemoteFailureClass::Timeout
        } else {
            RemoteFailureClass::Killed
        };
    }

    let lower = redacted_stderr.to_ascii_lowercase();

    if contains_any(
        &lower,
        &[
            "operation timed out",
            "connection timed out",
            "timed out",
            "connect timeout",
            "read timeout",
            "ssl connection timeout",
            "deadline exceeded",
            "etimedout",
        ],
    ) {
        return RemoteFailureClass::Timeout;
    }

    if matches!(exit_code, Some(137 | 143))
        || contains_any(
            &lower,
            &[
                "died of signal",
                "out of memory",
                "cannot allocate memory",
                "std::bad_alloc",
                "memory exhausted",
                "fatal: killed",
            ],
        )
    {
        return RemoteFailureClass::Killed;
    }

    if contains_any(
        &lower,
        &[
            "permission denied (",
            "authentication failed",
            "host key verification failed",
            "remote host identification has changed",
            "could not read username",
            "could not read password",
            "http basic: access denied",
            "requested url returned error: 401",
            "requested url returned error: 403",
            "unauthorized",
            "access denied",
        ],
    ) {
        return RemoteFailureClass::AuthFailed;
    }

    if contains_any(
        &lower,
        &[
            "ssl certificate problem",
            "server certificate verification failed",
            "gnutls_handshake() failed",
            "schannel:",
            "ssl handshake",
            "ssl_error",
            "ssl:",
            "tls handshake",
            "certificate verify failed",
            "self-signed certificate",
            "self signed certificate",
            "unable to get local issuer certificate",
            "certificate has expired",
            "unknown ca",
        ],
    ) {
        return RemoteFailureClass::Tls;
    }

    if contains_any(
        &lower,
        &[
            "could not resolve host",
            "could not resolve hostname",
            "name or service not known",
            "temporary failure in name resolution",
            "nodename nor servname provided",
            "no address associated with hostname",
            "getaddrinfo",
        ],
    ) {
        return RemoteFailureClass::Dns;
    }

    if contains_any(
        &lower,
        &[
            "failed to connect to",
            "couldn't connect to server",
            "could not connect to",
            "connection refused",
            "connection reset",
            "network is unreachable",
            "no route to host",
            "broken pipe",
            "unexpected disconnect",
            "early eof",
            "the remote end hung up unexpectedly",
            "connection closed by remote host",
            "requested url returned error: 500",
            "requested url returned error: 502",
            "requested url returned error: 503",
            "requested url returned error: 504",
            "requested url returned error: 429",
        ],
    ) {
        return RemoteFailureClass::Network;
    }

    if contains_any(
        &lower,
        &[
            "does not appear to be a git repository",
            "not a git repository",
            "requested url returned error: 404",
            "no such file or directory",
            "couldn't find remote ref",
            "repository not found",
            "could not read from remote repository",
        ],
    ) || lower
        .lines()
        .any(|line| line.contains("repository ") && line.contains(" not found"))
    {
        return RemoteFailureClass::NotFound;
    }

    if contains_any(
        &lower,
        &[
            "protocol error",
            "not our ref",
            "invalid ref",
            "bad object",
            "did not send all necessary objects",
            "remote unpack failed",
            "pack-objects died",
            "corrupt",
            "unexpected flush packet",
            "invalid advertisement",
            "expected flush after",
            "fetch-pack: invalid",
            "unsupported protocol",
            "dumb http transport",
        ],
    ) {
        return RemoteFailureClass::Protocol;
    }

    if lower.contains("unable to access") {
        return RemoteFailureClass::Network;
    }

    RemoteFailureClass::Unknown
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

fn truncate_tail(text: &str, max_bytes: usize, max_lines: usize) -> (String, bool) {
    let mut lines: Vec<&str> = text.split('\n').collect();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    let mut truncated = false;
    if lines.len() > max_lines {
        lines.drain(..lines.len() - max_lines);
        truncated = true;
    }
    let joined = lines.join("\n");
    if joined.len() <= max_bytes {
        return (joined, truncated);
    }
    let mut start = joined.len() - max_bytes;
    while start < joined.len() && !joined.is_char_boundary(start) {
        start += 1;
    }
    (joined[start..].to_owned(), true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status_from_code(code: i32) -> ExitStatus {
        ExitStatus::from_raw((code & 0xff) << 8)
    }

    fn status_from_signal(sig: i32) -> ExitStatus {
        ExitStatus::from_raw(sig & 0x7f)
    }

    #[test]
    fn redacts_url_userinfo_headers_tokens_and_helper_nonces() {
        let nonce = *uuid::Uuid::new_v4().as_bytes();
        let nonce_str = uuid::Uuid::from_bytes(nonce).to_string();
        let secret_pw = format!("pw_{}", uuid::Uuid::new_v4().simple());
        let secret_tok = format!("{}{}", ["gh", "p_"].concat(), uuid::Uuid::new_v4().simple());
        let known_secret = format!("known-secret-{}", uuid::Uuid::new_v4().simple());
        let jwt = format!("{}abcdefghij.klmnopqrstuv.wxyz123456", ["ey", "J"].concat());
        let raw = format!(
            "\x1b[31mfatal: unable to access 'https://alice:{secret_pw}@github.com/org/repo.git?token={secret_tok}&ok=1': Could not resolve host: github.com\x1b[0m\r\n\
             > Authorization: Bearer {jwt}\n\
             password={secret_pw} helper_nonce={nonce_str} leaked={known_secret}\n\
             \x00\x07trail\n"
        );
        let failure = RemoteFailure::from_output(
            status_from_code(128),
            raw.as_bytes(),
            &[known_secret.as_bytes().to_vec()],
            Some(nonce),
        );
        assert_eq!(failure.cause_class, RemoteFailureClass::Dns);
        assert_eq!(failure.exit_code, Some(128));
        assert_eq!(failure.signal, None);
        assert!(!failure.stderr_truncated);
        for leaked in [&secret_pw, &secret_tok, &known_secret, &nonce_str, &jwt] {
            assert!(
                !failure.stderr_tail.contains(leaked),
                "leaked {leaked} in {}",
                failure.stderr_tail
            );
        }
        assert!(
            failure
                .stderr_tail
                .contains("https://[REDACTED]@github.com/org/repo.git?token=[REDACTED]&ok=1")
        );
        assert!(failure.stderr_tail.contains("Authorization: [REDACTED]"));
        assert!(
            !failure
                .stderr_tail
                .chars()
                .any(|c| c.is_control() && c != '\n')
        );
    }

    #[test]
    fn enforces_line_and_byte_bounds() {
        let many_lines = (1..=50)
            .map(|i| format!("line-{i:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        let failure =
            RemoteFailure::from_output(status_from_code(128), many_lines.as_bytes(), &[], None);
        assert!(failure.stderr_truncated);
        assert_eq!(failure.stderr_tail.lines().count(), STDERR_TAIL_MAX_LINES);
        assert!(failure.stderr_tail.starts_with("line-31"));
        assert!(failure.stderr_tail.ends_with("line-50"));

        let oversized_line = format!("{}END-MARKER", "x".repeat(STDERR_TAIL_MAX_BYTES * 3));
        let failure =
            RemoteFailure::from_output(status_from_code(128), oversized_line.as_bytes(), &[], None);
        assert!(failure.stderr_truncated);
        assert!(failure.stderr_tail.len() <= STDERR_TAIL_MAX_BYTES);
        assert!(failure.stderr_tail.ends_with("END-MARKER"));

        // Multi-byte UTF-8 boundary check.
        let multibyte = "é".repeat(STDERR_TAIL_MAX_BYTES);
        let failure =
            RemoteFailure::from_output(status_from_code(1), multibyte.as_bytes(), &[], None);
        assert!(failure.stderr_truncated);
        assert!(failure.stderr_tail.len() <= STDERR_TAIL_MAX_BYTES);
    }

    #[test]
    fn classifies_signals_and_stderr_patterns() {
        let sigkill = RemoteFailure::from_output(status_from_signal(libc::SIGKILL), b"", &[], None);
        assert_eq!(sigkill.cause_class, RemoteFailureClass::Killed);
        assert_eq!(sigkill.signal, Some(libc::SIGKILL));
        assert_eq!(sigkill.exit_code, None);

        let sigalrm = RemoteFailure::from_output(status_from_signal(libc::SIGALRM), b"", &[], None);
        assert_eq!(sigalrm.cause_class, RemoteFailureClass::Timeout);
        assert_eq!(sigalrm.signal, Some(libc::SIGALRM));

        for (stderr, expected) in [
            (
                "fatal: '/missing' does not appear to be a git repository\n",
                RemoteFailureClass::NotFound,
            ),
            (
                "fatal: repository 'https://example.test/org/missing.git/' not found\n",
                RemoteFailureClass::NotFound,
            ),
            (
                "fatal: unable to access 'https://example.test/r.git/': Could not resolve host: example.test\n",
                RemoteFailureClass::Dns,
            ),
            (
                "fatal: unable to access 'https://127.0.0.1:1/r.git/': Failed to connect to 127.0.0.1 port 1: Connection refused\n",
                RemoteFailureClass::Network,
            ),
            (
                "fatal: unable to access 'https://example.test/r.git/': SSL certificate problem: self-signed certificate\n",
                RemoteFailureClass::Tls,
            ),
            (
                "fatal: unable to access 'https://example.test/r.git/': Operation timed out after 30000 milliseconds\n",
                RemoteFailureClass::Timeout,
            ),
            (
                "error: git-remote-https died of signal 9\n",
                RemoteFailureClass::Killed,
            ),
            (
                "fatal: protocol error: bad line length character: HTML\n",
                RemoteFailureClass::Protocol,
            ),
            (
                "fatal: Authentication failed for 'https://example.test/r.git/'\n",
                RemoteFailureClass::AuthFailed,
            ),
            (
                "fatal: some completely unprecedented git failure\n",
                RemoteFailureClass::Unknown,
            ),
        ] {
            let failure =
                RemoteFailure::from_output(status_from_code(128), stderr.as_bytes(), &[], None);
            assert_eq!(failure.cause_class, expected, "{stderr}");
        }
    }
}
