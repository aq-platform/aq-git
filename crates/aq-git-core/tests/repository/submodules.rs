use super::tree_entry::{entry, fixture, store};
use super::*;

fn commit(pool: &Path, tree: &str, parents: &[&str]) -> String {
    let parents = parents
        .iter()
        .map(|p| format!("parent {p}\n"))
        .collect::<String>();
    store(pool, "commit", format!("tree {tree}\n{parents}author Fixture <f@example.test> 1 +0000\ncommitter Fixture <f@example.test> 1 +0000\n\nparent\n").as_bytes())
}
fn tree(pool: &Path, metadata: Option<(&str, &str)>, pins: &[(&str, &str)]) -> String {
    let mut raw = vec![];
    if let Some((mode, body)) = metadata {
        raw.extend(entry(
            mode,
            b".gitmodules",
            &store(pool, "blob", body.as_bytes()),
        ));
    }
    if !pins.is_empty() {
        let nested = pins
            .iter()
            .flat_map(|(path, oid)| entry("160000", path.as_bytes(), oid))
            .collect::<Vec<_>>();
        raw.extend(entry("40000", b"deps", &store(pool, "tree", &nested)));
    }
    store(pool, "tree", &raw)
}
fn read(m: &RepositoryManager, id: &str, commit: &str) -> aq_git_core::Result<Value> {
    let mut r = request(id, "submodules", json!({"commit":oid(commit)}));
    r.operation_id = None;
    m.handle(&r)
}
fn declaration(name: &str, path: &str) -> String {
    format!("[submodule \"{name}\"]\npath = {path:?}\nurl = ../child.git\n")
}

#[test]
fn submodules_one_and_six_exact_pins_ignore_advanced_child_main() {
    let (t, m, id) = fixture();
    let pool = m.pool_path(&id);
    for count in [1, 6] {
        let mut children = vec![];
        let mut metadata = String::new();
        for n in 0..count {
            let child = t.path().join(format!("project-{count}-{n}"));
            std::fs::create_dir(&child).unwrap();
            git(&child, &["init", "-b", "main"]);
            std::fs::write(child.join("file"), "A bytes").unwrap();
            git(&child, &["add", "."]);
            git(&child, &["commit", "-m", "A"]);
            let a = git(&child, &["rev-parse", "HEAD"]);
            std::fs::write(child.join("file"), "B bytes").unwrap();
            git(&child, &["commit", "-am", "B"]);
            let b = git(&child, &["rev-parse", "HEAD"]);
            assert_ne!(a, b);
            let name = format!("child-{n}");
            metadata += &declaration(&name, &format!("deps/{name}"));
            children.push((name, a));
            // A parent-only inspection works even after the child disappears.
            std::fs::remove_dir_all(child).unwrap();
        }
        let pins = children
            .iter()
            .map(|(name, a)| (name.as_str(), a.as_str()))
            .collect::<Vec<_>>();
        let parent = commit(&pool, &tree(&pool, Some(("100644", &metadata)), &pins), &[]);
        git(&pool, &["update-ref", "refs/heads/retained", &parent]);
        let actual = git(&pool, &["rev-parse", "refs/heads/retained"]);
        let result = read(&m, &id, &actual).unwrap();
        assert_eq!(result["repository_id"], id);
        assert_eq!(result["binding_generation"], 1);
        assert_eq!(result["commit"], oid(&parent));
        assert_eq!(
            result["gitmodules_blob"],
            oid(&git(
                &pool,
                &["rev-parse", &format!("{parent}:.gitmodules")]
            ))
        );
        let entries = result["entries"].as_array().unwrap();
        assert_eq!(entries.len(), count);
        for (actual, (name, a)) in entries.iter().zip(&children) {
            assert_eq!(actual["path"], format!("deps/{name}"));
            assert_eq!(actual["oid"], oid(a));
            assert_eq!(actual["declaration"]["url"], "../child.git");
        }
        assert_eq!(read(&m, &id, &parent).unwrap(), result);
    }
}

#[test]
fn submodules_missing_duplicate_orphan_and_mismatched_declarations() {
    let (_t, m, id) = fixture();
    let pool = m.pool_path(&id);
    let a = "a".repeat(40);
    for metadata in [
        None,
        Some(String::new()),
        Some(declaration("shared", "deps/other")),
        Some(declaration("shared", "deps/shared") + "path=deps/shared\n"),
        Some(declaration("shared", "deps/shared") + &declaration("other", "deps/shared")),
        Some("[submodule \"shared\"]\npath=deps/shared\n".into()),
        Some("[submodule \"shared\"]\nurl=../child\n".into()),
    ] {
        let c = commit(
            &pool,
            &tree(
                &pool,
                metadata.as_deref().map(|s| ("100644", s)),
                &[("shared", &a)],
            ),
            &[],
        );
        let error = read(&m, &id, &c).unwrap_err();
        assert_eq!(error.code, "invalid_submodules", "{metadata:?}");
        assert!(error.details["path"].is_string());
        assert!(error.details["reason"].is_string());
    }
    let c = commit(
        &pool,
        &tree(
            &pool,
            Some(("100644", &declaration("orphan", "orphan"))),
            &[],
        ),
        &[],
    );
    assert_eq!(read(&m, &id, &c).unwrap_err().code, "invalid_submodules");
}

#[test]
fn submodules_includes_unsafe_updates_and_ambiguous_config_are_sanitized() {
    let (t, m, id) = fixture();
    let pool = m.pool_path(&id);
    // An include would make the otherwise valid declaration ambiguous if read.
    let include = t.path().join("included-config");
    std::fs::write(&include, "[submodule \"shared\"]\npath=wrong\n").unwrap();
    for extra in [
        format!("[include]\npath={}\n", include.display()),
        "[includeIf \"gitdir:/**\"]\npath=/missing\n".into(),
        "[submodule \"shared\"]\nupdate=!sensitive-command\n".into(),
        "[submodule \"shared\"]\nupdate=unknown\n".into(),
        "[core]\nsshCommand=sensitive-command\n".into(),
        "[broken sensitive-command\n".into(),
        "[submodule \"shared\"]\nURL=sensitive-command\n".into(),
    ] {
        let metadata = declaration("shared", "deps/shared") + &extra;
        let c = commit(
            &pool,
            &tree(
                &pool,
                Some(("100644", &metadata)),
                &[("shared", &"a".repeat(40))],
            ),
            &[],
        );
        let error = read(&m, &id, &c).unwrap_err();
        assert_eq!(error.code, "invalid_submodules");
        assert!(!format!("{error:?}").contains("sensitive-command"));
    }
}

#[test]
fn submodules_ordinary_git_config_quoting_and_relative_urls() {
    let (_t, m, id) = fixture();
    let pool = m.pool_path(&id);
    let metadata = "# comment\n[Submodule \"name.with.dots\"]\nPaTh = \"deps/shared\"\nURL = ../relative.git\nbranch = .\nupdate = checkout\nignore = dirty\nshallow\n";
    let c = commit(
        &pool,
        &tree(
            &pool,
            Some(("100644", metadata)),
            &[("shared", &"a".repeat(40))],
        ),
        &[],
    );
    let result = read(&m, &id, &c).unwrap();
    assert_eq!(result["entries"][0]["name"], "name.with.dots");
    assert_eq!(result["entries"][0]["declaration"]["branch"], ".");
    assert_eq!(result["entries"][0]["declaration"]["shallow"], "true");
}

#[test]
fn submodules_path_escapes_aliases_overlaps_and_symlinks_rejected() {
    let (_t, m, id) = fixture();
    let pool = m.pool_path(&id);
    for path in [
        "/deps/shared",
        "../shared",
        "deps/../shared",
        "deps//shared",
        "deps/./shared",
        "deps/shared/",
        "deps\\shared",
        "C:/shared",
        "deps/.git/shared",
        "deps/shared.",
        "deps/shared ",
        "DEPS/shared",
        "deps/shared/nested",
    ] {
        let c = commit(
            &pool,
            &tree(
                &pool,
                Some(("100644", &declaration("s", path))),
                &[("shared", &"a".repeat(40))],
            ),
            &[],
        );
        assert_eq!(
            read(&m, &id, &c).unwrap_err().code,
            "invalid_submodules",
            "{path}"
        );
    }
    let metadata = declaration("s", "deps/shared");
    let blob = store(&pool, "blob", metadata.as_bytes());
    for metadata_mode in ["120000", "160000"] {
        let c = commit(
            &pool,
            &store(&pool, "tree", &entry(metadata_mode, b".gitmodules", &blob)),
            &[],
        );
        assert_eq!(read(&m, &id, &c).unwrap_err().code, "invalid_submodules");
    }
    let mut raw = entry("100644", b".gitmodules", &blob);
    raw.extend(entry("120000", b"deps", &store(&pool, "blob", b"outside")));
    let c = commit(&pool, &store(&pool, "tree", &raw), &[]);
    let error = read(&m, &id, &c).unwrap_err();
    assert_eq!(error.code, "invalid_submodules");
    assert!(
        error.details["reason"]
            .as_str()
            .unwrap()
            .contains("symlinks")
    );
    let declarations = metadata + &declaration("nested", "deps/shared/nested");
    let c = commit(
        &pool,
        &tree(
            &pool,
            Some(("100644", &declarations)),
            &[("shared", &"a".repeat(40))],
        ),
        &[],
    );
    assert!(
        read(&m, &id, &c).unwrap_err().details["reason"]
            .as_str()
            .unwrap()
            .contains("overlapping")
    );
}

#[test]
fn submodules_plain_repository_and_binding_boundaries() {
    let (_t, m, id) = fixture();
    let pool = m.pool_path(&id);
    let c = commit(&pool, &tree(&pool, None, &[]), &[]);
    let result = read(&m, &id, &c).unwrap();
    assert_eq!(result["entries"], json!([]));
    assert!(result["gitmodules_blob"].is_null());
    assert_eq!(
        m.handle(&request(&id, "inspect", json!({"oid":oid(&c)})))
            .unwrap()["oid"],
        oid(&c)
    );
    for generation in [None, Some(0), Some(2)] {
        let mut r = request(&id, "submodules", json!({"commit":oid(&c)}));
        r.expected_binding_generation = generation;
        assert_eq!(
            m.handle(&r).unwrap_err().code,
            if generation == Some(2) {
                "binding_conflict"
            } else {
                "invalid_request"
            }
        );
    }
}

#[test]
fn submodules_actual_merge_tree_reinspects_metadata_and_pin() {
    let (_t, m, id) = fixture();
    let pool = m.pool_path(&id);
    let a = "a".repeat(40);
    let b = "b".repeat(40);
    let metadata = declaration("shared", "deps/shared");
    let base = commit(
        &pool,
        &tree(&pool, Some(("100644", &metadata)), &[("shared", &a)]),
        &[],
    );
    let left = commit(
        &pool,
        &tree(
            &pool,
            Some(("100644", &(metadata.clone() + "branch=topic\n"))),
            &[("shared", &a)],
        ),
        &[&base],
    );
    let right = commit(
        &pool,
        &tree(&pool, Some(("100644", &metadata)), &[("shared", &b)]),
        &[&base],
    );
    let merged_tree = git(&pool, &["merge-tree", "--write-tree", &left, &right]);
    let merge = commit(&pool, &merged_tree, &[&left, &right]);
    let result = read(&m, &id, &merge).unwrap();
    assert_eq!(result["entries"][0]["oid"], oid(&b));
    assert_eq!(result["entries"][0]["declaration"]["branch"], "topic");
    assert_ne!(
        result["gitmodules_blob"],
        read(&m, &id, &base).unwrap()["gitmodules_blob"]
    );
    let invalid = commit(
        &pool,
        &tree(
            &pool,
            Some(("100644", &declaration("shared", "deps/moved"))),
            &[("shared", &b)],
        ),
        &[&left, &right],
    );
    assert_eq!(
        read(&m, &id, &invalid).unwrap_err().code,
        "invalid_submodules"
    );
}

#[test]
fn submodules_duplicate_tree_entries_and_aliased_symlink_ancestors() {
    let (_t, m, id) = fixture();
    let pool = m.pool_path(&id);
    let metadata = store(&pool, "blob", declaration("s", "deps/shared").as_bytes());
    let link = entry("160000", b"shared", &"a".repeat(40));
    for duplicate in [false, true] {
        let children = if duplicate {
            [link.clone(), link.clone()].concat()
        } else {
            link.clone()
        };
        let mut raw = entry("100644", b".gitmodules", &metadata);
        if !duplicate {
            raw.extend(entry("120000", b"DEPS", &store(&pool, "blob", b"outside")));
        }
        raw.extend(entry("40000", b"deps", &store(&pool, "tree", &children)));
        let c = commit(&pool, &store(&pool, "tree", &raw), &[]);
        let error = read(&m, &id, &c).unwrap_err();
        assert_eq!(error.code, "invalid_submodules");
        assert!(
            error.details["reason"]
                .as_str()
                .unwrap()
                .contains(if duplicate { "duplicate" } else { "aliases" })
        );
    }
}

#[cfg(unix)]
#[test]
fn submodules_commands_are_parent_only_and_do_not_run_update_hooks() {
    use std::os::unix::fs::PermissionsExt;
    let (t, mut m, id) = fixture();
    let pool = m.pool_path(&id);
    let metadata = declaration("s", "deps/shared");
    let c = commit(
        &pool,
        &tree(
            &pool,
            Some(("100644", &metadata)),
            &[("shared", &"a".repeat(40))],
        ),
        &[],
    );
    let wrapper = t.path().join("parent-only-git");
    // The runner adds -c/value pairs before the command. Reject every command
    // capable of opening a child or contacting a declared remote.
    std::fs::write(&wrapper, format!("#!/bin/sh\nwhile [ \"$1\" = -c ]; do shift 2; done\ncase \"$1\" in\ncat-file|ls-tree|config) exec '{}' \"$@\" ;;\n*) exit 99 ;;\nesac\n", crate::test_git::executable().display())).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    m.runner = GitRunner::new(wrapper);
    assert_eq!(
        read(&m, &id, &c).unwrap()["entries"][0]["path"],
        "deps/shared"
    );
    let marker = t.path().join("update-ran");
    let unsafe_metadata = metadata + &format!("update = !touch {}\n", marker.display());
    let c = commit(
        &pool,
        &tree(
            &pool,
            Some(("100644", &unsafe_metadata)),
            &[("shared", &"a".repeat(40))],
        ),
        &[],
    );
    assert_eq!(read(&m, &id, &c).unwrap_err().code, "invalid_submodules");
    assert!(!marker.exists());
}
