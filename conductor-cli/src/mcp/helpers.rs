use std::sync::Arc;

use rmcp::model::{CallToolResult, Content, RawResource, Resource};
use serde_json::{json, Value};

/// Helper: turn an error into a tool result with `is_error: true`.
pub(crate) fn tool_err(msg: impl std::fmt::Display) -> CallToolResult {
    CallToolResult::error(vec![Content::text(msg.to_string())])
}

/// The error code an MCP reply starts with when a watch mode, a repo's `[queue.agent]` or the rule
/// that only a person takes the action refused an agent's call (#3999).
pub(crate) const AGENT_NOT_ALLOWED: &str = "agent_not_allowed";

/// The error code an MCP reply starts with when an agent of a run asked for an issue in a repo that
/// doesn't allow agent issues (#4735).
pub(crate) const AGENT_ISSUES_NOT_ALLOWED: &str = "agent_issues_not_allowed";

/// The error code an MCP reply starts with when another conductor server didn't answer (#4809).
pub(crate) const REMOTE_UNAVAILABLE: &str = "remote_unavailable";

/// The error code an MCP reply starts with when another conductor server refused the key (#4809).
pub(crate) const REMOTE_KEY_REFUSED: &str = "remote_key_refused";

/// A tool error for a core error: an agent's refusal gets the [`AGENT_NOT_ALLOWED`] or the
/// [`AGENT_ISSUES_NOT_ALLOWED`] code, an answer to a Claude session's permission request the
/// `answered_in_session` code (#4802), and another server's failure the [`REMOTE_UNAVAILABLE`] or
/// the [`REMOTE_KEY_REFUSED`] one, and a repo in use the `repo_in_use` code (#4586).
pub(crate) fn core_err(e: &conductor_core::error::ConductorError) -> CallToolResult {
    match e {
        conductor_core::error::ConductorError::QueueAgentRefused(_) => {
            tool_err(format!("{AGENT_NOT_ALLOWED}: {e}"))
        }
        conductor_core::error::ConductorError::AgentIssuesNotAllowed { .. } => {
            tool_err(format!("{AGENT_ISSUES_NOT_ALLOWED}: {e}"))
        }
        conductor_core::error::ConductorError::AnsweredInSession { .. } => tool_err(format!(
            "{}: {e}",
            conductor_core::error::ANSWERED_IN_SESSION_CODE
        )),
        conductor_core::error::ConductorError::RemoteUnavailable(_) => {
            tool_err(format!("{REMOTE_UNAVAILABLE}: {e}"))
        }
        conductor_core::error::ConductorError::RemoteKeyRefused(_) => {
            tool_err(format!("{REMOTE_KEY_REFUSED}: {e}"))
        }
        conductor_core::error::ConductorError::RepoInUse(_) => tool_err(format!(
            "{}: {e}",
            conductor_core::refusals::RepoInUse::CODE
        )),
        conductor_core::error::ConductorError::WorktreeDeleteRefused(refusal) => tool_err(format!(
            "{}: {}",
            refusal.reason.code(),
            refusal.mcp_message()
        )),
        _ => tool_err(e),
    }
}

/// [`core_err`] for an error of the CLI's queue paths.
pub(crate) fn anyhow_err(e: &anyhow::Error) -> CallToolResult {
    match e.downcast_ref::<conductor_core::error::ConductorError>() {
        Some(core @ conductor_core::error::ConductorError::QueueAgentRefused(_)) => core_err(core),
        _ => tool_err(format!("{e:#}")),
    }
}

/// Helper: turn a string into a successful tool result.
pub(crate) fn tool_ok(text: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![Content::text(text)])
}

/// Helper: build a `Resource` with a URI and human-readable name.
pub(crate) fn make_resource(
    uri: impl Into<String>,
    name: impl Into<String>,
    description: impl Into<String>,
) -> Resource {
    Resource {
        raw: RawResource {
            uri: uri.into(),
            name: name.into(),
            title: None,
            description: Some(description.into()),
            mime_type: Some("text/plain".into()),
            size: None,
            icons: None,
            meta: None,
        },
        annotations: None,
    }
}

/// Helper: build a JSON Schema input_schema for a Tool.
/// fields: (name, description, required) — all fields are typed as "string".
pub(crate) fn schema(fields: &[(&str, &str, bool)]) -> Arc<serde_json::Map<String, Value>> {
    schema_typed(
        &fields
            .iter()
            .map(|(n, d, r)| (*n, "string", *d, *r))
            .collect::<Vec<_>>(),
    )
}

/// Like `schema`, but each field includes an explicit JSON Schema type.
/// fields: (name, json_type, description, required)
///
/// The pseudo-type `"string_list"` declares a list-shaped argument that accepts either a
/// comma-separated string or an array of strings (see `get_list_arg`), emitted as `anyOf`.
pub(crate) fn schema_typed(
    fields: &[(&str, &str, &str, bool)],
) -> Arc<serde_json::Map<String, Value>> {
    let mut props = serde_json::Map::new();
    let mut required = Vec::new();
    for (name, field_type, desc, req) in fields {
        let prop = if *field_type == "string_list" {
            json!({
                "anyOf": [
                    { "type": "string" },
                    { "type": "array", "items": { "type": "string" } }
                ],
                "description": desc
            })
        } else {
            json!({ "type": field_type, "description": desc })
        };
        props.insert(name.to_string(), prop);
        if *req {
            required.push(Value::String(name.to_string()));
        }
    }
    let mut schema_obj = serde_json::Map::new();
    schema_obj.insert("type".into(), Value::String("object".into()));
    schema_obj.insert("properties".into(), Value::Object(props));
    schema_obj.insert("required".into(), Value::Array(required));
    Arc::new(schema_obj)
}

/// Edit distance between two strings (Levenshtein, by chars).
fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != *cb);
            cur.push((prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Lowercase a key and drop `_`/`-`, so `fromBranch`, `from_branch` and `from-branch` agree.
fn norm_key(s: &str) -> String {
    s.chars()
        .filter(|c| *c != '_' && *c != '-')
        .flat_map(char::to_lowercase)
        .collect()
}

/// Number of suggestion tiers `suggest_arg` tries, in order.
const SUGGEST_TIERS: usize = 4;

/// Pick the valid key closest to an unknown one. Tiers, in order: prefix either way,
/// containment (both need an unknown key of 3+ chars), equal after lowercasing and
/// dropping `_`/`-`, then a small edit distance. Ties go to the shortest edit distance,
/// then alphabetical order.
pub(crate) fn suggest_arg<'a>(unknown: &str, valid: &'a [String]) -> Option<&'a str> {
    let long_enough = unknown.chars().count() >= 3;
    let unknown_norm = norm_key(unknown);
    for tier in 0..SUGGEST_TIERS {
        let mut best: Option<(usize, &str)> = None;
        for v in valid {
            let d = levenshtein(v, unknown);
            let matched = match tier {
                0 => long_enough && (v.starts_with(unknown) || unknown.starts_with(v.as_str())),
                1 => long_enough && (v.contains(unknown) || unknown.contains(v.as_str())),
                2 => norm_key(v) == unknown_norm,
                _ => {
                    let longest = v.chars().count().max(unknown.chars().count());
                    d <= 2 && d * 3 <= longest
                }
            };
            if matched && best.is_none_or(|(bd, bv)| (d, v.as_str()) < (bd, bv)) {
                best = Some((d, v.as_str()));
            }
        }
        if let Some((_, v)) = best {
            return Some(v);
        }
    }
    None
}

/// Reject any top-level argument key that is not in `valid` (the tool's schema properties,
/// sorted). Returns a tool error naming every unknown key, the tool and the valid keys.
pub(crate) fn check_unknown_args(
    tool: &str,
    valid: &[String],
    args: &serde_json::Map<String, Value>,
) -> Option<CallToolResult> {
    let mut unknown: Vec<&str> = args
        .keys()
        .map(String::as_str)
        .filter(|k| !valid.iter().any(|v| v == k))
        .collect();
    if unknown.is_empty() {
        return None;
    }
    unknown.sort_unstable();
    let names = unknown
        .iter()
        .map(|k| format!("\"{k}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let valid_list = if valid.is_empty() {
        "(none)".to_string()
    } else {
        valid.join(", ")
    };
    let hints: Vec<String> = unknown
        .iter()
        .filter_map(|k| suggest_arg(k, valid))
        .map(|s| format!("did you mean \"{s}\"?"))
        .collect();
    let hint = if hints.is_empty() {
        String::new()
    } else {
        format!(" ({})", hints.join(" "))
    };
    let noun = if unknown.len() == 1 {
        "argument"
    } else {
        "arguments"
    };
    Some(tool_err(format!(
        "unknown {noun} {names} for {tool}; valid: {valid_list}{hint}"
    )))
}

/// Helper: extract an optional string arg from tool call arguments.
pub(crate) fn get_arg<'a>(args: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key).and_then(|v| v.as_str())
}

/// Helper: extract a list-shaped arg. Accepts a comma-separated string, an array of strings,
/// or a string holding a JSON array of strings. Entries are trimmed and empties dropped.
/// A missing or `null` arg is an empty list; anything else is a one-line error naming `key`.
pub(crate) fn get_list_arg(
    args: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Vec<String>, String> {
    let invalid = || format!("{key} must be a comma-separated string or an array of strings");
    let clean = |items: Vec<String>| -> Vec<String> {
        items
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    };
    match args.get(key) {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| v.as_str().map(String::from).ok_or_else(invalid))
            .collect::<Result<Vec<_>, _>>()
            .map(clean),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.starts_with('[') {
                serde_json::from_str::<Vec<String>>(t)
                    .map(clean)
                    .map_err(|_| invalid())
            } else {
                Ok(clean(t.split(',').map(String::from).collect()))
            }
        }
        Some(_) => Err(invalid()),
    }
}

/// Helper: extract an optional usize arg, accepting both JSON number and string representations.
pub(crate) fn get_arg_usize(args: &serde_json::Map<String, Value>, key: &str) -> Option<usize> {
    args.get(key).and_then(|v| {
        if let Some(n) = v.as_u64() {
            Some(n as usize)
        } else {
            v.as_str().and_then(|s| s.parse().ok())
        }
    })
}

/// Helper: extract a bool arg, accepting both JSON bool and string "true"/"false".
/// Returns `false` if the key is absent or the value is unrecognised.
pub(crate) fn get_bool_arg(args: &serde_json::Map<String, Value>, key: &str) -> bool {
    args.get(key)
        .map(|v| {
            v.as_bool()
                .unwrap_or_else(|| v.as_str().map(|s| s == "true").unwrap_or(false))
        })
        .unwrap_or(false)
}

/// Macro: extract a required string arg; returns `tool_err` early if missing.
macro_rules! require_arg {
    ($args:expr, $key:literal) => {
        match get_arg($args, $key) {
            Some(s) => s,
            None => return tool_err(concat!("Missing required argument: ", $key)),
        }
    };
}

/// Parse a list argument (comma-separated string or array of strings) via `get_list_arg`,
/// returning a `tool_err` from the enclosing handler when the value is invalid.
macro_rules! list_arg {
    ($args:expr, $key:literal) => {
        match get_list_arg($args, $key) {
            Ok(v) => v,
            Err(msg) => return tool_err(msg),
        }
    };
}

/// Returns a pagination hint string like "Showing 0–50 (limit 50). Pass offset=50 for more."
/// Call this when the result count equals the page limit, then append the result to your output.
pub(crate) fn pagination_hint(offset: usize, count: usize, limit: usize) -> String {
    format!(
        "Showing {offset}–{end} (limit {limit}). Pass offset={next} for more.",
        end = offset + count,
        next = offset + limit,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(val: Value) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        m.insert("limit".into(), val);
        m
    }

    fn list_args(val: Value) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        m.insert("labels".into(), val);
        m
    }

    #[test]
    fn get_list_arg_accepts_string_array_and_stringified_array() {
        let want = vec!["bug".to_string(), "observability".to_string()];
        assert_eq!(
            get_list_arg(&list_args(json!("bug, observability")), "labels").unwrap(),
            want
        );
        assert_eq!(
            get_list_arg(&list_args(json!(["bug", " observability "])), "labels").unwrap(),
            want
        );
        assert_eq!(
            get_list_arg(&list_args(json!("[\"bug\",\"observability\"]")), "labels").unwrap(),
            want
        );
    }

    #[test]
    fn get_list_arg_empty_and_missing() {
        assert!(get_list_arg(&serde_json::Map::new(), "labels")
            .unwrap()
            .is_empty());
        assert!(get_list_arg(&list_args(json!(null)), "labels")
            .unwrap()
            .is_empty());
        assert!(get_list_arg(&list_args(json!("")), "labels")
            .unwrap()
            .is_empty());
        assert!(get_list_arg(&list_args(json!(["", " "])), "labels")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn get_list_arg_rejects_invalid_values() {
        for v in [json!(42), json!({"a": 1}), json!(["bug", 1]), json!("[bug")] {
            let err = get_list_arg(&list_args(v), "labels").unwrap_err();
            assert!(err.starts_with("labels must be"), "{err}");
            assert!(!err.contains('\n'));
        }
    }

    #[test]
    fn schema_typed_string_list_emits_any_of() {
        let s = schema_typed(&[("labels", "string_list", "Labels", false)]);
        let any_of = &s["properties"]["labels"]["anyOf"];
        assert_eq!(any_of[0]["type"], "string");
        assert_eq!(any_of[1]["type"], "array");
        assert_eq!(any_of[1]["items"]["type"], "string");
    }

    #[test]
    fn get_arg_usize_accepts_json_number() {
        let a = args(json!(10));
        assert_eq!(get_arg_usize(&a, "limit"), Some(10));
    }

    #[test]
    fn get_arg_usize_accepts_string() {
        let a = args(json!("25"));
        assert_eq!(get_arg_usize(&a, "limit"), Some(25));
    }

    #[test]
    fn get_arg_usize_returns_none_for_missing_key() {
        let m = serde_json::Map::new();
        assert_eq!(get_arg_usize(&m, "limit"), None);
    }

    #[test]
    fn get_arg_usize_returns_none_for_invalid_string() {
        let a = args(json!("not_a_number"));
        assert_eq!(get_arg_usize(&a, "limit"), None);
    }

    fn bool_args(val: Value) -> serde_json::Map<String, Value> {
        let mut m = serde_json::Map::new();
        m.insert("flag".into(), val);
        m
    }

    #[test]
    fn get_bool_arg_accepts_json_true() {
        assert!(get_bool_arg(&bool_args(json!(true)), "flag"));
    }

    #[test]
    fn get_bool_arg_accepts_json_false() {
        assert!(!get_bool_arg(&bool_args(json!(false)), "flag"));
    }

    #[test]
    fn get_bool_arg_accepts_string_true() {
        assert!(get_bool_arg(&bool_args(json!("true")), "flag"));
    }

    #[test]
    fn get_bool_arg_accepts_string_false() {
        assert!(!get_bool_arg(&bool_args(json!("false")), "flag"));
    }

    #[test]
    fn get_bool_arg_returns_false_for_missing_key() {
        assert!(!get_bool_arg(&serde_json::Map::new(), "flag"));
    }

    #[test]
    fn get_bool_arg_returns_false_for_unrecognised_string() {
        assert!(!get_bool_arg(&bool_args(json!("yes")), "flag"));
    }

    fn keys(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn suggest_arg_tiers() {
        let valid = keys(&[
            "force",
            "from_branch",
            "name",
            "repo",
            "ticket_id",
            "dry_run",
        ]);
        assert_eq!(suggest_arg("from", &valid), Some("from_branch"));
        assert_eq!(suggest_arg("branch", &valid), Some("from_branch"));
        assert_eq!(suggest_arg("fromBranch", &valid), Some("from_branch"));
        assert_eq!(suggest_arg("from-branch", &valid), Some("from_branch"));
        assert_eq!(suggest_arg("forse", &valid), Some("force"));
        assert_eq!(suggest_arg("dryrun", &valid), Some("dry_run"));
        assert_eq!(suggest_arg("zzz", &valid), None);
        // Too short for prefix/contains matching.
        assert_eq!(suggest_arg("f", &valid), None);
    }

    #[test]
    fn check_unknown_args_message() {
        let valid = keys(&["force", "from_branch", "name", "repo", "ticket_id"]);
        let mut a = serde_json::Map::new();
        a.insert("repo".into(), json!("r"));
        assert!(check_unknown_args("t", &valid, &a).is_none());
        a.insert("from".into(), json!("x"));
        let r = check_unknown_args("conductor_create_worktree", &valid, &a).unwrap();
        assert_eq!(r.is_error, Some(true));
        let text = r.content[0].as_text().unwrap().text.clone();
        assert_eq!(
            text,
            "unknown argument \"from\" for conductor_create_worktree; valid: force, from_branch, name, repo, ticket_id (did you mean \"from_branch\"?)"
        );
    }

    #[test]
    fn check_unknown_args_none_valid_and_multiple() {
        let mut a = serde_json::Map::new();
        a.insert("b".into(), json!(1));
        a.insert("a".into(), json!(1));
        let r = check_unknown_args("t", &[], &a).unwrap();
        let text = r.content[0].as_text().unwrap().text.clone();
        assert_eq!(text, "unknown arguments \"a\", \"b\" for t; valid: (none)");
    }
}
