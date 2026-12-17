//! Attribute inspection for checkout-safe whitespace diagnostics and canonical LFS rules.
//! Arbitrary filters, macros, encodings, and external diff/merge drivers remain refused.

use crate::{Error, Result};
use serde_json::json;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AttributeScan {
    pub has_lfs_filter: bool,
}

fn path_details(path: &[u8]) -> serde_json::Value {
    match std::str::from_utf8(path) {
        Ok(value) => json!({"encoding": "utf8", "value": value}),
        Err(_) => json!({"encoding": "hex", "value": hex::encode(path)}),
    }
}

fn valid_whitespace_token(field: &str) -> bool {
    field.strip_prefix("whitespace=").is_some_and(|value| {
        value.split(',').all(|flag| {
            matches!(
                flag.strip_prefix('-').unwrap_or(flag),
                "blank-at-eol"
                    | "blank-at-eof"
                    | "space-before-tab"
                    | "indent-with-non-tab"
                    | "tab-in-indent"
                    | "cr-at-eol"
                    | "trailing-space"
            )
        })
    })
}

/// Split a `.gitattributes` rule line into `(pattern, attribute_tokens_rest)`.
/// Supports C-quoted (`"..."`) patterns containing spaces and backslash escapes.
fn split_rule(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let end = if bytes[0] == b'"' {
        let mut i = 1;
        let mut closed = false;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => {
                    i += 2;
                }
                b'"' => {
                    i += 1;
                    closed = true;
                    break;
                }
                _ => {
                    i += 1;
                }
            }
        }
        if !closed {
            return None;
        }
        if i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            return None;
        }
        i
    } else {
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                if i + 1 >= bytes.len() {
                    return None;
                }
                i += 2;
            } else if bytes[i].is_ascii_whitespace() {
                break;
            } else {
                i += 1;
            }
        }
        i
    };
    let pattern = &line[..end];
    if pattern.is_empty() {
        return None;
    }
    Some((pattern, line[end..].trim()))
}

#[cfg(test)]
pub(crate) fn whitespace_only(bytes: &[u8]) -> bool {
    validate_attributes(bytes, false, b".gitattributes").is_ok()
}

pub(crate) fn validate_attributes(
    bytes: &[u8],
    allow_lfs: bool,
    attr_path: &[u8],
) -> Result<AttributeScan> {
    if bytes.len() > 65_536 {
        return Err(Error::new(
            "unsupported_feature",
            "attributes metadata too large",
        ));
    }
    if bytes.contains(&0) {
        return Err(Error::new(
            "unsupported_feature",
            "attributes metadata cannot contain NUL bytes",
        ));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| {
        Error::new(
            "unsupported_feature",
            "attributes metadata must be valid UTF-8",
        )
    })?;
    let mut has_lfs_filter = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((pattern, rest)) = split_rule(line) else {
            return Err(
                Error::new("unsupported_feature", "malformed gitattributes rule")
                    .details(json!({"path": path_details(attr_path)})),
            );
        };
        if pattern.starts_with("[attr]") {
            return Err(
                Error::new("unsupported_feature", "attribute macros are unsupported")
                    .details(json!({"reason": "attribute_macro", "path": path_details(attr_path)})),
            );
        }
        let fields: Vec<_> = rest.split_ascii_whitespace().collect();
        if fields.is_empty() {
            return Err(Error::new(
                "unsupported_feature",
                "gitattributes rule must specify at least one attribute",
            )
            .details(json!({"path": path_details(attr_path)})));
        }
        for field in fields {
            if field.starts_with("whitespace=") {
                if !valid_whitespace_token(field) {
                    return Err(Error::new(
                        "unsupported_feature",
                        "unsupported whitespace attribute flag",
                    )
                    .details(json!({"reason": "unsupported_attribute", "attribute": "whitespace", "path": path_details(attr_path)})));
                }
                continue;
            }
            if !allow_lfs {
                return Err(Error::new(
                    "unsupported_feature",
                    "only whitespace-diagnostic attributes are enabled; checkout/merge attributes are unsupported",
                ));
            }
            match field {
                "filter=lfs" => has_lfs_filter = true,
                "-filter" | "!filter" | "filter=" | "diff=lfs" | "-diff" | "!diff" | "diff="
                | "merge=lfs" | "-merge" | "!merge" | "merge=" | "-text" | "!text" | "text" => {}
                _ if field == "filter" || field.starts_with("filter=") => {
                    let value = field.strip_prefix("filter=").unwrap_or("set");
                    return Err(Error::new(
                        "unsupported_feature",
                        format!("unsupported filter attribute '{field}'"),
                    )
                    .details(json!({"reason": "unsupported_filter", "attribute": "filter", "value": value, "path": path_details(attr_path)})));
                }
                _ => {
                    let attr = field
                        .trim_start_matches(['-', '!'])
                        .split('=')
                        .next()
                        .unwrap_or(field);
                    return Err(Error::new(
                        "unsupported_feature",
                        format!("unsupported gitattributes attribute '{field}'"),
                    )
                    .details(json!({"reason": "unsupported_attribute", "attribute": attr, "path": path_details(attr_path)})));
                }
            }
        }
    }
    Ok(AttributeScan { has_lfs_filter })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_diagnostic_flags_are_accepted_in_strict_mode() {
        assert!(whitespace_only(b"# Preserve evidence\ndocs/*.patch whitespace=-blank-at-eol\ndocs/*.log whitespace=-blank-at-eof\n"));
        for text in [
            "* filter=lfs",
            "* text=auto",
            "* merge=custom",
            "* working-tree-encoding=UTF-16",
            "* whitespace=-blank-at-eol filter=custom",
            "[attr]diagnostic whitespace=-blank-at-eof",
            "* whitespace=unknown",
            "* whitespace=",
            "* whitespace=-blank-at-eol,",
            "* diff=external",
        ] {
            assert!(!whitespace_only(text.as_bytes()), "{text}");
        }
        assert!(!whitespace_only(&[0xff]));
        assert!(!whitespace_only(&vec![b'#'; 65_537]));
    }

    #[test]
    fn lfs_mode_allows_ordinary_lfs_rules_and_rejects_arbitrary_filters() {
        let scan = validate_attributes(
            b"*.bin filter=lfs diff=lfs merge=lfs -text\n\"brand logo.bin\" !filter !diff !merge text\nordinary.bin -filter -diff -merge -text\n",
            true,
            b"design/.gitattributes",
        )
        .unwrap();
        assert!(scan.has_lfs_filter);

        let no_lfs = validate_attributes(
            b"*.txt -filter -diff -merge text\n",
            true,
            b".gitattributes",
        )
        .unwrap();
        assert!(!no_lfs.has_lfs_filter);

        let err = validate_attributes(b"* filter=unsafe\n", true, b".gitattributes").unwrap_err();
        assert_eq!(err.code, "unsupported_feature");
        assert_eq!(err.details["reason"], "unsupported_filter");

        for bad in [
            "* filter=custom",
            "* filter",
            "* text=auto",
            "* eol=lf",
            "* merge=custom",
            "* diff=external",
            "* working-tree-encoding=UTF-16",
            "[attr]lfs filter=lfs",
            "\"unclosed filter=lfs",
        ] {
            assert_eq!(
                validate_attributes(bad.as_bytes(), true, b".gitattributes")
                    .unwrap_err()
                    .code,
                "unsupported_feature",
                "{bad}"
            );
        }
    }
}
