//! Structural catalogue checks for the deliberately small schema vocabulary used
//! here. This is not a general JSON Schema implementation. Domain semantics are
//! verified by core fixtures; schema changes introducing new keywords must extend
//! this checker or select a standards-compliant development validator.
use aq_git_protocol::{Request, Response, decode_request, validate_id};
use serde_json::Value;
use std::{collections::BTreeMap, path::Path};
struct Catalogue(BTreeMap<String, Value>);
impl Catalogue {
    fn check(&self, schema: &Value, value: &Value, file: &str) -> bool {
        if let Some(reference) = schema["$ref"].as_str() {
            let (name, pointer) = reference.split_once('#').unwrap_or((reference, ""));
            let name = if name.is_empty() { file } else { name };
            let Some(root) = self.0.get(name) else {
                return false;
            };
            let Some(target) = root.pointer(pointer) else {
                return false;
            };
            return self.check(target, value, name);
        }
        if !matches_literal(schema, value) || !self.check_composition(schema, value, file) {
            return false;
        }
        match value {
            Value::Object(object) => self.check_object(schema, object, file),
            Value::Array(items) => self.check_array(schema, items, file),
            Value::String(text) => check_string(schema, text),
            Value::Number(_) => value
                .as_f64()
                .is_none_or(|n| within(n, schema["minimum"].as_f64(), schema["maximum"].as_f64())),
            _ => true,
        }
    }

    fn check_composition(&self, schema: &Value, value: &Value, file: &str) -> bool {
        let check = |child: &Value| self.check(child, value, file);
        if schema["oneOf"]
            .as_array()
            .is_some_and(|opts| opts.iter().filter(|item| check(item)).count() != 1)
        {
            return false;
        }
        if schema["anyOf"]
            .as_array()
            .is_some_and(|opts| !opts.iter().any(check))
        {
            return false;
        }
        if schema["allOf"]
            .as_array()
            .is_some_and(|opts| !opts.iter().all(check))
        {
            return false;
        }
        if schema.get("not").is_some_and(check) {
            return false;
        }
        if schema.get("if").is_some_and(check) {
            return schema.get("then").is_none_or(check);
        }
        true
    }

    fn check_object(
        &self,
        schema: &Value,
        object: &serde_json::Map<String, Value>,
        file: &str,
    ) -> bool {
        let has_required = schema["required"].as_array().is_none_or(|required| {
            required
                .iter()
                .all(|key| object.contains_key(key.as_str().unwrap()))
        });
        if !has_required
            || schema["minProperties"]
                .as_u64()
                .is_some_and(|min| object.len() < min as usize)
        {
            return false;
        }
        object
            .iter()
            .all(|(key, value)| match schema["properties"].get(key) {
                Some(property) => self.check(property, value, file),
                None => schema["additionalProperties"] != false,
            })
    }

    fn check_array(&self, schema: &Value, values: &[Value], file: &str) -> bool {
        if schema["maxItems"]
            .as_u64()
            .is_some_and(|max| values.len() > max as usize)
        {
            return false;
        }
        schema
            .get("items")
            .is_none_or(|item| values.iter().all(|value| self.check(item, value, file)))
    }
}

fn matches_literal(schema: &Value, value: &Value) -> bool {
    if schema
        .get("const")
        .is_some_and(|constant| constant != value)
    {
        return false;
    }
    if schema["enum"]
        .as_array()
        .is_some_and(|options| !options.contains(value))
    {
        return false;
    }
    let Some(kind) = schema.get("type") else {
        return true;
    };
    let matches = |kind: &Value| matches_type(kind.as_str(), value);
    match kind.as_array() {
        Some(kinds) => kinds.iter().any(matches),
        None => matches(kind),
    }
}

fn matches_type(kind: Option<&str>, value: &Value) -> bool {
    if kind == Some("integer") {
        return value.is_i64() || value.is_u64();
    }
    matches!(
        (kind, value),
        (Some("object"), Value::Object(_))
            | (Some("array"), Value::Array(_))
            | (Some("string"), Value::String(_))
            | (Some("null"), Value::Null)
            | (Some("boolean"), Value::Bool(_))
            | (Some("number"), Value::Number(_))
    )
}

fn within<T: PartialOrd>(value: T, min: Option<T>, max: Option<T>) -> bool {
    min.is_none_or(|min| value >= min) && max.is_none_or(|max| value <= max)
}

fn check_string(schema: &Value, text: &str) -> bool {
    if !within(
        text.chars().count() as u64,
        schema["minLength"].as_u64(),
        schema["maxLength"].as_u64(),
    ) {
        return false;
    }
    if schema["format"] == "uuid" && validate_id(text).is_err() {
        return false;
    }
    schema["pattern"]
        .as_str()
        .is_none_or(|pattern| matches_pattern(pattern, text))
}

fn matches_pattern(pattern: &str, text: &str) -> bool {
    match pattern {
        "^[0-9a-f]{40}$" | "^[0-9a-f]{64}$" => {
            text.len() == if pattern == "^[0-9a-f]{40}$" { 40 } else { 64 }
                && text.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f'))
        }
        "^refs/heads/" => {
            text.starts_with("refs/heads/") && aq_git_protocol::validate_ref(text).is_ok()
        }
        "^refs/heads/.+/$" => text
            .strip_prefix("refs/heads/")
            .and_then(|rest| rest.strip_suffix('/'))
            .is_some_and(|middle| !middle.is_empty()),
        _ if pattern.starts_with("^[0-9a-f]{8}") => validate_id(text).is_ok(),
        _ if pattern.starts_with("^[^\\x00-") => !text.chars().any(char::is_control),
        _ => panic!("Extend contract checker for schema pattern {pattern}"),
    }
}
fn supported_schema(schema: &Value) {
    let Some(object) = schema.as_object() else {
        return;
    };
    let known = [
        "$schema",
        "$id",
        "title",
        "description",
        "$ref",
        "type",
        "properties",
        "additionalProperties",
        "required",
        "$defs",
        "const",
        "enum",
        "oneOf",
        "anyOf",
        "allOf",
        "not",
        "if",
        "then",
        "items",
        "maxItems",
        "minProperties",
        "minLength",
        "maxLength",
        "minimum",
        "maximum",
        "format",
        "pattern",
    ];
    for (key, value) in object {
        assert!(
            known.contains(&key.as_str()),
            "Extend contract checker for schema keyword {key}"
        );
        match key.as_str() {
            "properties" | "$defs" => {
                for property in value.as_object().unwrap().values() {
                    supported_schema(property);
                }
            }
            "oneOf" | "anyOf" | "allOf" => {
                for option in value.as_array().unwrap() {
                    supported_schema(option);
                }
            }
            "not" | "if" | "then" | "items" => supported_schema(value),
            _ => {}
        }
    }
}
fn catalog() -> (std::path::PathBuf, Catalogue) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../protocol/v1");
    let schemas = std::fs::read_dir(&root)
        .unwrap()
        .filter_map(|entry| {
            let path = entry.unwrap().path();
            let name = path.file_name()?.to_str()?.to_string();
            if !name.ends_with(".schema.json") {
                return None;
            }
            Some((
                name,
                serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap(),
            ))
        })
        .collect();
    (root, Catalogue(schemas))
}
fn assert_strict_parameters(catalog: &Catalogue, operation: &str, value: &Value) {
    let request_schema = &catalog.0["request.schema.json"];
    let rule = request_schema["allOf"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| {
            s["if"]["properties"]["operation"]["const"] == operation
                && s["then"]["properties"]["params"]["$ref"].is_string()
        })
        .unwrap();
    let schema = &rule["then"]["properties"]["params"];
    assert!(
        schema["$ref"].is_string(),
        "missing operation params schema"
    );
    let mut invalid = value.clone();
    invalid["params"]["unexpected_parameter"] = Value::Bool(true);
    assert!(
        !catalog.check(request_schema, &invalid, "request.schema.json"),
        "{} permits unknown parameters",
        operation
    );
}

fn assert_error_examples(root: &Path, catalog: &Catalogue) {
    let response_schema = &catalog.0["response.schema.json"];
    for entry in std::fs::read_dir(root.join("examples/errors")).unwrap() {
        let path = entry.unwrap().path();
        let bytes = std::fs::read(&path).unwrap();
        let response: Response = serde_json::from_slice(&bytes).unwrap();
        assert!(!response.ok && response.error.is_some());
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(catalog.check(response_schema, &value, "response.schema.json"));
    }
}

fn assert_response_example(root: &Path, operation: &str, catalog: &Catalogue) {
    let response_schema = &catalog.0["response.schema.json"];
    let response_path = root
        .join("examples")
        .join(format!("{}.response.json", operation.replace('.', "-")));
    let bytes = std::fs::read(&response_path).unwrap();
    let response: Response = serde_json::from_slice(&bytes).unwrap();
    assert!(response.ok);
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        catalog.check(response_schema, &value, "response.schema.json"),
        "{} violates response schema",
        response_path.display()
    );
}

#[test]
fn every_operation_has_strict_parameter_schema_and_wire_fixtures() {
    let (root, catalog) = catalog();
    for schema in catalog.0.values() {
        supported_schema(schema);
    }
    let request_schema = &catalog.0["request.schema.json"];
    let mut operations = BTreeMap::new();
    for entry in std::fs::read_dir(root.join("examples")).unwrap() {
        let path = entry.unwrap().path();
        if !path.to_string_lossy().ends_with(".request.json") {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        let request: Request = decode_request(&bytes).unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            catalog.check(request_schema, &value, "request.schema.json"),
            "{} violates request schema",
            path.display()
        );
        operations.insert(request.operation.clone(), ());
        assert_strict_parameters(&catalog, &request.operation, &value);
        assert_response_example(&root, &request.operation, &catalog);
    }
    assert_eq!(
        operations.len(),
        42,
        "update fixture catalogue when operation list changes"
    );
    assert_error_examples(&root, &catalog);
}

#[test]
fn selected_patch_is_an_additive_read_with_required_selection_and_binding() {
    let (root, catalog) = catalog();
    let schema = &catalog.0["request.schema.json"];
    let load = |name| -> Value {
        serde_json::from_slice(&std::fs::read(root.join("examples").join(name)).unwrap()).unwrap()
    };
    let mut legacy = load("diff-patch.request.json");
    let mut selected = load("diff-patch-paths.request.json");
    for request in [&legacy, &selected] {
        let decoded = decode_request(&serde_json::to_vec(request).unwrap()).unwrap();
        assert!(!decoded.is_mutation());
        assert!(decoded.operation_id.is_none());
        assert!(catalog.check(schema, request, "request.schema.json"));
    }
    for field in ["repository_id", "expected_binding_generation"] {
        let mut incomplete = selected.clone();
        incomplete.as_object_mut().unwrap().remove(field);
        assert!(decode_request(&serde_json::to_vec(&incomplete).unwrap()).is_err());
        assert!(!catalog.check(schema, &incomplete, "request.schema.json"));
    }
    selected["expected_binding_generation"] = Value::from(0);
    assert!(decode_request(&serde_json::to_vec(&selected).unwrap()).is_err());
    assert!(!catalog.check(schema, &selected, "request.schema.json"));
    selected["expected_binding_generation"] = Value::from(1);
    for field in ["paths", "selection_sha256"] {
        let mut incomplete = selected.clone();
        incomplete["params"].as_object_mut().unwrap().remove(field);
        assert!(!catalog.check(schema, &incomplete, "request.schema.json"));
    }
    selected["params"]["paths"] = serde_json::json!([]);
    assert!(catalog.check(schema, &selected, "request.schema.json"));
    legacy["params"]["paths"] = serde_json::json!([]);
    assert!(!catalog.check(schema, &legacy, "request.schema.json"));
}

#[test]
fn literal_tree_entry_schema_preserves_legacy_and_requires_unambiguous_options() {
    let (_, catalog) = catalog();
    let schema = &catalog.0["operations.schema.json"]["$defs"]["tree"];
    let object = serde_json::json!({"algorithm":"sha1","hex":"a".repeat(40)});
    for params in [
        serde_json::json!({"oid":object}),
        serde_json::json!({"oid":object,"recursive":true,"limit":100}),
        serde_json::json!({"oid":object,"entry":{"encoding":"utf8","value":"*?[a]"},"limit":1}),
        serde_json::json!({"oid":object,"entry":{"encoding":"hex","value":"ff"},"limit":1}),
    ] {
        assert!(catalog.check(schema, &params, "operations.schema.json"));
    }
    for params in [
        serde_json::json!({"oid":object,"entry":{"encoding":"utf8","value":"a"}}),
        serde_json::json!({"oid":object,"entry":{"encoding":"utf8","value":"a"},"limit":2}),
        serde_json::json!({"oid":object,"entry":{"encoding":"utf8","value":"a"},"limit":1,"recursive":false}),
        serde_json::json!({"oid":object,"entry":{"encoding":"unknown","value":"a"},"limit":1}),
        serde_json::json!({"oid":object,"entry":{"encoding":"utf8","value":"a","extra":true},"limit":1}),
    ] {
        assert!(!catalog.check(schema, &params, "operations.schema.json"));
    }
}

#[test]
fn lfs_inventory_requires_repository_generation_and_typed_commit() {
    let (root, catalog) = catalog();
    let schema = &catalog.0["request.schema.json"];
    let valid: Value = serde_json::from_slice(
        &std::fs::read(root.join("examples/lfs-inventory.request.json")).unwrap(),
    )
    .unwrap();
    let decoded = decode_request(&serde_json::to_vec(&valid).unwrap()).unwrap();
    assert!(!decoded.is_mutation());
    assert_eq!(decoded.operation, aq_git_protocol::LFS_INVENTORY);
    assert!(catalog.check(schema, &valid, "request.schema.json"));
    for field in ["repository_id", "expected_binding_generation"] {
        let mut incomplete = valid.clone();
        incomplete.as_object_mut().unwrap().remove(field);
        assert!(decode_request(&serde_json::to_vec(&incomplete).unwrap()).is_err());
        assert!(!catalog.check(schema, &incomplete, "request.schema.json"));
    }
    let mut zero_gen = valid.clone();
    zero_gen["expected_binding_generation"] = Value::from(0);
    assert!(decode_request(&serde_json::to_vec(&zero_gen).unwrap()).is_err());
    assert!(!catalog.check(schema, &zero_gen, "request.schema.json"));
    let mut missing_commit = valid;
    missing_commit["params"]
        .as_object_mut()
        .unwrap()
        .remove("commit");
    assert!(!catalog.check(schema, &missing_commit, "request.schema.json"));
}

#[test]
fn submodules_schema_requires_exact_binding_and_complete_parent_metadata() {
    let (root, catalog) = catalog();
    let load = |name| -> Value {
        serde_json::from_slice(&std::fs::read(root.join("examples").join(name)).unwrap()).unwrap()
    };
    let request = load("submodules.request.json");
    let decoded = decode_request(&serde_json::to_vec(&request).unwrap()).unwrap();
    assert!(!decoded.is_mutation());
    assert!(decoded.operation_id.is_none());
    for field in ["repository_id", "expected_binding_generation"] {
        let mut invalid = request.clone();
        invalid.as_object_mut().unwrap().remove(field);
        assert!(decode_request(&serde_json::to_vec(&invalid).unwrap()).is_err());
        assert!(!catalog.check(
            &catalog.0["request.schema.json"],
            &invalid,
            "request.schema.json"
        ));
    }
    let schema = &catalog.0["submodules.schema.json"];
    let result = load("submodules.response.json")["result"].clone();
    assert!(catalog.check(schema, &result, "submodules.schema.json"));
    for field in [
        "repository_id",
        "repository_identity",
        "binding_generation",
        "commit",
        "gitmodules_blob",
        "entries",
    ] {
        let mut invalid = result.clone();
        invalid.as_object_mut().unwrap().remove(field);
        assert!(
            !catalog.check(schema, &invalid, "submodules.schema.json"),
            "{field}"
        );
    }
    let mut plain = result;
    plain["gitmodules_blob"] = Value::Null;
    plain["entries"] = serde_json::json!([]);
    assert!(catalog.check(schema, &plain, "submodules.schema.json"));
    plain["binding_generation"] = Value::from(0);
    assert!(!catalog.check(schema, &plain, "submodules.schema.json"));
}

#[test]
fn historical_child_requires_binding_mutation_and_exactly_one_authorized_source() {
    let (root, catalog) = catalog();
    let load = |name| -> Value {
        serde_json::from_slice(&std::fs::read(root.join("examples").join(name)).unwrap()).unwrap()
    };
    let request = load("repo-retain_commit.request.json");
    assert!(
        decode_request(&serde_json::to_vec(&request).unwrap())
            .unwrap()
            .is_mutation()
    );
    for field in [
        "repository_id",
        "expected_binding_generation",
        "operation_id",
    ] {
        let mut invalid = request.clone();
        invalid.as_object_mut().unwrap().remove(field);
        assert!(decode_request(&serde_json::to_vec(&invalid).unwrap()).is_err());
        assert!(!catalog.check(
            &catalog.0["request.schema.json"],
            &invalid,
            "request.schema.json"
        ));
    }
    let params_schema = &catalog.0["operations.schema.json"]["$defs"]["repo_retain_commit"];
    let mut params = request["params"].clone();
    params.as_object_mut().unwrap().remove("ref");
    assert!(!catalog.check(params_schema, &params, "operations.schema.json"));
    params["retention_handle"] = request["operation_id"].clone();
    assert!(catalog.check(params_schema, &params, "operations.schema.json"));
    params["ref"] = serde_json::json!("refs/heads/main");
    assert!(!catalog.check(params_schema, &params, "operations.schema.json"));
    let response = load("repo-retain_commit.response.json");
    let replay = load("repo-retain_commit.replay.json");
    assert_eq!(response, replay);
    let schema = &catalog.0["retained-commit.schema.json"];
    assert!(catalog.check(schema, &response["result"], "retained-commit.schema.json"));
    for field in [
        "repository_id",
        "repository_identity",
        "binding_generation",
        "commit",
        "retention_handle",
    ] {
        let mut invalid = response["result"].clone();
        invalid.as_object_mut().unwrap().remove(field);
        assert!(!catalog.check(schema, &invalid, "retained-commit.schema.json"));
    }
}

#[test]
fn pin_update_scope_requires_every_peer_field_and_examples_match_contracts() {
    let (root, catalog) = catalog();
    let load = |name: &str| -> Value {
        serde_json::from_slice(&std::fs::read(root.join("examples").join(name)).unwrap()).unwrap()
    };
    let request = load("candidate-create-pin-update.request.json");
    let request_schema = &catalog.0["request.schema.json"];
    assert!(catalog.check(request_schema, &request, "request.schema.json"));
    let untrusted = load("candidate-create-pin-update-untrusted.request.json");
    assert!(catalog.check(request_schema, &untrusted, "request.schema.json"));
    let mut expected_untrusted = request.clone();
    for field in ["request_id", "operation_id"] {
        assert_ne!(untrusted[field], request[field]);
        expected_untrusted[field] = untrusted[field].clone();
    }
    let untrusted_receipt = &untrusted["params"]["pin_update"]["delivery_receipt_id"];
    assert_ne!(
        untrusted_receipt,
        &request["params"]["pin_update"]["delivery_receipt_id"]
    );
    expected_untrusted["params"]["pin_update"]["delivery_receipt_id"] = untrusted_receipt.clone();
    assert_eq!(untrusted, expected_untrusted);
    assert!(
        decode_request(&serde_json::to_vec(&request).unwrap())
            .unwrap()
            .is_mutation()
    );
    let params_schema = &catalog.0["operations.schema.json"]["$defs"]["candidate_create"];
    let fields = [
        "parent_repository_id",
        "parent_commit",
        "modules_blob_oid",
        "path",
        "old_oid",
        "child_repository_id",
        "child_binding_generation",
        "delivered_oid",
        "delivery_receipt_id",
    ];
    for schema in [params_schema, &catalog.0["candidate.schema.json"]] {
        let file = if schema == params_schema {
            "operations.schema.json"
        } else {
            "candidate.schema.json"
        };
        assert!(catalog.check(schema, &request["params"], file));
        for field in fields {
            let mut invalid = request["params"].clone();
            invalid["pin_update"].as_object_mut().unwrap().remove(field);
            assert!(!catalog.check(schema, &invalid, file), "{file} {field}");
        }
        let mut invalid = request["params"].clone();
        invalid["pin_update"]["worker_assertion"] = Value::Bool(true);
        assert!(!catalog.check(schema, &invalid, file), "{file}");
    }
    let response_schema = &catalog.0["response.schema.json"];
    for name in [
        "candidate-create-pin-update.response.json",
        "publish-pin-update-target-moved.response.json",
        "operation-reconcile-pin-update.response.json",
    ] {
        assert!(catalog.check(response_schema, &load(name), name));
    }
    let created = load("candidate-create-pin-update.response.json");
    assert_eq!(
        created["result"]["pin_update"],
        request["params"]["pin_update"]
    );
    let moved = load("publish-pin-update-target-moved.response.json")["result"].clone();
    assert_eq!(moved["reason"], "target_moved");
    assert_ne!(
        moved["divergent_pin"]["expected_old"],
        moved["divergent_pin"]["observed"]
    );
    for (code, retry) in [
        ("gitlink_protected", "manual"),
        ("pin_conflict", "refresh_inputs"),
        ("pin_update_denied", "manual"),
    ] {
        let error = load(&format!("errors/{code}.json"))["error"].clone();
        let typed = aq_git_protocol::ProtocolError::new(code, "x", Value::Null);
        assert_eq!(serde_json::to_value(typed.retry).unwrap(), retry, "{code}");
        assert_eq!(error["retry"], retry, "{code}");
        assert!(error["details"].as_object().is_some_and(|d| !d.is_empty()));
    }
}

#[test]
fn lfs_server_stream_fixture_matches_authorized_request_and_framing() {
    use std::io::{BufRead, Read};
    let (root, catalog) = catalog();
    let load = |name| std::fs::read(root.join("examples").join(name)).unwrap();
    let request_bytes = load("lfs-read.request.json");
    let request = decode_request(&request_bytes).unwrap();
    let fixture = load("lfs-read.stream");
    let mut stream = std::io::Cursor::new(fixture);
    let mut header = Vec::new();
    stream.read_until(b'\n', &mut header).unwrap();
    let response = aq_git_protocol::decode_response(&header).unwrap();
    assert_eq!(response.request_id, request.request_id);
    let result = response.result.unwrap();
    assert_eq!(result["sha256"], request.params["sha256"]);
    assert_eq!(
        result["inventory_sha256"],
        request.params["inventory_sha256"]
    );
    let mut bytes = vec![0; result["size"].as_u64().unwrap() as usize];
    stream.read_exact(&mut bytes).unwrap();
    assert_eq!(bytes, b"fixture asset\n");
    assert_eq!(stream.read(&mut [0]).unwrap(), 0);

    let mut invalid: Value = serde_json::from_slice(&request_bytes).unwrap();
    invalid["params"]["source"]["retention_handle"] =
        invalid["params"]["source"]["observation_id"].clone();
    assert!(!catalog.check(
        &catalog.0["request.schema.json"],
        &invalid,
        "request.schema.json"
    ));
    let denied: Response =
        aq_git_protocol::decode_response(&load("errors/lfs_scope_denied.json")).unwrap();
    assert!(!denied.ok);
    assert!(denied.result.is_none());
}
