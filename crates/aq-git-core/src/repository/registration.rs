use super::*;

impl RepositoryManager {
    pub(super) fn register(&self, r: &Request) -> Result<Value> {
        let id = r
            .repository_id
            .as_deref()
            .ok_or_else(|| Error::new("invalid_request", "repository_id required"))?;
        aq_git_protocol::validate_id(id).map_err(|e| Error::new(e.code, e.message))?;
        let intent = format!("repositories/{id}/registration.json");
        let previous: Option<Value> = self.root.read_json(&intent)?;
        if let Some(binding) = self.replay_registration(id, r, previous.as_ref())? {
            return Ok(binding);
        }
        let b = self.registration_binding(id, r)?;
        self.root
            .write_json(&intent, &json!({"operation_id":r.operation_id,"binding":b}))?;
        self.init_pool(id, r)?;
        self.root.write_json(
            format!("repositories/{id}/pool.json"),
            &json!({"format_version":1,"storage_generation":1,"lifecycle":"present"}),
        )?;
        self.root
            .write_json(format!("repositories/{id}/binding.json"), &b)?;
        self.bindings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.into(), b.clone());
        Ok(serde_json::to_value(b)?)
    }
    fn replay_registration(
        &self,
        id: &str,
        r: &Request,
        previous: Option<&Value>,
    ) -> Result<Option<Value>> {
        if self
            .root
            .read_json::<Binding>(format!("repositories/{id}/binding.json"))?
            .is_some()
        {
            if previous.is_some_and(|v| v["operation_id"] == json!(r.operation_id)) {
                return Ok(Some(serde_json::to_value(self.binding(id)?)?));
            }
            return Err(Error::new(
                "binding_conflict",
                "Repository already registered",
            ));
        }
        if previous.is_some_and(|v| v["operation_id"] != json!(r.operation_id)) {
            return Err(Error::new(
                "binding_in_use",
                "An unfinished registration owns this repository ID",
            )
            .details(json!({"blockers":[previous.unwrap()["operation_id"]]})));
        }
        if r.expected_binding_generation != Some(0) {
            return Err(Error::new(
                "binding_conflict",
                "Registration requires generation zero",
            ));
        }
        Ok(None)
    }
    fn registration_binding(&self, id: &str, r: &Request) -> Result<Binding> {
        let b = parse_binding(id, r)?;
        b.validate_ref_scopes()?;
        if b.worker_with_remote() {
            return Err(Error::new(
                "invalid_request",
                "Worker bindings cannot contain remote credentials",
            ));
        }
        self.validate_profiles_and_remote(&b)?;
        if let Some(url) = &b.remote_url {
            check_registration_transport(&b, url)?;
        }
        Ok(b)
    }
    fn init_pool(&self, id: &str, r: &Request) -> Result<()> {
        let pool = self
            .root
            .create_dir(format!("repositories/{id}/objects.git"))?;
        let o = self.runner.run(
            &pool,
            &[
                "init".into(),
                "--bare".into(),
                "--object-format=sha1".into(),
                ".".into(),
            ],
        )?;
        if !o.status.success() {
            return Err(Error::new("git_failed", "Cannot initialize pool"));
        }
        crate::git::capabilities::probe(
            &self.root,
            &self.runner,
            r.operation_id
                .as_deref()
                .ok_or_else(|| Error::new("invalid_request", "operation_id required"))?,
        )?;
        Ok(())
    }
    pub(super) fn validate_profiles_and_remote(&self, binding: &Binding) -> Result<()> {
        validate_feature_profile(&binding.feature_profile)?;
        if let Some(url) = &binding.remote_url {
            validate_remote_url(url)?;
        }
        if binding.credential_profile.is_some() {
            crate::git::credentials::RemoteAuth::load(
                &self.root,
                self.credential_profiles.as_deref(),
                binding,
            )?;
        }
        Ok(())
    }
}
/// Validate fields that must never be recorded in a mutation intent before rejection.
/// Services call this after checking historical replay and before creating a journal record.
pub fn validate_sensitive_input(request: &Request) -> Result<()> {
    if !["repo.register", "repo.binding-update"].contains(&request.operation.as_str()) {
        return Ok(());
    }
    let value = request.params.get("binding").unwrap_or(&request.params);
    if !value.is_object() {
        return Err(Error::new("invalid_request", "Binding must be an object"));
    }
    if let Some(profile) = value.get("credential_profile") {
        crate::git::credentials::validate_name(profile)?;
    }
    validate_feature_profile(&value["feature_profile"])?;
    if let Some(url) = value.get("remote_url").filter(|v| !v.is_null()) {
        let url = url
            .as_str()
            .ok_or_else(|| Error::new("invalid_request", "Remote URL must be a string"))?;
        validate_remote_url(url)?;
    }
    Ok(())
}
fn validate_feature_profile(profile: &Value) -> Result<()> {
    if !profile.is_null() && profile != &json!("no_attributes_v1") && profile != &json!("lfs_v1") {
        return Err(Error::new(
            "unsupported_feature",
            "Feature profile is not enabled",
        ));
    }
    Ok(())
}
fn validate_remote_url(url: &str) -> Result<()> {
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(Error::new(
            "invalid_request",
            "Remote URL contains invalid characters",
        ));
    }
    if url
        .strip_prefix("https://")
        .is_some_and(|s| s.split(['/', '?', '#']).next().unwrap_or("").contains('@'))
    {
        return Err(Error::new(
            "invalid_request",
            "Embedded HTTPS credentials are not allowed",
        ));
    }
    if url.strip_prefix("ssh://").is_some_and(|s| {
        s.split('/')
            .next()
            .unwrap_or("")
            .split_once('@')
            .is_some_and(|(user, _)| user.contains(':'))
    }) {
        return Err(Error::new(
            "invalid_request",
            "Embedded SSH passwords are not allowed",
        ));
    }
    Ok(())
}

fn parse_binding(id: &str, r: &Request) -> Result<Binding> {
    let p = r.params.get("binding").unwrap_or(&r.params);
    let mut v = p.clone();
    v["repository_id"] = json!(id);
    if v.get("binding_generation").is_none() {
        v["binding_generation"] = json!(1)
    }
    if v.get("object_format").is_none() {
        v["object_format"] = json!("sha1")
    }
    let b: Binding = serde_json::from_value(v)?;
    validate_initial_binding(&b)?;
    Ok(b)
}

fn check_registration_transport(b: &Binding, url: &str) -> Result<()> {
    if url.starts_with('-') || url.contains(['\n', '\0']) {
        return Err(Error::new("invalid_request", "Invalid remote"));
    }
    if !b.remote_protocol_enabled(url) {
        return Err(Error::new(
            "unsupported_feature",
            "Remote protocol is not enabled",
        ));
    }
    Ok(())
}

fn validate_initial_binding(b: &Binding) -> Result<()> {
    let valid_generation = match b.mode.as_str() {
        "central" => b.binding_generation == 1,
        "worker" => b.binding_generation != 0,
        _ => false,
    };
    if !valid_generation || b.identity.is_empty() {
        return Err(Error::new(
            "invalid_request",
            "Invalid binding mode, identity or generation",
        ));
    }
    if b.object_format != "sha1" {
        return Err(Error::new(
            "unsupported_feature",
            "Only complete SHA-1 repositories are supported",
        ));
    }
    Ok(())
}

#[derive(Default, Serialize)]
pub(crate) struct DirectSubmodules {
    pub(crate) gitmodules_blob: Option<aq_git_protocol::ObjectId>,
    pub(crate) entries: Vec<Value>,
}

/// Inspect only the selected parent's objects. URLs are inert metadata: this
/// never opens a child repository, follows includes or invokes submodule update.
pub(crate) fn direct_submodules(
    git: &mut dyn FnMut(Vec<String>) -> Result<Vec<u8>>,
    commit: &str,
) -> Result<DirectSubmodules> {
    let raw = git(vec![
        "ls-tree".into(),
        "-rzt".into(),
        "--full-tree".into(),
        commit.into(),
    ])?;
    let mut tree = BTreeMap::new();
    for record in raw.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let (header, path) = record.split_at(
            record
                .iter()
                .position(|b| *b == b'\t')
                .ok_or_else(|| submodule_error("", "malformed tree entry"))?,
        );
        let path = &path[1..];
        let display = || std::str::from_utf8(path).unwrap_or("");
        let fields = std::str::from_utf8(header)
            .map_err(|_| submodule_error(display(), "malformed tree header"))?
            .split(' ')
            .collect::<Vec<_>>();
        if fields.len() != 3 || fields[2].len() != 40 {
            return Err(submodule_error(display(), "malformed tree header"));
        }
        if tree.insert(path, (fields[0], fields[2])).is_some() {
            return Err(submodule_error(display(), "duplicate tree destination"));
        }
    }
    let pins = tree
        .iter()
        .filter(|(_, (mode, _))| *mode == "160000")
        .map(|(&path, &(_, oid))| {
            let path = std::str::from_utf8(path)
                .map_err(|_| submodule_error("", "non-UTF-8 gitlink destination"))?;
            Ok((path, oid))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    let metadata = tree.get(b".gitmodules".as_slice());
    if metadata.is_none() && pins.is_empty() {
        return Ok(DirectSubmodules::default());
    }
    let &(mode, blob) = metadata.ok_or_else(|| {
        submodule_error(
            pins.keys().next().copied().unwrap_or(".gitmodules"),
            "missing committed .gitmodules",
        )
    })?;
    if !matches!(mode, "100644" | "100755") {
        return Err(submodule_error(
            ".gitmodules",
            "metadata is not a regular blob",
        ));
    }
    let size = git(vec!["cat-file".into(), "-s".into(), blob.into()])?;
    if std::str::from_utf8(&size)
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .is_none_or(|n| n > 65_536)
    {
        return Err(submodule_error(".gitmodules", "metadata exceeds 64 KiB"));
    }
    // Git parses quoting, escapes, continuations and section/key case. Never
    // expose its stderr: malformed input can contain a sensitive URL.
    let config = git(vec![
        "config".into(),
        "--no-includes".into(),
        "--blob".into(),
        blob.into(),
        "--null".into(),
        "--list".into(),
    ])
    .map_err(|error| {
        if error.code == "git_failed" {
            submodule_error(".gitmodules", "invalid Git config")
        } else {
            error
        }
    })?;
    let declarations = parse_submodule_config(&config)?;
    let mut destinations = BTreeMap::new();
    for (name, declaration) in declarations {
        let path = declaration
            .get("path")
            .ok_or_else(|| submodule_error(".gitmodules", "declaration missing path"))?;
        validate_submodule_path(path)?;
        if declaration.get("url").is_none_or(|s| s.is_empty()) {
            return Err(submodule_error(path, "declaration missing URL"));
        }
        if destinations
            .insert(path.clone(), (name, declaration.clone()))
            .is_some()
        {
            return Err(submodule_error(path, "duplicate declaration destination"));
        }
    }
    let mut aliases = BTreeMap::<Vec<u8>, usize>::new();
    for path in tree.keys() {
        *aliases.entry(path.to_ascii_lowercase()).or_default() += 1;
    }
    let mut seen = std::collections::BTreeSet::<String>::new();
    for path in destinations
        .keys()
        .map(String::as_str)
        .chain(pins.keys().copied())
    {
        validate_submodule_path(path)?;
        let alias = path.to_ascii_lowercase();
        if seen.iter().any(|p| {
            p != &alias
                && (alias.starts_with(&format!("{p}/")) || p.starts_with(&format!("{alias}/")))
        }) {
            return Err(submodule_error(path, "overlapping destinations"));
        }
        seen.insert(alias.clone());
        if aliases
            .get(alias.as_bytes())
            .is_some_and(|count| *count > 1)
        {
            return Err(submodule_error(
                path,
                "destination aliases another tree path",
            ));
        }
        let components = path.split('/').collect::<Vec<_>>();
        for n in 1..components.len() {
            let ancestor = components[..n].join("/");
            if aliases
                .get(ancestor.to_ascii_lowercase().as_bytes())
                .is_some_and(|count| *count > 1)
            {
                return Err(submodule_error(path, "ancestor aliases another tree path"));
            }
            if tree
                .get(ancestor.as_bytes())
                .is_none_or(|(mode, _)| *mode != "040000")
            {
                return Err(submodule_error(
                    path,
                    "ancestor is missing or is not a tree (including symlinks)",
                ));
            }
        }
        if !pins.contains_key(path) {
            return Err(submodule_error(
                path,
                "declaration does not match a gitlink",
            ));
        }
        if !destinations.contains_key(path) {
            return Err(submodule_error(path, "gitlink has no declaration"));
        }
    }
    let entries = pins
        .into_iter()
        .map(|(path, oid)| {
            let (name, declaration) = &destinations[path];
            json!({"path":path,"oid":{"algorithm":"sha1","hex":oid},
            "name":name,"declaration":declaration})
        })
        .collect();
    Ok(DirectSubmodules {
        gitmodules_blob: Some(aq_git_protocol::ObjectId {
            algorithm: "sha1".into(),
            hex: blob.into(),
        }),
        entries,
    })
}

fn submodule_error(path: &str, reason: &str) -> Error {
    Error::new(
        "invalid_submodules",
        "Invalid committed submodule declarations",
    )
    .details(json!({"path":path,"reason":reason}))
}

fn validate_submodule_path(path: &str) -> Result<()> {
    if path.is_empty()
        || path.len() > 4096
        || path.contains(['\\', ':'])
        || path.chars().any(char::is_control)
        || path.split('/').any(|p| {
            p.is_empty()
                || p == "."
                || p == ".."
                || p.eq_ignore_ascii_case(".git")
                || p.ends_with(['.', ' '])
        })
    {
        return Err(submodule_error(path, "unsafe or aliased destination"));
    }
    Ok(())
}

fn parse_submodule_config(config: &[u8]) -> Result<BTreeMap<String, BTreeMap<String, String>>> {
    let mut declarations = BTreeMap::<String, BTreeMap<String, String>>::new();
    for item in config.split(|b| *b == 0).filter(|item| !item.is_empty()) {
        let invalid = || submodule_error(".gitmodules", "ambiguous or unsupported config");
        let text = std::str::from_utf8(item).map_err(|_| invalid())?;
        let (key, value) = text.split_once('\n').unwrap_or((text, "true"));
        let (name, field) = key
            .strip_prefix("submodule.")
            .and_then(|key| key.rsplit_once('.'))
            .ok_or_else(invalid)?;
        if name.is_empty()
            || name.chars().any(char::is_control)
            || !matches!(
                field,
                "path"
                    | "url"
                    | "branch"
                    | "update"
                    | "ignore"
                    | "shallow"
                    | "fetchrecursesubmodules"
                    | "recommendshallow"
                    | "active"
            )
        {
            return Err(invalid());
        }
        if !text.contains('\n')
            && !matches!(
                field,
                "shallow" | "fetchrecursesubmodules" | "recommendshallow" | "active"
            )
        {
            return Err(invalid());
        }
        let declaration = declarations.entry(name.to_owned()).or_default();
        if declaration.insert(field.into(), value.into()).is_some() {
            return Err(submodule_error(
                declaration
                    .get("path")
                    .map(String::as_str)
                    .unwrap_or(".gitmodules"),
                "duplicate declaration key",
            ));
        }
        if field == "update" && !matches!(value, "checkout" | "rebase" | "merge" | "none") {
            return Err(submodule_error(
                declaration
                    .get("path")
                    .map(String::as_str)
                    .unwrap_or(".gitmodules"),
                "unsafe update strategy",
            ));
        }
    }
    Ok(declarations)
}
